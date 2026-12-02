use anyhow::{bail, Result};
use std::{fs, path::Path, process::Command};

use super::{
    apply_metadata_args,
    extra::TempFile,
    format_bytes, run_checked,
    video::{ffmpeg_base, probe_dimensions, probe_duration, run_with_progress, ProgressState},
    Budget, OutputGuard,
};

const MIN_GIF_WIDTH: u32 = 64;
const MAX_GIF_ATTEMPTS: u32 = 8;
const FPS_STEPS: &[u8] = &[15, 12, 10, 8];

pub fn gif_attempt_params(attempt: u32, orig_width: u32) -> Option<(u8, u32)> {
    let idx = attempt.saturating_sub(1) as usize;
    let fps = FPS_STEPS[idx.min(FPS_STEPS.len() - 1)];
    let scale = 0.8_f64.powi(idx as i32);
    let mut width = ((orig_width as f64) * scale).round() as u32;
    width &= !1;
    if width < MIN_GIF_WIDTH {
        return None;
    }
    Some((fps, width))
}

pub fn build_palettegen_cmd(
    input: &Path,
    palette: &Path,
    fps: u8,
    width: u32,
    keep_metadata: bool,
) -> Command {
    let mut c = ffmpeg_base(input);
    c.arg("-vf")
        .arg(format!("fps={fps},scale={width}:-2:flags=lanczos,palettegen=stats_mode=diff"));
    apply_metadata_args(&mut c, keep_metadata);
    c.arg(palette);
    c
}

pub fn build_paletteuse_cmd(
    input: &Path,
    palette: &Path,
    output: &Path,
    fps: u8,
    width: u32,
    keep_metadata: bool,
) -> Command {
    let mut c = ffmpeg_base(input);
    c.arg("-i")
        .arg(palette)
        .arg("-lavfi")
        .arg(format!(
            "fps={fps},scale={width}:-2:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=5"
        ));
    apply_metadata_args(&mut c, keep_metadata);
    c.arg(output);
    c
}

/// Compresses a `.gif` (or converts a video to `.gif` with `--to-gif`) using
/// two-step `palettegen` / `paletteuse`, iteratively lowering FPS (`15 -> 12 -> 10 -> 8`)
/// and scaling width down by 20% per step until under `budget.limit`.
pub fn compress_to_gif(
    input: &Path,
    output: &Path,
    budget: Budget,
    keep_metadata: bool,
    on_progress: &mut impl FnMut(&str),
) -> Result<u64> {
    let (orig_w, _) = probe_dimensions(input)?;
    let duration = probe_duration(input).unwrap_or(0.0);
    let mut progress = ProgressState::new();
    let mut best_size: Option<u64> = None;

    for attempt in 1..=MAX_GIF_ATTEMPTS {
        let Some((fps, width)) = gif_attempt_params(attempt, orig_w) else {
            break;
        };

        let palette = TempFile::new("png");
        let pal_cmd = build_palettegen_cmd(input, &palette.0, fps, width, keep_metadata);
        run_checked(pal_cmd)?;

        let guard = OutputGuard::new(output);
        let use_cmd = build_paletteuse_cmd(input, &palette.0, output, fps, width, keep_metadata);
        if duration > 0.0 {
            run_with_progress(use_cmd, duration, attempt, 0, 1, &mut progress, on_progress)?;
        } else {
            run_checked(use_cmd)?;
        }

        let size = fs::metadata(output)?.len();
        best_size = Some(best_size.map_or(size, |prev| prev.min(size)));
        if size <= budget.limit {
            guard.disarm();
            return Ok(size);
        }
        drop(guard);

        crate::log::info(&format!(
            "GIF attempt {attempt}/{MAX_GIF_ATTEMPTS} ({fps} fps, {width}px wide) produced {} (limit {})",
            format_bytes(size),
            format_bytes(budget.limit),
        ));
        progress.maybe_emit_status(
            &format!(
                "GIF was {} (limit {}); retrying at lower FPS/width...",
                format_bytes(size),
                format_bytes(budget.limit),
            ),
            on_progress,
        );
        progress.reset_for_attempt();
    }

    match best_size {
        Some(smallest) => bail!(
            "Could not compress GIF under {} (smallest output was {} before reaching minimum width/FPS floor)",
            format_bytes(budget.limit),
            format_bytes(smallest),
        ),
        None => bail!(
            "Could not compress GIF under {}: input width ({orig_w}px) is below the {MIN_GIF_WIDTH}px minimum",
            format_bytes(budget.limit),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gif_schedule_steps_fps_and_scales_width_by_20_percent() {
        assert_eq!(gif_attempt_params(1, 1000), Some((15, 1000)));
        assert_eq!(gif_attempt_params(2, 1000), Some((12, 800)));
        assert_eq!(gif_attempt_params(3, 1000), Some((10, 640)));
        assert_eq!(gif_attempt_params(4, 1000), Some((8, 512)));
        assert_eq!(gif_attempt_params(1, 40), None);
    }

    #[test]
    fn gif_commands_include_palette_filters_and_metadata_stripping() {
        let pal = build_palettegen_cmd(
            Path::new("clip.mp4"),
            Path::new("pal.png"),
            15,
            800,
            false,
        );
        let pal_args: Vec<String> = pal.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(pal_args.iter().any(|a| a.contains("palettegen")));
        assert!(pal_args.windows(2).any(|w| w == ["-map_metadata", "-1"]));

        let apply = build_paletteuse_cmd(
            Path::new("clip.mp4"),
            Path::new("pal.png"),
            Path::new("clip_2mb.gif"),
            12,
            640,
            false,
        );
        let apply_args: Vec<String> = apply
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(apply_args.iter().any(|a| a.contains("paletteuse")));
        assert!(apply_args.windows(2).any(|w| w == ["-map_metadata", "-1"]));
    }
}
