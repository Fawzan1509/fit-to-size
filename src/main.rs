#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clipboard;
mod compressor;
mod log;
mod notify;
mod queue;
mod registry;

use anyhow::{Context, Result};
use clap::{ArgGroup, Parser, ValueEnum};
use compressor::{extra, CompressOptions, Outcome, TargetMode, TargetSpec};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ModeArg {
    Smart,
    Reencode,
}

impl From<ModeArg> for TargetMode {
    fn from(value: ModeArg) -> Self {
        match value {
            ModeArg::Smart => TargetMode::Smart,
            ModeArg::Reencode => TargetMode::Reencode,
        }
    }
}

fn parse_target_mb(s: &str) -> std::result::Result<f64, String> {
    let val: f64 = s
        .parse()
        .map_err(|_| format!("invalid MB value '{s}'"))?;
    if !val.is_finite() || val <= 0.0 || val > 4096.0 {
        return Err("target MB must be greater than 0 and at most 4096".to_string());
    }
    Ok(val)
}

#[derive(Parser)]
#[command(name = "fit-to-size", version, about = "Right-click 'Compress to...' for Windows")]
#[command(group(ArgGroup::new("action").required(true).args(["install", "uninstall", "uninstall_app", "file", "copy_only"])))]
#[command(group(ArgGroup::new("target").args(["target_mb", "target_percent", "custom"])))]
struct Cli {
    /// Add the Explorer context menu (current user, no admin needed)
    #[arg(long)]
    install: bool,

    /// Comma-separated preset limits in MB for --install (default: 2,10,25)
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "MB",
        requires = "install",
        value_parser = clap::value_parser!(u64).range(1..=4096)
    )]
    presets: Vec<u64>,

    /// Remove the Explorer context menu, toast AppUserModelID, and Windows Apps entry
    #[arg(long)]
    uninstall: bool,

    /// Interactive uninstall flow launched from Windows Settings -> Apps
    #[arg(long, hide = true)]
    uninstall_app: bool,

    /// Also remove %LOCALAPPDATA%\FitToSize\log.txt when uninstalling
    #[arg(long, requires = "uninstall")]
    purge_logs: bool,

    /// File to compress
    #[arg(long, value_name = "PATH", requires = "target")]
    file: Option<PathBuf>,

    /// Size limit in MB (e.g. 2, 1.5, 10)
    #[arg(long, value_name = "MB", value_parser = parse_target_mb)]
    target_mb: Option<f64>,

    /// Target percentage of original file size (5 - 95)
    #[arg(long, value_name = "PERCENT", value_parser = clap::value_parser!(u8).range(5..=95))]
    target_percent: Option<u8>,

    /// Prompt for a custom target size in MB
    #[arg(long)]
    custom: bool,

    /// Copy the given file path onto the Windows clipboard as a file drop list (CF_HDROP)
    #[arg(long, value_name = "PATH")]
    copy_only: Option<PathBuf>,

    /// Move the original file to the Recycle Bin after successful compression
    #[arg(long)]
    replace: bool,

    /// Preserve original metadata instead of stripping EXIF/GPS/container tags
    #[arg(long)]
    keep_metadata: bool,

    /// Convert a video clip to an animated GIF instead of MP4
    #[arg(long)]
    to_gif: bool,

    /// Compression mode: smart (skip if under limit, stream-copy when eligible) or reencode
    #[arg(long, value_enum, default_value_t = ModeArg::Smart)]
    mode: ModeArg,
}

const TITLE: &str = "Fit to Size";

fn main() {
    if std::env::args_os().len() <= 1 {
        if let Err(e) = interactive_setup() {
            log::error(&format!("{e:#}"));
            notify::show("Fit to Size: error", &format!("{e:#}"));
            std::process::exit(1);
        }
        return;
    }

    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            log::error(&format!("CLI parse error: {e}"));
            // No console in release builds, so surface parse errors as a toast.
            notify::show(TITLE, &e.to_string());
            std::process::exit(2);
        }
    };
    if let Err(e) = run(cli) {
        log::error(&format!("{e:#}"));
        notify::show("Fit to Size: error", &format!("{e:#}"));
        std::process::exit(1);
    }
}

fn show_message_box(text: &str, flags: u32) -> i32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW;
    let title_w: Vec<u16> = TITLE.encode_utf16().chain(Some(0)).collect();
    let text_w: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe { MessageBoxW(std::ptr::null_mut(), text_w.as_ptr(), title_w.as_ptr(), flags) }
}

fn interactive_setup() -> Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDNO, IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO, MB_YESNOCANCEL,
    };

    if registry::is_installed() {
        let choice = show_message_box(
            "Fit to Size is already installed in your Explorer right-click menu.\n\n\
             How to use:\n\
             Right-click a supported file -> Show more options -> Compress to...\n\n\
             - Click Yes to reinstall/refresh the menu\n\
             - Click No to uninstall the menu\n\
             - Click Cancel to close",
            MB_YESNOCANCEL | MB_ICONINFORMATION,
        );
        match choice {
            IDYES => {
                let installed = registry::install(&[])?;
                let list = installed
                    .iter()
                    .map(|mb| format!("{mb} MB"))
                    .collect::<Vec<_>>()
                    .join(", ");
                log::info(&format!("Context menu reinstalled via GUI ({list})"));
                show_message_box(
                    &format!("Context menu reinstalled ({list}).\n\nRight-click any supported file -> Show more options -> Compress to..."),
                    MB_OK | MB_ICONINFORMATION,
                );
            }
            IDNO => {
                registry::uninstall()?;
                log::info("Context menu removed via GUI");
                show_message_box(
                    "Context menu removed. Your log file was preserved.",
                    MB_OK | MB_ICONINFORMATION,
                );
            }
            _ => {}
        }
    } else {
        let choice = show_message_box(
            "Fit to Size adds 'Compress to...' to your Windows Explorer right-click menu.\n\n\
             Install the context menu for your current user now?",
            MB_YESNO | MB_ICONQUESTION,
        );
        if choice == IDYES {
            let installed = registry::install(&[])?;
            let list = installed
                .iter()
                .map(|mb| format!("{mb} MB"))
                .collect::<Vec<_>>()
                .join(", ");
            log::info(&format!("Context menu installed via GUI ({list})"));
            show_message_box(
                &format!("Context menu installed ({list})!\n\nOn Windows 11, right-click any supported file -> Show more options -> Compress to..."),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }
    Ok(())
}

fn uninstall_from_windows_apps() -> Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO,
    };

    let choice = show_message_box(
        "Uninstall Fit to Size?\n\n\
         This will remove the Explorer 'Compress to...' context menu, \
         Windows Apps entry, and Fit to Size logs.",
        MB_YESNO | MB_ICONQUESTION,
    );
    if choice != IDYES {
        return Ok(());
    }

    registry::uninstall()?;
    log::purge()?;

    let exe_note = std::env::current_exe()
        .ok()
        .map(|p| {
            let s = p.to_string_lossy();
            format!(
                "\n\nYou can also delete the standalone executable if you no longer need it:\n{}",
                s.trim_start_matches(r"\\?\")
            )
        })
        .unwrap_or_default();

    show_message_box(
        &format!("Fit to Size has been uninstalled from Windows.{exe_note}"),
        MB_OK | MB_ICONINFORMATION,
    );
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    if cli.install {
        let installed = registry::install(&cli.presets)?;
        let list = installed
            .iter()
            .map(|mb| format!("{mb} MB"))
            .collect::<Vec<_>>()
            .join(", ");
        log::info(&format!("Context menu installed (presets: {list})"));
        notify::show(TITLE, &format!("Context menu installed ({list})."));
        return Ok(());
    }
    if cli.uninstall {
        registry::uninstall()?;
        if cli.purge_logs {
            log::purge()?;
            notify::show(TITLE, "Context menu and logs removed.");
        } else {
            log::info("Context menu removed");
            notify::show(TITLE, "Context menu removed.");
        }
        return Ok(());
    }
    if cli.uninstall_app {
        return uninstall_from_windows_apps();
    }

    if let Some(path) = cli.copy_only {
        clipboard::copy_file(&path)?;
        log::info(&format!("Copied file to clipboard: {}", path.display()));
        return Ok(());
    }

    let file = cli.file.context("--file is required")?;
    let spec = if let Some(mb) = cli.target_mb {
        TargetSpec::Mb(mb)
    } else if let Some(pct) = cli.target_percent {
        TargetSpec::Percent(pct)
    } else if cli.custom {
        match extra::prompt_target_mb()? {
            Some(mb) => TargetSpec::Mb(mb),
            None => return Ok(()),
        }
    } else {
        anyhow::bail!("--target-mb, --target-percent, or --custom is required");
    };

    let target_label = spec.describe();
    log::info(&format!(
        "Queued compression for {} (target={target_label}, replace={})",
        file.display(),
        cli.replace
    ));
    let queue = queue::QueueGuard::acquire()?;

    let opts = CompressOptions {
        mode: cli.mode.into(),
        keep_metadata: cli.keep_metadata,
        to_gif: cli.to_gif,
    };

    let outcome = compressor::compress(
        &file,
        spec,
        opts,
        || {
            notify::show(TITLE, "Compressing...");
        },
        |msg| {
            notify::show(TITLE, msg);
        },
    )?;

    match outcome {
        Outcome::AlreadySmall => {
            drop(queue);
            let msg = match spec {
                TargetSpec::Mb(_) => format!("File is already under {target_label}"),
                TargetSpec::Percent(_) => format!("File is already within {target_label}"),
            };
            log::info(&format!("{msg}: {}", file.display()));
            notify::show(TITLE, &msg);
        }
        Outcome::Done { output, size } => {
            if cli.replace {
                extra::move_to_recycle_bin(&file)?;
                log::info(&format!("Moved original to Recycle Bin: {}", file.display()));
            }
            drop(queue);
            let name = output.file_name().unwrap_or_default().to_string_lossy();
            log::info(&format!("Done ({size} bytes): {}", output.display()));
            notify::show_done(
                TITLE,
                &format!("Done: {:.1} MB\n{name}", size as f64 / (1024.0 * 1024.0)),
                &output,
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_custom_presets_and_purge_logs() {
        let cli = Cli::try_parse_from(["fit-to-size", "--install", "--presets", "5,15,50"]).unwrap();
        assert!(cli.install);
        assert_eq!(cli.presets, vec![5, 15, 50]);

        let cli_def = Cli::try_parse_from(["fit-to-size", "--install"]).unwrap();
        assert!(cli_def.install);
        assert!(cli_def.presets.is_empty());

        let cli_uninst = Cli::try_parse_from(["fit-to-size", "--uninstall"]).unwrap();
        assert!(cli_uninst.uninstall);
        assert!(!cli_uninst.purge_logs);

        let cli_purge = Cli::try_parse_from(["fit-to-size", "--uninstall", "--purge-logs"]).unwrap();
        assert!(cli_purge.uninstall);
        assert!(cli_purge.purge_logs);

        assert!(Cli::try_parse_from(["fit-to-size", "--presets", "5"]).is_err());
        assert!(Cli::try_parse_from(["fit-to-size", "--purge-logs"]).is_err());

        let cli_smart = Cli::try_parse_from(["fit-to-size", "--file", "a.mp4", "--target-mb", "2"]).unwrap();
        assert_eq!(cli_smart.mode, ModeArg::Smart);
        assert_eq!(cli_smart.target_mb, Some(2.0));

        let cli_frac = Cli::try_parse_from(["fit-to-size", "--file", "a.mp4", "--target-mb", "1.5"]).unwrap();
        assert_eq!(cli_frac.target_mb, Some(1.5));

        let cli_pct = Cli::try_parse_from(["fit-to-size", "--file", "a.mp4", "--target-percent", "50"]).unwrap();
        assert_eq!(cli_pct.target_percent, Some(50));
        assert!(Cli::try_parse_from(["fit-to-size", "--file", "a.mp4", "--target-percent", "5"]).is_ok());
        assert!(Cli::try_parse_from(["fit-to-size", "--file", "a.mp4", "--target-percent", "95"]).is_ok());
        assert!(Cli::try_parse_from(["fit-to-size", "--file", "a.mp4", "--target-percent", "4"]).is_err());
        assert!(Cli::try_parse_from(["fit-to-size", "--file", "a.mp4", "--target-percent", "96"]).is_err());
        assert!(Cli::try_parse_from(["fit-to-size", "--file", "a.mp4", "--target-mb", "0"]).is_err());
        assert!(Cli::try_parse_from([
            "fit-to-size", "--file", "a.mp4", "--target-mb", "2", "--target-percent", "50",
        ])
        .is_err());
        assert!(Cli::try_parse_from(["fit-to-size", "--file", "a.mp4"]).is_err());
        assert!(Cli::try_parse_from(["fit-to-size", "--file", "a.mp4", "--custom"]).is_ok());

        let cli_reencode = Cli::try_parse_from([
            "fit-to-size", "--file", "a.mp4", "--target-mb", "2", "--mode", "reencode",
        ])
        .unwrap();
        assert_eq!(cli_reencode.mode, ModeArg::Reencode);
        assert!(!cli_reencode.keep_metadata);
        assert!(!cli_reencode.to_gif);

        let cli_flags = Cli::try_parse_from([
            "fit-to-size", "--file", "a.mp4", "--target-mb", "2", "--keep-metadata", "--to-gif",
        ])
        .unwrap();
        assert!(cli_flags.keep_metadata);
        assert!(cli_flags.to_gif);

        let cli_copy = Cli::try_parse_from(["fit-to-size", "--copy-only", "out.mp4"]).unwrap();
        assert_eq!(cli_copy.copy_only, Some(PathBuf::from("out.mp4")));

        let cli_uninst_app = Cli::try_parse_from(["fit-to-size", "--uninstall-app"]).unwrap();
        assert!(cli_uninst_app.uninstall_app);
    }
}
