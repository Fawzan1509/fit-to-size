use anyhow::{bail, Result};
use std::{io::ErrorKind, path::PathBuf};
use winreg::{enums::HKEY_CURRENT_USER, RegKey};

use crate::{compressor, notify};

const ROOT: &str = r"Software\Classes\*\shell\FitToSize";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\FitToSize";
pub const DEFAULT_PRESETS: &[u64] = &[2, 10, 25];
const MAX_PRESETS: usize = 39;

#[derive(Debug, PartialEq, Eq)]
struct SubMenuItem {
    key_name: String,
    label: String,
    command: String,
    command_flags: Option<u32>,
}

#[derive(Debug, PartialEq, Eq)]
struct UninstallEntry {
    display_name: &'static str,
    display_version: &'static str,
    publisher: &'static str,
    display_icon: String,
    install_location: String,
    url_info_about: &'static str,
    uninstall_string: String,
    quiet_uninstall_string: String,
    estimated_size_kb: u32,
}

#[derive(Debug, PartialEq, Eq)]
struct InstallSpec {
    presets: Vec<u64>,
    icon: String,
    applies_to: String,
    items: Vec<SubMenuItem>,
    aumid_display_name: &'static str,
    aumid_icon_uri: String,
    uninstall: UninstallEntry,
}

pub fn is_installed() -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    hkcu.open_subkey(ROOT).is_ok()
}

pub fn install(presets: &[u64]) -> Result<Vec<u64>> {
    let exe_path = std::env::current_exe()?;
    let exe = exe_path.to_string_lossy();
    let exe = exe.trim_start_matches(r"\\?\");
    let exe_size_kb = std::fs::metadata(&exe_path)
        .map(|m| ((m.len() / 1024).max(1)).min(u32::MAX as u64) as u32)
        .unwrap_or(1400);

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let aumid_path = format!(r"Software\Classes\AppUserModelId\{}", notify::APP_ID);
    install_at(&hkcu, ROOT, &aumid_path, UNINSTALL_KEY, exe, exe_size_kb, presets)
}

pub fn uninstall() -> Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let aumid_path = format!(r"Software\Classes\AppUserModelId\{}", notify::APP_ID);
    uninstall_at(&hkcu, ROOT, &aumid_path, UNINSTALL_KEY)?;
    if let Some(lnk) = start_menu_shortcut_path() {
        let _ = std::fs::remove_file(lnk);
    }
    Ok(())
}

pub fn normalize_presets(presets: &[u64]) -> Result<Vec<u64>> {
    let source = if presets.is_empty() {
        DEFAULT_PRESETS
    } else {
        presets
    };
    let mut out = Vec::new();
    for &mb in source {
        if !(1..=4096).contains(&mb) {
            bail!("Preset size {mb} MB is out of range (must be 1..=4096 MB)");
        }
        if !out.contains(&mb) {
            out.push(mb);
        }
    }
    if out.len() > MAX_PRESETS {
        bail!("Too many presets (maximum {MAX_PRESETS})");
    }
    Ok(out)
}

fn build_install_spec(exe: &str, exe_size_kb: u32, presets: &[u64]) -> Result<InstallSpec> {
    let normalized = normalize_presets(presets)?;
    let mut items = Vec::with_capacity(normalized.len() + 4);
    for (idx, &mb) in normalized.iter().enumerate() {
        items.push(SubMenuItem {
            key_name: format!("{:03}_{mb}mb", idx + 1),
            label: format!("Under {mb} MB"),
            command: format!("\"{exe}\" --file \"%1\" --target-mb {mb}"),
            command_flags: None,
        });
    }
    items.push(SubMenuItem {
        key_name: "04_50pct".to_string(),
        label: "Shrink to 50%".to_string(),
        command: format!("\"{exe}\" --file \"%1\" --target-percent 50"),
        command_flags: Some(0x20),
    });
    items.push(SubMenuItem {
        key_name: "05_25pct".to_string(),
        label: "Shrink to 25%".to_string(),
        command: format!("\"{exe}\" --file \"%1\" --target-percent 25"),
        command_flags: None,
    });
    items.push(SubMenuItem {
        key_name: "998_custom".to_string(),
        label: "Custom size...".to_string(),
        command: format!("\"{exe}\" --file \"%1\" --custom"),
        command_flags: None,
    });
    items.push(SubMenuItem {
        key_name: "999_custom_replace".to_string(),
        label: "Custom size (replace original)...".to_string(),
        command: format!("\"{exe}\" --file \"%1\" --custom --replace"),
        command_flags: None,
    });

    let install_location = std::path::Path::new(exe)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    Ok(InstallSpec {
        presets: normalized,
        icon: format!("\"{exe}\",0"),
        applies_to: applies_to(),
        items,
        aumid_display_name: "Fit to Size",
        aumid_icon_uri: exe.to_string(),
        uninstall: UninstallEntry {
            display_name: "Fit to Size",
            display_version: env!("CARGO_PKG_VERSION"),
            publisher: "Fit to Size",
            display_icon: format!("\"{exe}\",0"),
            install_location,
            url_info_about: "https://github.com/Fawzan1509/fit-to-size",
            uninstall_string: format!("\"{exe}\" --uninstall-app"),
            quiet_uninstall_string: format!("\"{exe}\" --uninstall --purge-logs"),
            estimated_size_kb: exe_size_kb.max(1),
        },
    })
}

fn install_at(
    hkcu: &RegKey,
    root_path: &str,
    aumid_path: &str,
    uninstall_path: &str,
    exe: &str,
    exe_size_kb: u32,
    presets: &[u64],
) -> Result<Vec<u64>> {
    let spec = build_install_spec(exe, exe_size_kb, presets)?;

    // Clear stale submenu entries so re-running `--install --presets ...` replaces old presets.
    delete_subkey_if_present(hkcu, &format!(r"{root_path}\shell"))?;

    let (root, _) = hkcu.create_subkey(root_path)?;
    root.set_value("MUIVerb", &"Compress to...")?;
    root.set_value("Icon", &spec.icon)?;
    root.set_value("SubCommands", &"")?; // empty string => cascading menu from the `shell` subkey
    // Only show the menu for file types we can actually handle.
    root.set_value("AppliesTo", &spec.applies_to)?;

    for item in &spec.items {
        let (sub, _) = hkcu.create_subkey(format!(r"{root_path}\shell\{}", item.key_name))?;
        sub.set_value("MUIVerb", &item.label)?;
        if let Some(flags) = item.command_flags {
            sub.set_value("CommandFlags", &flags)?;
        }
        let (cmd, _) = sub.create_subkey("command")?;
        cmd.set_value("", &item.command)?;
    }

    let (aumid, _) = hkcu.create_subkey(aumid_path)?;
    aumid.set_value("DisplayName", &spec.aumid_display_name)?;
    aumid.set_value("IconUri", &spec.aumid_icon_uri)?;

    // Register in Windows Settings -> Apps -> Installed apps (HKCU, no admin required).
    let (uninst, _) = hkcu.create_subkey(uninstall_path)?;
    uninst.set_value("DisplayName", &spec.uninstall.display_name)?;
    uninst.set_value("DisplayVersion", &spec.uninstall.display_version)?;
    uninst.set_value("Publisher", &spec.uninstall.publisher)?;
    uninst.set_value("DisplayIcon", &spec.uninstall.display_icon)?;
    uninst.set_value("InstallLocation", &spec.uninstall.install_location)?;
    uninst.set_value("URLInfoAbout", &spec.uninstall.url_info_about)?;
    uninst.set_value("UninstallString", &spec.uninstall.uninstall_string)?;
    uninst.set_value("QuietUninstallString", &spec.uninstall.quiet_uninstall_string)?;
    uninst.set_value("NoModify", &1u32)?;
    uninst.set_value("NoRepair", &1u32)?;
    uninst.set_value("EstimatedSize", &spec.uninstall.estimated_size_kb)?;

    Ok(spec.presets)
}

fn uninstall_at(
    hkcu: &RegKey,
    root_path: &str,
    aumid_path: &str,
    uninstall_path: &str,
) -> Result<()> {
    delete_subkey_if_present(hkcu, root_path)?;
    delete_subkey_if_present(hkcu, aumid_path)?;
    delete_subkey_if_present(hkcu, uninstall_path)?;
    Ok(())
}

fn delete_subkey_if_present(hkcu: &RegKey, path: &str) -> Result<()> {
    match hkcu.delete_subkey_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn start_menu_shortcut_path() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(
        PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Fit to Size.lnk"),
    )
}

fn applies_to() -> String {
    compressor::all_extensions()
        .map(|e| format!("System.FileExtension:=\".{e}\""))
        .collect::<Vec<_>>()
        .join(" OR ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_presets_defaults_and_deduplicates() {
        assert_eq!(normalize_presets(&[]).unwrap(), vec![2, 10, 25]);
        assert_eq!(normalize_presets(&[5, 15, 5, 50]).unwrap(), vec![5, 15, 50]);
        assert!(normalize_presets(&[0]).is_err());
        assert!(normalize_presets(&[5000]).is_err());
    }

    #[test]
    fn install_spec_builds_dynamic_applies_to_and_presets() {
        let exe = r"C:\Tools\fit-to-size.exe";
        let def = build_install_spec(exe, 1428, &[]).unwrap();
        assert_eq!(def.presets, vec![2, 10, 25]);
        assert_eq!(def.icon, "\"C:\\Tools\\fit-to-size.exe\",0");
        assert!(def.applies_to.contains("System.FileExtension:=\".jpg\""));
        assert!(def.applies_to.contains("System.FileExtension:=\".pdf\""));
        assert_eq!(def.aumid_display_name, "Fit to Size");
        assert_eq!(def.aumid_icon_uri, exe);
        assert_eq!(def.uninstall.display_name, "Fit to Size");
        assert_eq!(def.uninstall.install_location, r"C:\Tools");
        assert_eq!(
            def.uninstall.uninstall_string,
            "\"C:\\Tools\\fit-to-size.exe\" --uninstall-app"
        );
        assert_eq!(
            def.uninstall.quiet_uninstall_string,
            "\"C:\\Tools\\fit-to-size.exe\" --uninstall --purge-logs"
        );
        assert_eq!(def.uninstall.estimated_size_kb, 1428);
        assert_eq!(
            def.items.iter().map(|i| i.key_name.as_str()).collect::<Vec<_>>(),
            vec![
                "001_2mb",
                "002_10mb",
                "003_25mb",
                "04_50pct",
                "05_25pct",
                "998_custom",
                "999_custom_replace",
            ]
        );

        let custom = build_install_spec(exe, 1428, &[5, 50]).unwrap();
        assert_eq!(
            custom.items,
            vec![
                SubMenuItem {
                    key_name: "001_5mb".to_string(),
                    label: "Under 5 MB".to_string(),
                    command: "\"C:\\Tools\\fit-to-size.exe\" --file \"%1\" --target-mb 5"
                        .to_string(),
                    command_flags: None,
                },
                SubMenuItem {
                    key_name: "002_50mb".to_string(),
                    label: "Under 50 MB".to_string(),
                    command: "\"C:\\Tools\\fit-to-size.exe\" --file \"%1\" --target-mb 50"
                        .to_string(),
                    command_flags: None,
                },
                SubMenuItem {
                    key_name: "04_50pct".to_string(),
                    label: "Shrink to 50%".to_string(),
                    command: "\"C:\\Tools\\fit-to-size.exe\" --file \"%1\" --target-percent 50"
                        .to_string(),
                    command_flags: Some(0x20),
                },
                SubMenuItem {
                    key_name: "05_25pct".to_string(),
                    label: "Shrink to 25%".to_string(),
                    command: "\"C:\\Tools\\fit-to-size.exe\" --file \"%1\" --target-percent 25"
                        .to_string(),
                    command_flags: None,
                },
                SubMenuItem {
                    key_name: "998_custom".to_string(),
                    label: "Custom size...".to_string(),
                    command: "\"C:\\Tools\\fit-to-size.exe\" --file \"%1\" --custom".to_string(),
                    command_flags: None,
                },
                SubMenuItem {
                    key_name: "999_custom_replace".to_string(),
                    label: "Custom size (replace original)...".to_string(),
                    command: "\"C:\\Tools\\fit-to-size.exe\" --file \"%1\" --custom --replace"
                        .to_string(),
                    command_flags: None,
                },
            ]
        );
    }

    #[test]
    fn install_and_uninstall_roundtrip_under_isolated_hkcu_key() {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let pid = std::process::id();
        let test_base = format!(r"Software\FitToSizeTest_{pid}");
        let root_path = format!(r"{test_base}\ShellRoot");
        let aumid_path = format!(r"{test_base}\Aumid");
        let uninstall_path = format!(r"{test_base}\Uninstall");
        let exe = r"C:\Tools\fit-to-size.exe";

        // Sandboxed environments block HKCU writes with PermissionDenied; skip live-HKCU write check there.
        if let Err(e) = hkcu.create_subkey(&test_base) {
            if e.kind() == ErrorKind::PermissionDenied {
                return;
            }
            panic!("unexpected HKCU error: {e}");
        }

        let installed =
            install_at(&hkcu, &root_path, &aumid_path, &uninstall_path, exe, 1428, &[]).unwrap();
        assert_eq!(installed, vec![2, 10, 25]);

        let installed_custom = install_at(
            &hkcu,
            &root_path,
            &aumid_path,
            &uninstall_path,
            exe,
            1428,
            &[5, 50],
        )
        .unwrap();
        assert_eq!(installed_custom, vec![5, 50]);

        let shell = hkcu.open_subkey(format!(r"{root_path}\shell")).unwrap();
        let subkeys: Vec<String> = shell.enum_keys().map(|k| k.unwrap()).collect();
        assert_eq!(
            subkeys,
            vec![
                "001_5mb",
                "002_50mb",
                "04_50pct",
                "05_25pct",
                "998_custom",
                "999_custom_replace",
            ]
        );
        let flags_50: u32 = shell
            .open_subkey("04_50pct")
            .unwrap()
            .get_value("CommandFlags")
            .unwrap();
        assert_eq!(flags_50, 0x20);

        let uninst = hkcu.open_subkey(&uninstall_path).unwrap();
        assert_eq!(uninst.get_value::<String, _>("DisplayName").unwrap(), "Fit to Size");
        assert_eq!(uninst.get_value::<u32, _>("EstimatedSize").unwrap(), 1428);

        uninstall_at(&hkcu, &root_path, &aumid_path, &uninstall_path).unwrap();
        assert!(hkcu.open_subkey(&root_path).is_err());
        assert!(hkcu.open_subkey(&aumid_path).is_err());
        assert!(hkcu.open_subkey(&uninstall_path).is_err());
        uninstall_at(&hkcu, &root_path, &aumid_path, &uninstall_path).unwrap();

        let _ = hkcu.delete_subkey_all(&test_base);
    }
}
