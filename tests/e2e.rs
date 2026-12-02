use image::{DynamicImage, Rgb, RgbImage, Rgba, RgbaImage};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

fn find_ffmpeg_bin_dir() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.join("ffmpeg.exe").is_file() && dir.join("ffprobe.exe").is_file() {
                return Some(dir);
            }
        }
    }
    if let Some(exe_dir) = Path::new(bin_path()).parent() {
        if exe_dir.join("ffmpeg.exe").is_file() && exe_dir.join("ffprobe.exe").is_file() {
            return Some(exe_dir.to_path_buf());
        }
    }
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(local_appdata).join("Microsoft").join("WinGet");
        let links = base.join("Links");
        if links.join("ffmpeg.exe").is_file() && links.join("ffprobe.exe").is_file() {
            return Some(links);
        }
        if let Ok(entries) = fs::read_dir(base.join("Packages")) {
            for pkg in entries.flatten() {
                if pkg.file_name().to_string_lossy().starts_with("Gyan.FFmpeg") {
                    if let Ok(builds) = fs::read_dir(pkg.path()) {
                        for b in builds.flatten() {
                            let bin = b.path().join("bin");
                            if bin.join("ffmpeg.exe").is_file() && bin.join("ffprobe.exe").is_file()
                            {
                                return Some(bin);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("fts_e2e_{label}_{}_{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_fit-to-size")
}

fn path_with_ffmpeg() -> String {
    let existing = std::env::var("PATH").unwrap_or_default();
    if let Some(dir) = find_ffmpeg_bin_dir() {
        format!("{};{existing}", dir.display())
    } else {
        existing
    }
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(bin_path())
        .args(args)
        .env("PATH", path_with_ffmpeg())
        .env("FIT_TO_SIZE_NO_TOAST_WAIT", "1")
        .output()
        .expect("failed to execute fit-to-size binary")
}

fn run_ffmpeg(args: &[&str]) {
    let program = find_ffmpeg_bin_dir()
        .map(|d| d.join("ffmpeg.exe"))
        .unwrap_or_else(|| PathBuf::from("ffmpeg.exe"));
    let out = Command::new(program)
        .args(args)
        .output()
        .expect("failed to execute ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn noisy_rgb_image(w: u32, h: u32) -> DynamicImage {
    let mut state = 0x9E37_79B9_u32;
    DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, y| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let n = (state >> 24) as u8;
        Rgb([
            n,
            n.wrapping_add((x % 251) as u8),
            n.wrapping_add((y % 251) as u8),
        ])
    }))
}

fn noisy_rgba_image(w: u32, h: u32) -> DynamicImage {
    let mut state = 0xDEAD_BEEF_u32;
    DynamicImage::ImageRgba8(RgbaImage::from_fn(w, h, |x, y| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let n = (state >> 24) as u8;
        let a = if x < w / 2 { 128 } else { 255 };
        Rgba([n, n.wrapping_add((y % 251) as u8), n, a])
    }))
}

#[test]
fn e2e_images_jpg_png_transparent_and_special_chars() {
    let dir = TempDir::new("images");

    // 1. Large JPG (> 1 MiB) -> compressed JPG <= 1 MiB
    let big_jpg = dir.0.join("large_photo.jpg");
    noisy_rgb_image(2000, 1500).save(&big_jpg).unwrap();
    assert!(fs::metadata(&big_jpg).unwrap().len() > 1_048_576);
    let out = run_cli(&["--file", big_jpg.to_str().unwrap(), "--target-mb", "1"]);
    assert!(out.status.success(), "JPG failed: exit {:?}", out.status);
    let big_jpg_out = dir.0.join("large_photo_1mb.jpg");
    assert!(big_jpg_out.is_file());
    assert!(fs::metadata(&big_jpg_out).unwrap().len() <= 1_048_576);

    // 2. Large PNG (> 1 MiB) with spaces, Unicode, & -> compressed JPG <= 1 MiB
    let big_png = dir.0.join("my & photo 日本語 café.png");
    noisy_rgb_image(1400, 1000).save(&big_png).unwrap();
    assert!(fs::metadata(&big_png).unwrap().len() > 1_048_576);
    let out = run_cli(&["--file", big_png.to_str().unwrap(), "--target-mb", "1"]);
    assert!(out.status.success(), "Special-char PNG failed");
    let big_png_out = dir.0.join("my & photo 日本語 café_1mb.jpg");
    assert!(big_png_out.is_file());
    assert!(fs::metadata(&big_png_out).unwrap().len() <= 1_048_576);

    // 3. Large transparent PNG (> 1 MiB) -> stays PNG with alpha <= 1 MiB
    let trans_png = dir.0.join("alpha.png");
    noisy_rgba_image(1200, 900).save(&trans_png).unwrap();
    assert!(fs::metadata(&trans_png).unwrap().len() > 1_048_576);
    let out = run_cli(&["--file", trans_png.to_str().unwrap(), "--target-mb", "1"]);
    assert!(out.status.success(), "Transparent PNG failed");
    let trans_out = dir.0.join("alpha_1mb.png");
    assert!(trans_out.is_file());
    assert!(fs::metadata(&trans_out).unwrap().len() <= 1_048_576);
    let decoded = image::open(&trans_out).unwrap();
    assert!(decoded.color().has_alpha());

    // 4. Already small file -> no output created (even with --replace, original stays untouched!)
    let small = dir.0.join("tiny.png");
    noisy_rgb_image(64, 64).save(&small).unwrap();
    let out = run_cli(&["--file", small.to_str().unwrap(), "--target-mb", "1", "--replace"]);
    assert!(out.status.success());
    assert!(small.is_file(), "original must remain when already under budget.limit");
    assert!(!dir.0.join("tiny_1mb.jpg").exists());
    assert!(!dir.0.join("tiny_1mb.png").exists());

    // 5. Reencode mode forces compression even when under budget.limit
    let out_re = run_cli(&[
        "--file",
        small.to_str().unwrap(),
        "--target-mb",
        "1",
        "--mode",
        "reencode",
    ]);
    assert!(out_re.status.success());
    assert!(dir.0.join("tiny_1mb.jpg").is_file());

    // 6. Percentage mode: --target-percent 50 produces <stem>_50pct.jpg <= 50% of original size
    let orig_jpg_len = fs::metadata(&big_jpg).unwrap().len();
    let out_pct = run_cli(&["--file", big_jpg.to_str().unwrap(), "--target-percent", "50"]);
    assert!(out_pct.status.success(), "50% compression failed");
    let pct_out = dir.0.join("large_photo_50pct.jpg");
    assert!(pct_out.is_file());
    assert!(fs::metadata(&pct_out).unwrap().len() <= orig_jpg_len / 2);
}

#[test]
fn e2e_exif_orientation_rotates_output_pixels() {
    let dir = TempDir::new("exif");
    let raw_jpg = dir.0.join("raw.jpg");
    noisy_rgb_image(2000, 1200).save(&raw_jpg).unwrap();
    let raw_bytes = fs::read(&raw_jpg).unwrap();
    assert_eq!(&raw_bytes[0..2], &[0xFF, 0xD8]);

    // Insert APP1 EXIF header with TIFF Orientation = 6 (90 deg CW)
    let mut exif_app1: Vec<u8> = vec![
        0xFF, 0xE1, 0x00, 0x22, // APP1, length 34
        b'E', b'x', b'i', b'f', 0x00, 0x00, // Exif\0\0
        b'I', b'I', 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00, // Little-endian TIFF header
        0x01, 0x00, // 1 IFD entry
        0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, // Orientation=6
        0x00, 0x00, 0x00, 0x00, // Next IFD = 0
    ];
    let mut with_exif = Vec::with_capacity(raw_bytes.len() + exif_app1.len());
    with_exif.extend_from_slice(&raw_bytes[..2]);
    with_exif.append(&mut exif_app1);
    with_exif.extend_from_slice(&raw_bytes[2..]);

    let exif_jpg = dir.0.join("phone_rotated.jpg");
    fs::write(&exif_jpg, &with_exif).unwrap();
    assert!(fs::metadata(&exif_jpg).unwrap().len() > 1_048_576);

    let out = run_cli(&["--file", exif_jpg.to_str().unwrap(), "--target-mb", "1"]);
    assert!(out.status.success(), "EXIF rotation test failed");

    let rotated_out = dir.0.join("phone_rotated_1mb.jpg");
    assert!(rotated_out.is_file());
    let decoded = image::open(&rotated_out).unwrap();
    assert!(
        decoded.height() > decoded.width(),
        "expected rotated portrait dimensions, got {}x{}",
        decoded.width(),
        decoded.height()
    );
}

#[test]
fn e2e_videos_with_and_without_audio_and_gif() {
    let dir = TempDir::new("video");

    // 1. Short MP4 with audio (> 1 MiB) -> compressed <= 1 MiB
    let mp4_audio = dir.0.join("clip with & audio.mp4");
    run_ffmpeg(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=1280x720:rate=30:duration=2",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=2",
        "-c:v",
        "libx264",
        "-crf",
        "0",
        "-preset",
        "ultrafast",
        "-c:a",
        "aac",
        mp4_audio.to_str().unwrap(),
    ]);
    assert!(fs::metadata(&mp4_audio).unwrap().len() > 1_048_576);

    let out = run_cli(&["--file", mp4_audio.to_str().unwrap(), "--target-mb", "1"]);
    assert!(out.status.success(), "MP4 with audio failed");
    let mp4_audio_out = dir.0.join("clip with & audio_1mb.mp4");
    assert!(mp4_audio_out.is_file());
    assert!(fs::metadata(&mp4_audio_out).unwrap().len() <= 1_048_576);

    // 2. MP4 without audio track (> 1 MiB) -> compressed <= 1 MiB
    let mp4_no_audio = dir.0.join("silent.mp4");
    run_ffmpeg(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=1280x720:rate=30:duration=2",
        "-an",
        "-c:v",
        "libx264",
        "-crf",
        "0",
        "-preset",
        "ultrafast",
        mp4_no_audio.to_str().unwrap(),
    ]);
    assert!(fs::metadata(&mp4_no_audio).unwrap().len() > 1_048_576);

    let out = run_cli(&["--file", mp4_no_audio.to_str().unwrap(), "--target-mb", "1"]);
    assert!(out.status.success(), "Silent MP4 failed");
    let mp4_no_audio_out = dir.0.join("silent_1mb.mp4");
    assert!(mp4_no_audio_out.is_file());
    assert!(fs::metadata(&mp4_no_audio_out).unwrap().len() <= 1_048_576);

    // 3. Oversized GIF (> 1 MiB) -> compressed GIF via palettegen/paletteuse <= 1 MiB
    let gif = dir.0.join("anim.gif");
    run_ffmpeg(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=1280x720:rate=15:duration=4",
        gif.to_str().unwrap(),
    ]);
    assert!(fs::metadata(&gif).unwrap().len() > 1_048_576);

    let out = run_cli(&["--file", gif.to_str().unwrap(), "--target-mb", "1"]);
    assert!(out.status.success(), "GIF compression failed");
    let gif_out = dir.0.join("anim_1mb.gif");
    assert!(gif_out.is_file());
    assert!(fs::metadata(&gif_out).unwrap().len() <= 1_048_576);

    // 3b. Short MP4 -> --to-gif produces .gif <= 1 MiB
    let out_to_gif = run_cli(&[
        "--file",
        mp4_no_audio.to_str().unwrap(),
        "--target-mb",
        "1",
        "--to-gif",
    ]);
    assert!(out_to_gif.status.success(), "--to-gif failed");
    let to_gif_out = dir.0.join("silent_1mb.gif");
    assert!(to_gif_out.is_file());
    assert!(fs::metadata(&to_gif_out).unwrap().len() <= 1_048_576);

    // 3c. Oversized WAV (> 1 MiB) -> compressed M4A <= 1 MiB
    let wav = dir.0.join("tone.wav");
    run_ffmpeg(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=12",
        "-ac",
        "2",
        wav.to_str().unwrap(),
    ]);
    assert!(fs::metadata(&wav).unwrap().len() > 1_048_576);

    let out_wav = run_cli(&["--file", wav.to_str().unwrap(), "--target-mb", "1"]);
    assert!(out_wav.status.success(), "Audio compression failed");
    let wav_out = dir.0.join("tone_1mb.m4a");
    assert!(wav_out.is_file());
    assert!(fs::metadata(&wav_out).unwrap().len() <= 1_048_576);

    // 4. Stream-copy fast path: H.264 MOV with low-bitrate video + uncompressed PCM audio (> 1 MiB)
    let mov_pcm = dir.0.join("streamcopy_candidate.mov");
    run_ffmpeg(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=640x360:rate=24:duration=10",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=10",
        "-c:v",
        "libx264",
        "-b:v",
        "350k",
        "-maxrate",
        "350k",
        "-bufsize",
        "700k",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "pcm_s16le",
        mov_pcm.to_str().unwrap(),
    ]);
    assert!(fs::metadata(&mov_pcm).unwrap().len() > 1_048_576);

    let out = run_cli(&["--file", mov_pcm.to_str().unwrap(), "--target-mb", "1"]);
    assert!(out.status.success(), "Stream-copy MOV failed");
    let mov_out = dir.0.join("streamcopy_candidate_1mb.mp4");
    assert!(mov_out.is_file());
    assert!(fs::metadata(&mov_out).unwrap().len() <= 1_048_576);
}

#[test]
fn e2e_zip_fallback_duplicate_names_and_readonly_error() {
    let dir = TempDir::new("zip_err");

    // Compressible text > 1 MiB -> ZIP fallback + non-overwriting duplicate names
    let txt = dir.0.join("big_log.txt");
    let content = "2026-12-02 INFO FitToSize sample log entry for compression test.\n".repeat(25_000);
    fs::write(&txt, content).unwrap();
    assert!(fs::metadata(&txt).unwrap().len() > 1_048_576);

    let out1 = run_cli(&["--file", txt.to_str().unwrap(), "--target-mb", "1"]);
    assert!(out1.status.success());
    let zip1 = dir.0.join("big_log_1mb.zip");
    assert!(zip1.is_file());
    assert!(fs::metadata(&zip1).unwrap().len() <= 1_048_576);

    let out2 = run_cli(&["--file", txt.to_str().unwrap(), "--target-mb", "1"]);
    assert!(out2.status.success());
    let zip2 = dir.0.join("big_log_1mb (1).zip");
    assert!(zip2.is_file());

    // Missing file fails cleanly with non-zero exit
    let missing = dir.0.join("does_not_exist.jpg");
    let err_out = run_cli(&["--file", missing.to_str().unwrap(), "--target-mb", "1"]);
    assert!(!err_out.status.success());

    // Read-only folder: deny write via icacls, verify CLI exits non-zero and leaves no partial file
    let ro_dir = dir.0.join("readonly_folder");
    fs::create_dir_all(&ro_dir).unwrap();
    let ro_img = ro_dir.join("locked.png");
    noisy_rgb_image(1400, 1000).save(&ro_img).unwrap();

    let _ = Command::new("icacls")
        .args([ro_dir.to_str().unwrap(), "/deny", "Everyone:(OI)(CI)(WD,AD)"])
        .output();

    let probe = ro_dir.join("probe.tmp");
    if fs::write(&probe, b"x").is_err() {
        let ro_res = run_cli(&["--file", ro_img.to_str().unwrap(), "--target-mb", "1"]);
        assert!(!ro_res.status.success(), "expected failure in read-only folder");
        assert!(!ro_dir.join("locked_1mb.jpg").exists());
    } else {
        let _ = fs::remove_file(&probe);
    }

    // Restore permission so TempDir::drop can clean up
    let _ = Command::new("icacls")
        .args([ro_dir.to_str().unwrap(), "/remove:d", "Everyone"])
        .output();
}
