use anyhow::{bail, Context, Result};
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

pub mod extra;
pub mod image;
pub mod video;

const MB: u64 = 1024 * 1024;
const SAFETY: f64 = 0.95;

pub const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp", "tif", "tiff"];
pub const FFMPEG_IMAGE_EXTS: &[&str] = &["heic", "heif", "avif"];
pub const VIDEO_EXTS: &[&str] = &["mp4", "mov", "mkv", "webm", "avi", "gif"];
pub const AUDIO_EXTS: &[&str] = &["mp3", "wav", "flac", "m4a", "aac", "ogg", "opus"];
pub const PDF_EXTS: &[&str] = &["pdf"];

pub fn all_extensions() -> impl Iterator<Item = &'static str> {
    IMAGE_EXTS
        .iter()
        .chain(FFMPEG_IMAGE_EXTS)
        .chain(VIDEO_EXTS)
        .chain(AUDIO_EXTS)
        .chain(PDF_EXTS)
        .copied()
}

#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// Hard ceiling (the size the user asked for).
    pub limit: u64,
    /// What we aim for (95% of the limit).
    pub target: u64,
}

impl Budget {
    pub fn from_mb(mb: u64) -> Self {
        let limit = mb * MB;
        Self { limit, target: (limit as f64 * SAFETY) as u64 }
    }
}

pub enum Outcome {
    AlreadySmall,
    Done { output: PathBuf, size: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetMode {
    /// Inspect size and container/stream headroom first; skip if already under limit and use stream-copy when eligible.
    Smart,
    /// Force re-encoding even when the file is already under the limit or stream-copy eligible.
    Reencode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    FfmpegImage,
    Video { is_gif: bool },
    Audio,
    Pdf,
    ZipFallback,
}

pub struct Inspection {
    pub kind: Kind,
    pub input_size: u64,
    pub budget: Budget,
}

impl Inspection {
    pub fn already_within_limit(&self) -> bool {
        self.input_size <= self.budget.limit
    }
}

pub fn inspect(input: &Path, target_mb: u64) -> Result<Inspection> {
    if !input.is_file() {
        bail!("Not a file: {}", input.display());
    }
    Ok(Inspection {
        kind: detect(input),
        input_size: fs::metadata(input)?.len(),
        budget: Budget::from_mb(target_mb),
    })
}

fn detect(path: &Path) -> Kind {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let ext = ext.as_str();
    if IMAGE_EXTS.contains(&ext) {
        Kind::Image
    } else if FFMPEG_IMAGE_EXTS.contains(&ext) {
        Kind::FfmpegImage
    } else if VIDEO_EXTS.contains(&ext) {
        Kind::Video { is_gif: ext == "gif" }
    } else if AUDIO_EXTS.contains(&ext) {
        Kind::Audio
    } else if PDF_EXTS.contains(&ext) {
        Kind::Pdf
    } else {
        Kind::ZipFallback
    }
}

/// Ensures partial output files are removed if encoding fails, is cancelled, or panics.
pub struct OutputGuard {
    path: PathBuf,
    armed: bool,
}

impl OutputGuard {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            armed: true,
        }
    }

    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for OutputGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// `on_start` is called only if real work is about to happen
/// (so "Compressing..." isn't shown for files that are already small enough).
pub fn compress(
    input: &Path,
    target_mb: u64,
    mode: TargetMode,
    on_start: impl FnOnce(),
    mut on_progress: impl FnMut(&str),
) -> Result<Outcome> {
    let info = inspect(input, target_mb)?;
    let budget = info.budget;

    if mode == TargetMode::Smart && info.already_within_limit() {
        return Ok(Outcome::AlreadySmall);
    }
    on_start();

    match info.kind {
        Kind::Image => {
            let enc = image::compress_file(input, budget.target as usize)?;
            write_encoded(input, target_mb, enc)
        }
        Kind::FfmpegImage => {
            let enc = extra::compress_ffmpeg_image(input, budget.target as usize)?;
            write_encoded(input, target_mb, enc)
        }
        Kind::Video { is_gif } => {
            let output = output_path(input, target_mb, "mp4");
            let allow_stream_copy = mode == TargetMode::Smart;
            let size = video::compress_video(
                input,
                &output,
                budget,
                is_gif,
                allow_stream_copy,
                &mut on_progress,
            )?;
            Ok(Outcome::Done { output, size })
        }
        Kind::Audio => {
            let output = output_path(input, target_mb, "m4a");
            let size = video::compress_audio(input, &output, budget, &mut on_progress)?;
            Ok(Outcome::Done { output, size })
        }
        Kind::Pdf => {
            let pdf_out = output_path(input, target_mb, "pdf");
            let zip_out = output_path(input, target_mb, "zip");
            let (output, size) = extra::compress_pdf_or_zip(input, &pdf_out, &zip_out, budget)?;
            Ok(Outcome::Done { output, size })
        }
        Kind::ZipFallback => {
            let output = output_path(input, target_mb, "zip");
            let size = extra::compress_zip(input, &output, budget)?;
            Ok(Outcome::Done { output, size })
        }
    }
}

fn write_encoded(input: &Path, target_mb: u64, enc: image::Encoded) -> Result<Outcome> {
    let output = output_path(input, target_mb, enc.ext);
    let guard = OutputGuard::new(&output);
    fs::write(&output, &enc.bytes).context("Failed to write output file")?;
    guard.disarm();
    Ok(Outcome::Done { size: enc.bytes.len() as u64, output })
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn format_duration(secs: f64) -> String {
    let total = secs.round().max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// `<stem>_<target>mb.<ext>` next to the original; never overwrites anything.
pub fn output_path(input: &Path, target_mb: u64, ext: &str) -> PathBuf {
    let dir = input.parent().unwrap_or_else(|| Path::new("."));
    let stem = input.file_stem().unwrap_or_default().to_string_lossy();
    let mut candidate = dir.join(format!("{stem}_{target_mb}mb.{ext}"));
    let mut n = 1;
    while candidate.exists() || candidate == input {
        candidate = dir.join(format!("{stem}_{target_mb}mb ({n}).{ext}"));
        n += 1;
    }
    candidate
}

// ---------- process helpers (shared by video.rs and extra.rs) ----------

/// Spawns without flashing a console window and at below-normal CPU priority.
pub(crate) fn hidden_command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000 | 0x0000_4000); // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    }
    cmd
}

/// Prefer a binary bundled next to our exe, else rely on PATH.
pub(crate) fn tool_path(name: &str) -> PathBuf {
    let file = format!("{name}.exe");
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let bundled = dir.join(&file);
            if bundled.is_file() {
                return bundled;
            }
        }
    }
    PathBuf::from(file)
}

pub(crate) fn run_checked(mut cmd: Command) -> Result<Output> {
    let out = cmd.output().context(
        "Could not launch ffmpeg/ffprobe. Put ffmpeg.exe and ffprobe.exe next to this program or on your PATH.",
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(4).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        bail!("ffmpeg failed: {}", tail.join(" | "));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_mode_skips_within_limit_and_output_path_avoids_collisions() {
        let dir = std::env::temp_dir().join(format!("fts_smart_mod_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let small_png = dir.join("small.png");
        fs::write(&small_png, vec![0u8; 1024]).unwrap();

        let info = inspect(&small_png, 1).unwrap();
        assert_eq!(info.kind, Kind::Image);
        assert!(info.already_within_limit());

        let mut started = false;
        let outcome = compress(
            &small_png,
            1,
            TargetMode::Smart,
            || started = true,
            |_| {},
        )
        .unwrap();
        assert!(matches!(outcome, Outcome::AlreadySmall));
        assert!(!started, "on_start must not fire when already within budget.limit");

        // Collision avoidance: base -> (1) -> (2)
        let p0 = output_path(&small_png, 1, "jpg");
        assert_eq!(p0, dir.join("small_1mb.jpg"));
        fs::write(&p0, b"existing").unwrap();

        let p1 = output_path(&small_png, 1, "jpg");
        assert_eq!(p1, dir.join("small_1mb (1).jpg"));
        fs::write(&p1, b"existing1").unwrap();

        let p2 = output_path(&small_png, 1, "jpg");
        assert_eq!(p2, dir.join("small_1mb (2).jpg"));

        let _ = fs::remove_dir_all(&dir);
    }
}
