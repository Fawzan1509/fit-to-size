use anyhow::{bail, Result};
use std::{path::Path, process::Command};

use super::{
    apply_faststart_args, apply_metadata_args, format_bytes, format_duration,
    video::{ffmpeg_base, fit, probe_duration, run_with_progress, ProgressState},
    Budget,
};

const MIN_AUDIO_KBPS: u64 = 32;
const MAX_AUDIO_KBPS: u64 = 320;

/// Computes AAC/MP3 target bitrate from target bytes (already includes 95% safety margin)
/// and clamps to `32..=320` kbps.
pub fn plan_audio_kbps(target_bytes: u64, duration_secs: f64) -> Result<u64> {
    if !duration_secs.is_finite() || duration_secs <= 0.0 {
        bail!("Could not determine audio duration");
    }
    let raw_kbps = (target_bytes as f64 * 8.0) / duration_secs / 1000.0;
    if raw_kbps < MIN_AUDIO_KBPS as f64 {
        bail!(
            "Target size ({}) is too small for a {} audio file: calculated bitrate ({:.1} kbps) is below the {MIN_AUDIO_KBPS} kbps minimum",
            format_bytes(target_bytes),
            format_duration(duration_secs),
            raw_kbps.max(0.0),
        );
    }
    Ok((raw_kbps.floor() as u64).clamp(MIN_AUDIO_KBPS, MAX_AUDIO_KBPS))
}

pub fn build_audio_cmd(
    input: &Path,
    output: &Path,
    kbps: u64,
    is_mp3: bool,
    keep_metadata: bool,
) -> Command {
    let mut c = ffmpeg_base(input);
    c.arg("-vn");
    if is_mp3 {
        c.args(["-c:a", "libmp3lame", "-b:a"]).arg(format!("{kbps}k"));
    } else {
        c.args(["-c:a", "aac", "-b:a"]).arg(format!("{kbps}k"));
        apply_faststart_args(&mut c);
    }
    apply_metadata_args(&mut c, keep_metadata);
    c.arg(output);
    c
}

pub fn compress_audio(
    input: &Path,
    output: &Path,
    budget: Budget,
    keep_metadata: bool,
    on_progress: &mut impl FnMut(&str),
) -> Result<u64> {
    let duration = probe_duration(input)?;
    let is_mp3 = output
        .extension()
        .map(|e| e.eq_ignore_ascii_case("mp3"))
        .unwrap_or(false);
    let mut progress = ProgressState::new();

    fit(
        "audio",
        budget,
        output,
        &mut progress,
        on_progress,
        |target, attempt, state, cb| {
            let kbps = plan_audio_kbps(target, duration)?;
            let cmd = build_audio_cmd(input, output, kbps, is_mp3, keep_metadata);
            run_with_progress(cmd, duration, attempt, 0, 1, state, cb)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_bitrate_calculation_and_clamping() {
        // 1 MiB * 0.95 = 996,147 bytes over 60 s ≈ 132.8 kbps -> 132 kbps
        let kbps = plan_audio_kbps(996_147, 60.0).unwrap();
        assert_eq!(kbps, 132);

        // Short 2s clip into 1 MiB -> clamped to 320 kbps
        assert_eq!(plan_audio_kbps(1_000_000, 2.0).unwrap(), 320);

        // 1 hour into 1 MB (~2.2 kbps) -> below 32 kbps floor
        let err = plan_audio_kbps(1_000_000, 3600.0).err().unwrap().to_string();
        assert!(err.contains("32 kbps minimum"), "unexpected error: {err}");
    }

    #[test]
    fn audio_cmd_includes_privacy_stripping_and_faststart() {
        let m4a = build_audio_cmd(
            Path::new("song.wav"),
            Path::new("song_2mb.m4a"),
            128,
            false,
            false,
        );
        let args: Vec<String> = m4a.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.windows(2).any(|w| w == ["-map_metadata", "-1"]));
        assert!(args.windows(2).any(|w| w == ["-movflags", "+faststart"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "aac"]));

        let mp3_keep = build_audio_cmd(
            Path::new("song.mp3"),
            Path::new("song_2mb.mp3"),
            192,
            true,
            true,
        );
        let mp3_args: Vec<String> = mp3_keep
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!mp3_args.windows(2).any(|w| w == ["-map_metadata", "-1"]));
        assert!(mp3_args.windows(2).any(|w| w == ["-c:a", "libmp3lame"]));
    }
}
