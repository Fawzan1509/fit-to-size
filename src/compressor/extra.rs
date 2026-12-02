use anyhow::{bail, Context, Result};
use crc32fast::Hasher;
use flate2::{write::DeflateEncoder, Compression};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use super::{format_bytes, hidden_command, image, run_checked, tool_path, Budget, OutputGuard};

pub(crate) struct TempFile(pub PathBuf);

impl TempFile {
    pub(crate) fn new(ext: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Self(std::env::temp_dir().join(format!("fts_tmp_{}_{}.{ext}", std::process::id(), nanos)))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Decodes HEIC/HEIF/AVIF via ffmpeg to a temporary PNG, then runs the standard image compressor.
pub fn compress_ffmpeg_image(input: &Path, target: usize) -> Result<image::Encoded> {
    let tmp = TempFile::new("png");
    let mut cmd = hidden_command(tool_path("ffmpeg"));
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"])
        .arg(input)
        .args(["-frames:v", "1"])
        .arg(&tmp.0);
    run_checked(cmd).context("Failed to decode image with ffmpeg")?;
    image::compress_file(&tmp.0, target)
}

fn find_ghostscript() -> Option<PathBuf> {
    for name in ["gswin64c", "gswin32c", "gs"] {
        let path = tool_path(name);
        if path.is_file() {
            return Some(path);
        }
        if let Ok(status) = hidden_command(&path).arg("--version").output() {
            if status.status.success() {
                return Some(path);
            }
        }
    }
    None
}

/// Attempts PDF compression via Ghostscript across increasingly aggressive presets.
/// Falls back to `.zip` only if Ghostscript is not available.
pub fn compress_pdf_or_zip(
    input: &Path,
    pdf_out: &Path,
    zip_out: &Path,
    budget: Budget,
) -> Result<(PathBuf, u64)> {
    if let Some(gs) = find_ghostscript() {
        let guard = OutputGuard::new(pdf_out);
        let presets: &[(&str, Option<u32>)] = &[
            ("/printer", None),
            ("/ebook", None),
            ("/screen", None),
            ("/screen", Some(96)),
        ];
        let mut smallest: Option<u64> = None;
        for (preset, dpi) in presets {
            let mut cmd = hidden_command(&gs);
            cmd.args([
                "-sDEVICE=pdfwrite",
                "-dCompatibilityLevel=1.4",
                "-dNOPAUSE",
                "-dQUIET",
                "-dBATCH",
            ])
            .arg(format!("-dPDFSETTINGS={preset}"));
            if let Some(d) = dpi {
                cmd.args([
                    "-dDownsampleColorImages=true",
                    "-dDownsampleGrayImages=true",
                    "-dDownsampleMonoImages=true",
                ])
                .arg(format!("-dColorImageResolution={d}"))
                .arg(format!("-dGrayImageResolution={d}"))
                .arg(format!("-dMonoImageResolution={d}"));
            }
            cmd.arg(format!("-sOutputFile={}", pdf_out.display()))
                .arg(input);

            let out = cmd.output().context("Failed to launch Ghostscript")?;
            if out.status.success() {
                if let Ok(meta) = fs::metadata(pdf_out) {
                    let len = meta.len();
                    smallest = Some(smallest.map_or(len, |prev| prev.min(len)));
                    if len <= budget.limit {
                        guard.disarm();
                        return Ok((pdf_out.to_path_buf(), len));
                    }
                }
            }
            let _ = fs::remove_file(pdf_out);
        }
        match smallest {
            Some(best) => bail!(
                "Ghostscript could not shrink this PDF under {} (smallest attempt was {})",
                format_bytes(budget.limit),
                format_bytes(best),
            ),
            None => bail!("Ghostscript failed to process this PDF"),
        }
    }

    // No Ghostscript installed: try .zip fallback if it actually fits under the limit.
    let size = compress_zip(input, zip_out, budget).with_context(|| {
        "Ghostscript (gswin64c.exe) is not installed and ZIP fallback could not reach the target size"
    })?;
    Ok((zip_out.to_path_buf(), size))
}

/// Writes a standard single-entry Deflate ZIP archive and ensures it fits under `budget.limit`.
pub fn compress_zip(input: &Path, output: &Path, budget: Budget) -> Result<u64> {
    let guard = OutputGuard::new(output);
    let entry_name = input
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "file".to_string());

    let mut src = File::open(input).with_context(|| format!("Cannot open {}", input.display()))?;
    let mut hasher = Hasher::new();
    let mut uncompressed_size: u64 = 0;

    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        encoder.write_all(&buf[..n])?;
        uncompressed_size += n as u64;
    }
    let crc = hasher.finalize();
    let compressed = encoder.finish()?;

    if uncompressed_size > u32::MAX as u64 || compressed.len() > u32::MAX as usize {
        bail!("File is too large for standard ZIP format (> 4 GiB)");
    }

    let archive = build_zip_bytes(entry_name.as_bytes(), crc, uncompressed_size as u32, &compressed);
    if archive.len() as u64 > budget.limit {
        bail!(
            "ZIP compression produced {:.2} MB, which exceeds the {:.2} MB limit",
            archive.len() as f64 / (1024.0 * 1024.0),
            budget.limit as f64 / (1024.0 * 1024.0)
        );
    }

    fs::write(output, &archive).context("Failed to write ZIP output")?;
    guard.disarm();
    Ok(archive.len() as u64)
}

fn build_zip_bytes(name: &[u8], crc: u32, uncompressed_len: u32, compressed: &[u8]) -> Vec<u8> {
    let comp_len = compressed.len() as u32;
    let name_len = name.len() as u16;
    let mut out = Vec::with_capacity(30 + name.len() + compressed.len() + 46 + name.len() + 22);

    // Local file header
    out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
    out.extend_from_slice(&20_u16.to_le_bytes()); // version needed: 2.0
    out.extend_from_slice(&0x0800_u16.to_le_bytes()); // UTF-8 filename flag
    out.extend_from_slice(&8_u16.to_le_bytes()); // compression method: deflate
    out.extend_from_slice(&0_u16.to_le_bytes()); // mod time
    out.extend_from_slice(&0x5421_u16.to_le_bytes()); // mod date
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&comp_len.to_le_bytes());
    out.extend_from_slice(&uncompressed_len.to_le_bytes());
    out.extend_from_slice(&name_len.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes()); // extra len
    out.extend_from_slice(name);
    out.extend_from_slice(compressed);

    let cd_offset = out.len() as u32;

    // Central directory header
    out.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
    out.extend_from_slice(&20_u16.to_le_bytes()); // version made by
    out.extend_from_slice(&20_u16.to_le_bytes()); // version needed
    out.extend_from_slice(&0x0800_u16.to_le_bytes()); // UTF-8
    out.extend_from_slice(&8_u16.to_le_bytes()); // deflate
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0x5421_u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&comp_len.to_le_bytes());
    out.extend_from_slice(&uncompressed_len.to_le_bytes());
    out.extend_from_slice(&name_len.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes()); // extra
    out.extend_from_slice(&0_u16.to_le_bytes()); // comment
    out.extend_from_slice(&0_u16.to_le_bytes()); // disk start
    out.extend_from_slice(&0_u16.to_le_bytes()); // internal attrs
    out.extend_from_slice(&0_u32.to_le_bytes()); // external attrs
    out.extend_from_slice(&0_u32.to_le_bytes()); // local header offset
    out.extend_from_slice(name);

    let cd_size = (out.len() as u32) - cd_offset;

    // End of central directory record
    out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());

    out
}

/// Moves `path` to the Windows Recycle Bin using `SHFileOperationW`.
pub fn move_to_recycle_bin(path: &Path) -> Result<()> {
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE,
        SHFILEOPSTRUCTW,
    };

    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_string_lossy();
    let trimmed = s.trim_start_matches(r"\\?\");
    let wide: Vec<u16> = trimmed.encode_utf16().chain([0, 0]).collect();

    let mut op = SHFILEOPSTRUCTW {
        hwnd: std::ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: wide.as_ptr(),
        pTo: std::ptr::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };

    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 || op.fAnyOperationsAborted != 0 {
        bail!("Could not move original file to Recycle Bin (code {rc})");
    }
    Ok(())
}

/// Prompts the user for a target size in MB when `--custom` is used.
pub fn prompt_target_mb() -> Result<Option<f64>> {
    let script = r#"Add-Type -AssemblyName Microsoft.VisualBasic; $v = [Microsoft.VisualBasic.Interaction]::InputBox('Enter target size limit in MB (e.g. 2, 1.5, 10):', 'Fit to Size', '10'); Write-Output $v"#;
    let mut cmd = Command::new("powershell");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", script]);
    let out = cmd.output().context("Failed to launch custom size dialog")?;
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return Ok(None);
    }
    let val: f64 = raw
        .parse()
        .with_context(|| format!("Invalid size '{raw}'. Please enter a number of MB (> 0 and <= 4096)."))?;
    if !val.is_finite() || val <= 0.0 || val > 4096.0 {
        bail!("Target size must be greater than 0 and at most 4096 MB");
    }
    Ok(Some(val))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::DeflateDecoder;

    #[test]
    fn zip_roundtrip_is_valid_deflate_archive() {
        let dir = std::env::temp_dir().join(format!("fts_zip_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let input = dir.join("sample_notes.txt");
        let output = dir.join("sample_notes_1mb.zip");
        let payload = "Hello FitToSize! ".repeat(500);
        fs::write(&input, &payload).unwrap();

        let budget = Budget::from_mb(1.0);
        let size = compress_zip(&input, &output, budget).unwrap();
        assert!(size < payload.len() as u64);

        let bytes = fs::read(&output).unwrap();
        assert_eq!(&bytes[0..4], &0x0403_4b50_u32.to_le_bytes());

        // Extract local header payload and inflate it back
        let name_len = u16::from_le_bytes([bytes[26], bytes[27]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[28], bytes[29]]) as usize;
        let comp_len = u32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]) as usize;
        let data_start = 30 + name_len + extra_len;
        let mut decoder = DeflateDecoder::new(&bytes[data_start..data_start + comp_len]);
        let mut recovered = String::new();
        decoder.read_to_string(&mut recovered).unwrap();
        assert_eq!(recovered, payload);

        let _ = fs::remove_dir_all(&dir);
    }
}
