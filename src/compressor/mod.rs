use anyhow::{bail, Context, Result};
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

pub mod audio;
pub mod extra;
pub mod gif;
pub mod image;
pub mod video;

const MB: u64 = 1024 * 1024;
const SAFETY: f64 = 0.95;

pub const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp", "tif", "tiff"];
pub const FFMPEG_IMAGE_EXTS: &[&str] = &["heic", "heif", "avif"];
pub const VIDEO_EXTS: &[&str] = &["mp4", "mov", "mkv", "webm", "avi"];
pub const GIF_EXTS: &[&str] = &["gif"];
pub const AUDIO_EXTS: &[&str] = &["mp3", "wav", "flac", "m4a", "aac", "ogg", "opus"];
pub const PDF_EXTS: &[&str] = &["pdf"];

pub fn all_extensions() -> impl Iterator<Item = &'static str> {
    IMAGE_EXTS
        .iter()
        .chain(FFMPEG_IMAGE_EXTS)
        .chain(VIDEO_EXTS)
        .chain(GIF_EXTS)
        .chain(AUDIO_EXTS)
        .chain(PDF_EXTS)
        .copied()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TargetSpec {
    Mb(f64),
    Percent(u8),
}

impl TargetSpec {
    pub fn suffix(self) -> String {
        match self {
            TargetSpec::Mb(mb) => format!("{}mb", format_mb_label(mb)),
            TargetSpec::Percent(pct) => format!("{pct}pct"),
        }
    }

    pub fn describe(self) -> String {
        match self {
            TargetSpec::Mb(mb) => format!("{} MB", format_mb_label(mb)),
            TargetSpec::Percent(pct) => format!("{pct}%"),
        }
    }
}

pub fn format_mb_label(mb: f64) -> String {
    let s = format!("{mb:.3}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_string()
}

#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// Hard ceiling (the size the user asked for).
    pub limit: u64,
    /// What we aim for (95% of the limit).
    pub target: u64,
}

impl Budget {
    pub fn from_mb(mb: f64) -> Self {
        let limit = (mb * MB as f64).round().max(1.0) as u64;
        Self::from_limit(limit)
    }

    pub fn from_percent(original_size: u64, percent: u8) -> Self {
        let limit = ((original_size as f64) * (percent as f64 / 100.0)) as u64;
        Self::from_limit(limit.max(1))
    }

    fn from_limit(limit: u64) -> Self {
        Self {
            limit,
            target: ((limit as f64 * SAFETY) as u64).max(1),
        }
    }
}

pub enum Outcome {
    AlreadySmall,
    Done { output: PathBuf, size: u64 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TargetMode {
    /// Inspect size and container/stream headroom first; skip if already under limit and use stream-copy when eligible.
    #[default]
    Smart,
    /// Force re-encoding even when the file is already under the limit or stream-copy eligible.
    Reencode,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CompressOptions {
    pub mode: TargetMode,
    pub keep_metadata: bool,
    pub to_gif: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    FfmpegImage,
    Video,
    Gif,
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

pub fn inspect(input: &Path, spec: TargetSpec) -> Result<Inspection> {
    if !input.is_file() {
        bail!("Not a file: {}", input.display());
    }
    let input_size = fs::metadata(input)?.len();
    let budget = match spec {
        TargetSpec::Mb(mb) => Budget::from_mb(mb),
        TargetSpec::Percent(pct) => Budget::from_percent(input_size, pct),
    };
    Ok(Inspection {
        kind: detect(input),
        input_size,
        budget,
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
        Kind::Video
    } else if GIF_EXTS.contains(&ext) {
        Kind::Gif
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
    spec: TargetSpec,
    opts: CompressOptions,
    on_start: impl FnOnce(),
    mut on_progress: impl FnMut(&str),
) -> Result<Outcome> {
    let info = inspect(input, spec)?;
    let budget = info.budget;

    if opts.mode == TargetMode::Smart && info.already_within_limit() {
        return Ok(Outcome::AlreadySmall);
    }
    on_start();

    let suffix = spec.suffix();
    match info.kind {
        Kind::Image => {
            let enc = image::compress_file(input, budget.target as usize)?;
            write_encoded(input, &suffix, enc)
        }
        Kind::FfmpegImage => {
            let enc = extra::compress_ffmpeg_image(input, budget.target as usize)?;
            write_encoded(input, &suffix, enc)
        }
        Kind::Video if opts.to_gif => {
            let output = output_path(input, &suffix, "gif");
            let size = gif::compress_to_gif(
                input,
                &output,
                budget,
                opts.keep_metadata,
                &mut on_progress,
            )?;
            Ok(Outcome::Done { output, size })
        }
        Kind::Gif => {
            let output = output_path(input, &suffix, "gif");
            let size = gif::compress_to_gif(
                input,
                &output,
                budget,
                opts.keep_metadata,
                &mut on_progress,
            )?;
            Ok(Outcome::Done { output, size })
        }
        Kind::Video => {
            let output = output_path(input, &suffix, "mp4");
            let allow_stream_copy = opts.mode == TargetMode::Smart;
            let size = video::compress_video(
                input,
                &output,
                budget,
                allow_stream_copy,
                opts.keep_metadata,
                &mut on_progress,
            )?;
            Ok(Outcome::Done { output, size })
        }
        Kind::Audio => {
            let is_mp3 = input
                .extension()
                .map(|e| e.eq_ignore_ascii_case("mp3"))
                .unwrap_or(false);
            let ext = if is_mp3 { "mp3" } else { "m4a" };
            let output = output_path(input, &suffix, ext);
            let size = audio::compress_audio(
                input,
                &output,
                budget,
                opts.keep_metadata,
                &mut on_progress,
            )?;
            Ok(Outcome::Done { output, size })
        }
        Kind::Pdf => {
            let pdf_out = output_path(input, &suffix, "pdf");
            let zip_out = output_path(input, &suffix, "zip");
            let (output, size) = extra::compress_pdf_or_zip(input, &pdf_out, &zip_out, budget)?;
            Ok(Outcome::Done { output, size })
        }
        Kind::ZipFallback => {
            let output = output_path(input, &suffix, "zip");
            let size = extra::compress_zip(input, &output, budget)?;
            Ok(Outcome::Done { output, size })
        }
    }
}

fn write_encoded(input: &Path, suffix: &str, enc: image::Encoded) -> Result<Outcome> {
    let output = output_path(input, suffix, enc.ext);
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

/// `<stem>_<suffix>.<ext>` next to the original; never overwrites anything.
pub fn output_path(input: &Path, suffix: &str, ext: &str) -> PathBuf {
    let dir = input.parent().unwrap_or_else(|| Path::new("."));
    let stem = input.file_stem().unwrap_or_default().to_string_lossy();
    let mut candidate = dir.join(format!("{stem}_{suffix}.{ext}"));
    let mut n = 1;
    while candidate.exists() || candidate == input {
        candidate = dir.join(format!("{stem}_{suffix} ({n}).{ext}"));
        n += 1;
    }
    candidate
}

// ---------- process helpers (shared by video.rs and extra.rs) ----------

pub(crate) fn apply_metadata_args(cmd: &mut Command, keep_metadata: bool) {
    if !keep_metadata {
        cmd.args(["-map_metadata", "-1"]);
    }
}

pub(crate) fn apply_faststart_args(cmd: &mut Command) {
    cmd.args(["-movflags", "+faststart"]);
}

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

        let info = inspect(&small_png, TargetSpec::Mb(1.0)).unwrap();
        assert_eq!(info.kind, Kind::Image);
        assert!(info.already_within_limit());

        let mut started = false;
        let outcome = compress(
            &small_png,
            TargetSpec::Mb(1.0),
            CompressOptions::default(),
            || started = true,
            |_| {},
        )
        .unwrap();
        assert!(matches!(outcome, Outcome::AlreadySmall));
        assert!(!started, "on_start must not fire when already within budget.limit");

        // Collision avoidance: base -> (1) -> (2)
        let p0 = output_path(&small_png, "1mb", "jpg");
        assert_eq!(p0, dir.join("small_1mb.jpg"));
        fs::write(&p0, b"existing").unwrap();

        let p1 = output_path(&small_png, "1mb", "jpg");
        assert_eq!(p1, dir.join("small_1mb (1).jpg"));
        fs::write(&p1, b"existing1").unwrap();

        let p2 = output_path(&small_png, "1mb", "jpg");
        assert_eq!(p2, dir.join("small_1mb (2).jpg"));

        assert_eq!(TargetSpec::Mb(1.5).suffix(), "1.5mb");
        assert_eq!(TargetSpec::Percent(50).suffix(), "50pct");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn target_percent_50_halves_input_budget_and_passes_to_compressors() {
        use ::image::{DynamicImage, Rgb, RgbImage};

        let dir = std::env::temp_dir().join(format!("fts_pct50_mod_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let img_path = dir.join("photo.png");

        let mut state = 0xCAFE_BABEu32;
        let img = DynamicImage::ImageRgb8(RgbImage::from_fn(700, 700, |x, y| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (state >> 24) as u8;
            Rgb([n, n.wrapping_add((x % 251) as u8), n.wrapping_add((y % 251) as u8)])
        }));
        img.save(&img_path).unwrap();

        let orig_size = fs::metadata(&img_path).unwrap().len();
        let expected_limit = (orig_size as f64 * 0.50) as u64;
        let expected_target = ((expected_limit as f64 * SAFETY) as u64).max(1);

        let info = inspect(&img_path, TargetSpec::Percent(50)).unwrap();
        assert_eq!(info.input_size, orig_size);
        assert_eq!(info.budget.limit, expected_limit);
        assert_eq!(info.budget.target, expected_target);
        assert!(!info.already_within_limit());

        // Verify image compressor path receives the 50% target and produces <stem>_50pct.jpg
        let outcome = compress(
            &img_path,
            TargetSpec::Percent(50),
            CompressOptions::default(),
            || {},
            |_| {},
        )
        .unwrap();
        match outcome {
            Outcome::Done { output, size } => {
                assert_eq!(output, dir.join("photo_50pct.jpg"));
                assert!(output.is_file());
                assert!(size <= expected_limit, "got {size} > limit {expected_limit}");
            }
            Outcome::AlreadySmall => panic!("expected compression for 50% target"),
        }

        // Verify video bitrate planner accepts the exact 50% target budget
        let mp4_path = dir.join("clip.mp4");
        fs::write(&mp4_path, vec![0u8; 20_000_000]).unwrap();
        let v_info = inspect(&mp4_path, TargetSpec::Percent(50)).unwrap();
        assert_eq!(v_info.budget.limit, 10_000_000);
        let plan = video::plan_for("video", v_info.budget.target, 60.0, true, None).unwrap();
        assert_eq!(plan.audio_kbps, 128);
        assert_eq!(plan.video_kbps, 1138);

        let _ = fs::remove_dir_all(&dir);
    }
}
