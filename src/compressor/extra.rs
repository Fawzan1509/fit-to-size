use anyhow::{bail, Context, Result};
use crc32fast::Hasher;
use flate2::{write::DeflateEncoder, Compression};
use std::{
    fs::{self, File},
    io::{BufWriter, Read, Seek, SeekFrom, Write},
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

    let total_size = write_streaming_zip(input, output, entry_name.as_bytes())?;
    if total_size > budget.limit {
        bail!(
            "ZIP compression produced {:.2} MB, which exceeds the {:.2} MB limit",
            total_size as f64 / (1024.0 * 1024.0),
            budget.limit as f64 / (1024.0 * 1024.0)
        );
    }

    guard.disarm();
    Ok(total_size)
}

fn write_streaming_zip(input: &Path, output: &Path, name: &[u8]) -> Result<u64> {
    let name_len = u16::try_from(name.len())
        .map_err(|_| anyhow::anyhow!("Filename is too long for standard ZIP format"))?;
    let mut src = File::open(input).with_context(|| format!("Cannot open {}", input.display()))?;
    let file = File::create(output)
        .with_context(|| format!("Failed to create ZIP output {}", output.display()))?;
    let mut writer = BufWriter::new(file);

    // Local file header with placeholder CRC32 and sizes (backpatched after Deflate completes).
    writer.write_all(&0x0403_4b50_u32.to_le_bytes())?;
    write_zip_common_fields(&mut writer, 0, 0, 0, name_len)?;
    writer.write_all(name)?;

    let data_start = 30_u64 + u64::from(name_len);
    let mut hasher = Hasher::new();
    let mut uncompressed_size: u64 = 0;
    let mut encoder = DeflateEncoder::new(writer, Compression::best());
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
    let mut writer = encoder.finish()?;
    writer.flush()?;

    let cd_offset = writer.stream_position()?;
    let compressed_size = cd_offset
        .checked_sub(data_start)
        .context("Invalid ZIP compressed stream position")?;

    let uncompressed_len = u32::try_from(uncompressed_size)
        .map_err(|_| anyhow::anyhow!("File is too large for standard ZIP format (> 4 GiB)"))?;
    let comp_len = u32::try_from(compressed_size)
        .map_err(|_| anyhow::anyhow!("File is too large for standard ZIP format (> 4 GiB)"))?;
    let cd_offset_u32 = u32::try_from(cd_offset)
        .map_err(|_| anyhow::anyhow!("File is too large for standard ZIP format (> 4 GiB)"))?;

    // Backpatch CRC32, compressed size, and uncompressed size in the local file header.
    writer.seek(SeekFrom::Start(14))?;
    writer.write_all(&crc.to_le_bytes())?;
    writer.write_all(&comp_len.to_le_bytes())?;
    writer.write_all(&uncompressed_len.to_le_bytes())?;

    writer.seek(SeekFrom::Start(cd_offset))?;

    // Central directory header
    writer.write_all(&0x0201_4b50_u32.to_le_bytes())?;
    writer.write_all(&20_u16.to_le_bytes())?; // version made by
    write_zip_common_fields(&mut writer, crc, comp_len, uncompressed_len, name_len)?;
    writer.write_all(&0_u16.to_le_bytes())?; // comment len
    writer.write_all(&0_u16.to_le_bytes())?; // disk start
    writer.write_all(&0_u16.to_le_bytes())?; // internal attrs
    writer.write_all(&0_u32.to_le_bytes())?; // external attrs
    writer.write_all(&0_u32.to_le_bytes())?; // local header offset
    writer.write_all(name)?;

    let eocd_offset = writer.stream_position()?;
    let cd_size_u64 = eocd_offset
        .checked_sub(cd_offset)
        .context("Invalid ZIP central directory offset")?;
    let cd_size = u32::try_from(cd_size_u64)
        .map_err(|_| anyhow::anyhow!("File is too large for standard ZIP format (> 4 GiB)"))?;

    // End of central directory record
    writer.write_all(&0x0605_4b50_u32.to_le_bytes())?;
    writer.write_all(&0_u16.to_le_bytes())?;
    writer.write_all(&0_u16.to_le_bytes())?;
    writer.write_all(&1_u16.to_le_bytes())?;
    writer.write_all(&1_u16.to_le_bytes())?;
    writer.write_all(&cd_size.to_le_bytes())?;
    writer.write_all(&cd_offset_u32.to_le_bytes())?;
    writer.write_all(&0_u16.to_le_bytes())?;

    writer.flush()?;
    let total_len = writer.stream_position()?;
    Ok(total_len)
}

fn write_zip_common_fields<W: Write>(
    writer: &mut W,
    crc: u32,
    comp_len: u32,
    uncompressed_len: u32,
    name_len: u16,
) -> std::io::Result<()> {
    writer.write_all(&20_u16.to_le_bytes())?; // version needed: 2.0
    writer.write_all(&0x0800_u16.to_le_bytes())?; // UTF-8 filename flag
    writer.write_all(&8_u16.to_le_bytes())?; // compression method: deflate
    writer.write_all(&0_u16.to_le_bytes())?; // mod time
    writer.write_all(&0x5421_u16.to_le_bytes())?; // mod date
    writer.write_all(&crc.to_le_bytes())?;
    writer.write_all(&comp_len.to_le_bytes())?;
    writer.write_all(&uncompressed_len.to_le_bytes())?;
    writer.write_all(&name_len.to_le_bytes())?;
    writer.write_all(&0_u16.to_le_bytes())?; // extra len
    Ok(())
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
    let out = cmd
        .output()
        .context("Failed to launch custom size dialog")?;
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return Ok(None);
    }
    let val: f64 = raw.parse().with_context(|| {
        format!("Invalid size '{raw}'. Please enter a number of MB (> 0 and <= 4096).")
    })?;
    if !val.is_finite() || val <= 0.0 || val > 4096.0 {
        bail!("Target size must be greater than 0 and at most 4096 MB");
    }
    Ok(Some(val))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::DeflateDecoder;

    fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
    }

    fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ])
    }

    fn assert_valid_single_entry_zip(bytes: &[u8], expected_name: &str, expected_payload: &[u8]) {
        // Local file header
        assert_eq!(read_u32_le(bytes, 0), 0x0403_4b50);
        assert_eq!(read_u16_le(bytes, 6) & 0x0800, 0x0800);
        assert_eq!(read_u16_le(bytes, 8), 8);
        let lfh_crc = read_u32_le(bytes, 14);
        let lfh_comp_len = read_u32_le(bytes, 18) as usize;
        let lfh_uncomp_len = read_u32_le(bytes, 22) as usize;
        let name_len = read_u16_le(bytes, 26) as usize;
        let extra_len = read_u16_le(bytes, 28) as usize;

        let mut expected_hasher = Hasher::new();
        expected_hasher.update(expected_payload);
        let expected_crc = expected_hasher.finalize();

        assert_eq!(lfh_crc, expected_crc);
        assert_eq!(lfh_uncomp_len, expected_payload.len());
        assert_eq!(
            std::str::from_utf8(&bytes[30..30 + name_len]).unwrap(),
            expected_name
        );

        let data_start = 30 + name_len + extra_len;
        let cd_offset = data_start + lfh_comp_len;
        let mut decoder = DeflateDecoder::new(&bytes[data_start..cd_offset]);
        let mut recovered = Vec::new();
        decoder.read_to_end(&mut recovered).unwrap();
        assert_eq!(recovered, expected_payload);

        // Central directory header
        assert_eq!(read_u32_le(bytes, cd_offset), 0x0201_4b50);
        assert_eq!(read_u16_le(bytes, cd_offset + 8) & 0x0800, 0x0800);
        assert_eq!(read_u16_le(bytes, cd_offset + 10), 8);
        assert_eq!(read_u32_le(bytes, cd_offset + 16), lfh_crc);
        assert_eq!(read_u32_le(bytes, cd_offset + 20) as usize, lfh_comp_len);
        assert_eq!(read_u32_le(bytes, cd_offset + 24) as usize, lfh_uncomp_len);
        assert_eq!(read_u16_le(bytes, cd_offset + 28) as usize, name_len);
        assert_eq!(read_u32_le(bytes, cd_offset + 42), 0); // local header offset
        assert_eq!(
            std::str::from_utf8(&bytes[cd_offset + 46..cd_offset + 46 + name_len]).unwrap(),
            expected_name
        );

        let expected_cd_size = 46 + name_len;
        let eocd_offset = cd_offset + expected_cd_size;
        assert_eq!(eocd_offset + 22, bytes.len());

        // End of central directory record
        assert_eq!(read_u32_le(bytes, eocd_offset), 0x0605_4b50);
        assert_eq!(read_u16_le(bytes, eocd_offset + 8), 1);
        assert_eq!(read_u16_le(bytes, eocd_offset + 10), 1);
        assert_eq!(
            read_u32_le(bytes, eocd_offset + 12) as usize,
            expected_cd_size
        );
        assert_eq!(read_u32_le(bytes, eocd_offset + 16) as usize, cd_offset);
    }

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
        assert_eq!(bytes.len() as u64, size);
        assert_valid_single_entry_zip(&bytes, "sample_notes.txt", payload.as_bytes());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zip_supports_unicode_filename_and_empty_input() {
        let dir = std::env::temp_dir().join(format!("fts_zip_empty_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let input = dir.join("résumé_日本語.txt");
        let output = dir.join("empty.zip");
        fs::write(&input, b"").unwrap();

        let size = compress_zip(&input, &output, Budget::from_mb(1.0)).unwrap();
        let bytes = fs::read(&output).unwrap();
        assert_eq!(bytes.len() as u64, size);
        assert_valid_single_entry_zip(&bytes, "résumé_日本語.txt", b"");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zip_impossible_budget_cleans_up_partial_output() {
        let dir = std::env::temp_dir().join(format!("fts_zip_fail_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let input = dir.join("payload.bin");
        let output = dir.join("payload_tiny.zip");
        fs::write(&input, vec![0x5A; 4096]).unwrap();

        let err = compress_zip(&input, &output, Budget::from_mb(0.00001)).unwrap_err();
        assert!(err.to_string().contains("exceeds"));
        assert!(
            !output.exists(),
            "OutputGuard must delete oversized ZIP output"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
