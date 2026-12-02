use anyhow::{bail, Context, Result};
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use super::{
    format_bytes, format_duration, hidden_command, run_checked, tool_path, Budget, OutputGuard,
};

const MIN_VIDEO_KBPS: f64 = 20.0;
const MAX_VIDEO_KBPS: f64 = 25_000.0;
const MAX_ATTEMPTS: u32 = 3;
const HW_ENCODERS: &[&str] = &["h264_nvenc", "h264_qsv", "h264_amf"];

#[derive(Debug, PartialEq)]
pub struct Plan {
    pub video_kbps: u64,
    /// 0 means "no audio track".
    pub audio_kbps: u64,
    pub max_height: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub duration: f64,
    pub has_audio: bool,
    pub video_kbps: Option<u64>,
    pub video_codec: Option<String>,
}

/// Pure bitrate math (unit-tested below).
#[cfg(test)]
pub fn plan(target_bytes: u64, duration_secs: f64, has_audio: bool) -> Result<Plan> {
    plan_with_cap(target_bytes, duration_secs, has_audio, None)
}

#[cfg(test)]
pub fn plan_with_cap(
    target_bytes: u64,
    duration_secs: f64,
    has_audio: bool,
    source_video_kbps: Option<u64>,
) -> Result<Plan> {
    plan_for("video", target_bytes, duration_secs, has_audio, source_video_kbps)
}

pub fn plan_for(
    media_label: &str,
    target_bytes: u64,
    duration_secs: f64,
    has_audio: bool,
    source_video_kbps: Option<u64>,
) -> Result<Plan> {
    if !duration_secs.is_finite() || duration_secs <= 0.0 {
        bail!("Could not determine {media_label} duration");
    }
    let total_kbps = (target_bytes as f64 * 8.0) / duration_secs / 1000.0;
    let audio_kbps: u64 = if !has_audio {
        0
    } else if total_kbps >= 1000.0 {
        128
    } else if total_kbps >= 300.0 {
        96
    } else {
        64
    };
    let mut video_kbps = total_kbps - audio_kbps as f64;
    if video_kbps < MIN_VIDEO_KBPS {
        let audio_note = if audio_kbps > 0 {
            format!(" after reserving {audio_kbps} kbps for audio")
        } else {
            String::new()
        };
        bail!(
            "Target size ({}) is too small for a {} {media_label}: available video bitrate ({:.1} kbps{audio_note}) is below the {:.0} kbps minimum",
            format_bytes(target_bytes),
            format_duration(duration_secs),
            video_kbps.max(0.0),
            MIN_VIDEO_KBPS,
        );
    }
    video_kbps = video_kbps.min(MAX_VIDEO_KBPS);
    if let Some(src) = source_video_kbps.filter(|&k| k > 0) {
        video_kbps = video_kbps.min((src as f64).max(MIN_VIDEO_KBPS));
    }
    let max_height = if video_kbps < 60.0 {
        Some(360)
    } else if video_kbps < 150.0 {
        Some(480)
    } else {
        None
    };
    Ok(Plan { video_kbps: video_kbps as u64, audio_kbps, max_height })
}

pub fn can_stream_copy(
    ext: &str,
    info: &MediaInfo,
    target_bytes: u64,
) -> Option<u64> {
    if !matches!(ext, "mp4" | "mov") {
        return None;
    }
    let codec = info.video_codec.as_deref()?;
    if !matches!(codec, "h264" | "hevc") {
        return None;
    }
    let src_video_kbps = info.video_kbps.filter(|&k| k > 0)?;
    let total_kbps = (target_bytes as f64 * 8.0) / info.duration / 1000.0;
    let audio_kbps = if !info.has_audio {
        0
    } else if total_kbps >= src_video_kbps as f64 + 128.0 {
        128
    } else if total_kbps >= src_video_kbps as f64 + 64.0 {
        64
    } else {
        return None;
    };
    if (src_video_kbps + audio_kbps) as f64 <= total_kbps * 0.92 {
        Some(audio_kbps)
    } else {
        None
    }
}

// ---------- ffprobe ----------

pub fn probe_duration(input: &Path) -> Result<f64> {
    for entry in ["format=duration", "stream=duration"] {
        let mut cmd = hidden_command(tool_path("ffprobe"));
        cmd.args([
            "-v",
            "error",
            "-show_entries",
            entry,
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            "-i",
        ])
        .arg(input);
        let out = run_checked(cmd)?;
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if let Ok(d) = line.trim().parse::<f64>() {
                if d > 0.0 {
                    return Ok(d);
                }
            }
        }
    }
    bail!("ffprobe returned no usable duration")
}

fn probe_has_audio(input: &Path) -> Result<bool> {
    let mut cmd = hidden_command(tool_path("ffprobe"));
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "a:0",
        "-show_entries",
        "stream=codec_type",
        "-of",
        "csv=p=0",
        "-i",
    ])
    .arg(input);
    let out = run_checked(cmd)?;
    Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

fn probe_video_stream(input: &Path) -> (Option<String>, Option<u64>) {
    let mut cmd = hidden_command(tool_path("ffprobe"));
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=codec_name,bit_rate",
        "-of",
        "csv=p=0",
        "-i",
    ])
    .arg(input);
    let Ok(out) = run_checked(cmd) else {
        return (None, None);
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().unwrap_or("").trim();
    let mut parts = line.split(',');
    let codec = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "N/A")
        .map(str::to_string);
    let mut kbps = parts
        .next()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|bps| bps / 1000)
        .filter(|&k| k > 0);
    if kbps.is_none() {
        kbps = probe_fallback_video_kbps(input);
    }
    (codec, kbps)
}

fn probe_fallback_video_kbps(input: &Path) -> Option<u64> {
    let format_bps = probe_bps(input, "format=bit_rate")?;
    let audio_bps = probe_bps(input, "stream=bit_rate").unwrap_or(0);
    let video_bps = format_bps.saturating_sub(audio_bps);
    let kbps = video_bps / 1000;
    (kbps > 0).then_some(kbps)
}

fn probe_bps(input: &Path, entry: &str) -> Option<u64> {
    let mut cmd = hidden_command(tool_path("ffprobe"));
    cmd.args(["-v", "error"]);
    if entry.starts_with("stream=") {
        cmd.args(["-select_streams", "a:0"]);
    }
    cmd.args([
        "-show_entries",
        entry,
        "-of",
        "default=noprint_wrappers=1:nokey=1",
        "-i",
    ])
    .arg(input);
    let out = run_checked(cmd).ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|&b| b > 0)
}

pub fn probe_media(input: &Path) -> Result<MediaInfo> {
    let duration = probe_duration(input)?;
    let has_audio = probe_has_audio(input)?;
    let (video_codec, video_kbps) = probe_video_stream(input);
    Ok(MediaInfo {
        duration,
        has_audio,
        video_kbps,
        video_codec,
    })
}

fn available_hw_encoders() -> &'static [String] {
    static ENCODERS: OnceLock<Vec<String>> = OnceLock::new();
    ENCODERS.get_or_init(|| {
        let mut cmd = hidden_command(tool_path("ffmpeg"));
        cmd.args(["-hide_banner", "-encoders"]);
        let Ok(out) = cmd.output() else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&out.stdout);
        HW_ENCODERS
            .iter()
            .filter(|&&name| text.contains(name))
            .map(|&s| s.to_string())
            .collect()
    })
}

// ---------- ffmpeg ----------

/// Deletes pass-log files (`<prefix>-0.log`, `<prefix>-0.log.mbtree`) even on error paths.
struct PassLog {
    prefix: PathBuf,
}

impl PassLog {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Self {
            prefix: std::env::temp_dir().join(format!("fts_{}_{}", std::process::id(), nanos)),
        }
    }
}

impl Drop for PassLog {
    fn drop(&mut self) {
        let (Some(dir), Some(name)) = (self.prefix.parent(), self.prefix.file_name()) else {
            return;
        };
        let name = name.to_string_lossy().into_owned();
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with(&name) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn ffmpeg_base(input: &Path) -> Command {
    let mut c = hidden_command(tool_path("ffmpeg"));
    c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"])
        .arg(input);
    c
}

struct ProgressState {
    last_emit: Instant,
    min_interval: Duration,
    last_pct: u8,
}

impl ProgressState {
    fn new() -> Self {
        Self::with_interval(Duration::from_secs(10))
    }

    fn with_interval(min_interval: Duration) -> Self {
        Self {
            last_emit: Instant::now(),
            min_interval,
            last_pct: 0,
        }
    }

    fn reset_for_attempt(&mut self) {
        self.last_pct = 0;
    }

    fn format_progress(attempt: u32, max_attempts: u32, pass: u8, total_passes: u8, pct: u8) -> String {
        match (attempt > 1, total_passes > 1) {
            (true, true) => format!(
                "Compressing (attempt {attempt}/{max_attempts}, pass {pass}/{total_passes} — {pct}%)..."
            ),
            (true, false) => format!("Compressing (attempt {attempt}/{max_attempts} — {pct}%)..."),
            (false, true) => format!("Compressing (pass {pass}/{total_passes} — {pct}%)..."),
            (false, false) => format!("Compressing ({pct}%)..."),
        }
    }

    fn maybe_emit_progress(
        &mut self,
        attempt: u32,
        max_attempts: u32,
        pass: u8,
        total_passes: u8,
        pct: u8,
        on_progress: &mut dyn FnMut(&str),
    ) {
        if self.last_emit.elapsed() >= self.min_interval
            && pct >= self.last_pct.saturating_add(15)
        {
            self.last_emit = Instant::now();
            self.last_pct = pct;
            on_progress(&Self::format_progress(
                attempt,
                max_attempts,
                pass,
                total_passes,
                pct,
            ));
        }
    }

    fn maybe_emit_status(&mut self, msg: &str, on_progress: &mut dyn FnMut(&str)) {
        if self.last_emit.elapsed() >= self.min_interval {
            self.last_emit = Instant::now();
            on_progress(msg);
        }
    }
}

fn run_with_progress(
    mut cmd: Command,
    duration_secs: f64,
    attempt: u32,
    pass_index: u8,
    total_passes: u8,
    state: &mut ProgressState,
    on_progress: &mut dyn FnMut(&str),
) -> Result<()> {
    cmd.args(["-progress", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().context(
        "Could not launch ffmpeg/ffprobe. Put ffmpeg.exe and ffprobe.exe next to this program or on your PATH.",
    )?;

    let stderr = child.stderr.take();
    let stderr_handle = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_string(&mut buf);
        }
        buf
    });

    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(us_str) = line.strip_prefix("out_time_us=") {
                if let Ok(us) = us_str.trim().parse::<f64>() {
                    if duration_secs > 0.0 && us >= 0.0 {
                        let pass_frac = (us / 1_000_000.0 / duration_secs).clamp(0.0, 1.0);
                        let overall =
                            ((pass_index as f64 + pass_frac) / total_passes as f64) * 100.0;
                        let pct = (overall.round() as u8).min(99);
                        state.maybe_emit_progress(
                            attempt,
                            MAX_ATTEMPTS,
                            pass_index + 1,
                            total_passes,
                            pct,
                            on_progress,
                        );
                    }
                }
            }
        }
    }

    let status = child.wait()?;
    let stderr_text = stderr_handle.join().unwrap_or_default();
    if !status.success() {
        let tail: Vec<&str> = stderr_text.lines().rev().take(4).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        bail!("ffmpeg failed: {}", tail.join(" | "));
    }
    Ok(())
}

fn vf_filter(max_height: Option<u32>, is_gif: bool) -> Option<String> {
    match (max_height, is_gif) {
        (Some(h), true) => Some(format!(
            "scale=-2:'min({h},ih)':flags=lanczos,pad=ceil(iw/2)*2:ceil(ih/2)*2"
        )),
        (Some(h), false) => Some(format!("scale=-2:'min({h},ih)'")),
        (None, true) => Some("scale=trunc(iw/2)*2:trunc(ih/2)*2:flags=lanczos".to_string()),
        (None, false) => None,
    }
}

fn apply_audio_args(cmd: &mut Command, audio_kbps: u64) {
    if audio_kbps > 0 {
        cmd.args(["-map", "0:a:0", "-c:a", "aac", "-b:a"])
            .arg(format!("{audio_kbps}k"));
    } else {
        cmd.arg("-an");
    }
}

fn video_cmd_x264(input: &Path, p: &Plan, log: &PassLog, pass: u8, is_gif: bool) -> Command {
    let mut c = ffmpeg_base(input);
    c.args([
        "-map", "0:v:0", "-c:v", "libx264", "-preset", "medium", "-pix_fmt", "yuv420p", "-b:v",
    ])
    .arg(format!("{}k", p.video_kbps));
    if let Some(vf) = vf_filter(p.max_height, is_gif) {
        c.arg("-vf").arg(vf);
    }
    c.args(["-pass", &pass.to_string(), "-passlogfile"]).arg(&log.prefix);
    c
}

struct EncodeJob<'a> {
    input: &'a Path,
    output: &'a Path,
    plan: &'a Plan,
    duration: f64,
    is_gif: bool,
    attempt: u32,
}

fn encode_two_pass_x264(
    job: &EncodeJob<'_>,
    progress: &mut ProgressState,
    on_progress: &mut dyn FnMut(&str),
) -> Result<()> {
    let log = PassLog::new();

    let mut pass1 = video_cmd_x264(job.input, job.plan, &log, 1, job.is_gif);
    pass1.args(["-an", "-f", "null", "NUL"]);
    run_with_progress(pass1, job.duration, job.attempt, 0, 2, progress, on_progress)?;

    let mut pass2 = video_cmd_x264(job.input, job.plan, &log, 2, job.is_gif);
    apply_audio_args(&mut pass2, job.plan.audio_kbps);
    pass2.args(["-movflags", "+faststart"]).arg(job.output);
    run_with_progress(pass2, job.duration, job.attempt, 1, 2, progress, on_progress)?;
    Ok(())
}

fn encode_hw_single_pass(
    encoder: &str,
    job: &EncodeJob<'_>,
    progress: &mut ProgressState,
    on_progress: &mut dyn FnMut(&str),
) -> Result<()> {
    let mut c = ffmpeg_base(job.input);
    c.args(["-map", "0:v:0", "-c:v", encoder, "-pix_fmt", "yuv420p", "-b:v"])
        .arg(format!("{}k", job.plan.video_kbps))
        .arg("-maxrate")
        .arg(format!("{}k", job.plan.video_kbps))
        .arg("-bufsize")
        .arg(format!("{}k", job.plan.video_kbps.saturating_mul(2)));
    if let Some(vf) = vf_filter(job.plan.max_height, false) {
        c.arg("-vf").arg(vf);
    }
    apply_audio_args(&mut c, job.plan.audio_kbps);
    c.args(["-movflags", "+faststart"]).arg(job.output);

    run_with_progress(c, job.duration, job.attempt, 0, 1, progress, on_progress)
}

fn try_stream_copy(
    input: &Path,
    output: &Path,
    audio_kbps: u64,
    budget: Budget,
) -> Result<Option<u64>> {
    let guard = OutputGuard::new(output);
    let mut c = ffmpeg_base(input);
    c.args(["-map", "0:v:0", "-c:v", "copy"]);
    apply_audio_args(&mut c, audio_kbps);
    c.args(["-movflags", "+faststart"]).arg(output);
    if run_checked(c).is_err() {
        return Ok(None);
    }
    let size = fs::metadata(output)?.len();
    if size <= budget.limit {
        guard.disarm();
        Ok(Some(size))
    } else {
        Ok(None)
    }
}

/// Encodes, checks the real file size, and retries with a corrected budget if it overshoots.
fn fit(
    label: &str,
    budget: Budget,
    output: &Path,
    progress: &mut ProgressState,
    on_progress: &mut dyn FnMut(&str),
    mut encode: impl FnMut(u64, u32, &mut ProgressState, &mut dyn FnMut(&str)) -> Result<()>,
) -> Result<u64> {
    let mut target = budget.target;
    let mut best_size: Option<u64> = None;

    for attempt in 1..=MAX_ATTEMPTS {
        let guard = OutputGuard::new(output);
        if let Err(e) = encode(target, attempt, progress, on_progress) {
            if let Some(prev) = best_size {
                return Err(e).with_context(|| {
                    format!(
                        "Retry {attempt}/{MAX_ATTEMPTS} failed after a previous {label} attempt ({}) exceeded {}",
                        format_bytes(prev),
                        format_bytes(budget.limit),
                    )
                });
            }
            return Err(e);
        }

        let size = fs::metadata(output)?.len();
        best_size = Some(best_size.map_or(size, |prev| prev.min(size)));
        if size <= budget.limit {
            guard.disarm();
            return Ok(size);
        }
        drop(guard);

        let next_target = (target as f64 * (budget.target as f64 / size as f64) * 0.97) as u64;
        crate::log::info(&format!(
            "Attempt {attempt}/{MAX_ATTEMPTS} for {label} produced {} (limit {}), next target {}",
            format_bytes(size),
            format_bytes(budget.limit),
            format_bytes(next_target),
        ));

        if attempt < MAX_ATTEMPTS {
            let next_attempt = attempt + 1;
            progress.maybe_emit_status(
                &format!(
                    "Attempt {attempt}/{MAX_ATTEMPTS} was {} (limit {}); retrying ({next_attempt}/{MAX_ATTEMPTS})...",
                    format_bytes(size),
                    format_bytes(budget.limit),
                ),
                on_progress,
            );
            progress.reset_for_attempt();
            target = next_target;
        }
    }

    let smallest = best_size
        .map(format_bytes)
        .unwrap_or_else(|| "unknown size".to_string());
    bail!(
        "Could not compress {label} under {} after {MAX_ATTEMPTS} attempts (smallest output was {smallest})",
        format_bytes(budget.limit),
    )
}

pub fn compress_video(
    input: &Path,
    output: &Path,
    budget: Budget,
    is_gif: bool,
    allow_stream_copy: bool,
    on_progress: &mut impl FnMut(&str),
) -> Result<u64> {
    let label = if is_gif { "GIF" } else { "video" };
    let info = probe_media(input)?;
    let ext = input
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();

    if !is_gif && allow_stream_copy {
        if let Some(audio_kbps) = can_stream_copy(&ext, &info, budget.target) {
            crate::log::info(&format!(
                "Trying stream-copy fast path ({}, {:?} kbps video, {} kbps audio)",
                info.video_codec.as_deref().unwrap_or("unknown"),
                info.video_kbps,
                audio_kbps
            ));
            if let Ok(Some(size)) = try_stream_copy(input, output, audio_kbps, budget) {
                crate::log::info(&format!(
                    "Stream-copy fast path succeeded ({})",
                    format_bytes(size)
                ));
                return Ok(size);
            }
        }
    }

    let mut progress = ProgressState::new();

    if !is_gif {
        let mut hw_failed = false;
        for hw in available_hw_encoders() {
            let res = fit(
                label,
                budget,
                output,
                &mut progress,
                on_progress,
                |target, attempt, state, cb| {
                    let p = plan_for(label, target, info.duration, info.has_audio, info.video_kbps)?;
                    let job = EncodeJob {
                        input,
                        output,
                        plan: &p,
                        duration: info.duration,
                        is_gif: false,
                        attempt,
                    };
                    encode_hw_single_pass(hw, &job, state, cb)
                },
            );
            match res {
                Ok(size) => return Ok(size),
                Err(e) => {
                    hw_failed = true;
                    crate::log::info(&format!(
                        "Hardware encoder {hw} did not complete ({e:#}); falling back"
                    ));
                    let _ = fs::remove_file(output);
                    progress.reset_for_attempt();
                }
            }
        }
        if hw_failed {
            progress.maybe_emit_status(
                "Hardware encoder fallback: retrying with software encoder (libx264)...",
                on_progress,
            );
        }
    }

    fit(
        label,
        budget,
        output,
        &mut progress,
        on_progress,
        |target, attempt, state, cb| {
            let p = plan_for(label, target, info.duration, info.has_audio, info.video_kbps)?;
            let job = EncodeJob {
                input,
                output,
                plan: &p,
                duration: info.duration,
                is_gif,
                attempt,
            };
            encode_two_pass_x264(&job, state, cb)
        },
    )
}

pub fn plan_audio_kbps(target_bytes: u64, duration_secs: f64) -> Result<u64> {
    if !duration_secs.is_finite() || duration_secs <= 0.0 {
        bail!("Could not determine audio duration");
    }
    let raw_kbps = (target_bytes as f64 * 8.0) / duration_secs / 1000.0;
    let kbps = raw_kbps.floor().min(256.0) as u64;
    if kbps < 16 {
        bail!(
            "Target size ({}) is too small for a {} audio file: calculated bitrate ({:.1} kbps) is below the 16 kbps AAC minimum",
            format_bytes(target_bytes),
            format_duration(duration_secs),
            raw_kbps.max(0.0),
        );
    }
    Ok(kbps)
}

/// Audio-only files: single-pass AAC at the highest bitrate that fits.
pub fn compress_audio(
    input: &Path,
    output: &Path,
    budget: Budget,
    on_progress: &mut impl FnMut(&str),
) -> Result<u64> {
    let duration = probe_duration(input)?;
    let mut progress = ProgressState::new();

    fit(
        "audio",
        budget,
        output,
        &mut progress,
        on_progress,
        |target, attempt, state, cb| {
            let kbps = plan_audio_kbps(target, duration)?;
            let mut c = ffmpeg_base(input);
            c.args(["-vn", "-c:a", "aac", "-b:a"])
                .arg(format!("{kbps}k"))
                .arg(output);
            run_with_progress(c, duration, attempt, 0, 1, state, cb)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_video_gets_128k_audio_and_no_downscale() {
        // 9.5 MiB over 60 s ≈ 1328 kbps total
        let p = plan(9_961_472, 60.0, true).unwrap();
        assert_eq!(p, Plan { video_kbps: 1200, audio_kbps: 128, max_height: None });
    }

    #[test]
    fn low_bitrate_downscales_and_shrinks_audio() {
        // 2 MiB target (95%) over 120 s ≈ 133 kbps total
        let p = plan(1_992_294, 120.0, true).unwrap();
        assert_eq!(p.audio_kbps, 64);
        assert_eq!(p.max_height, Some(480));
    }

    #[test]
    fn no_audio_track_reserves_nothing() {
        assert_eq!(plan(9_961_472, 60.0, false).unwrap().audio_kbps, 0);
    }

    #[test]
    fn impossible_budget_is_an_error() {
        let err = plan(1_992_294, 3600.0, true).err().unwrap().to_string();
        assert!(err.contains("20 kbps minimum"), "unexpected error: {err}");
        assert!(err.contains("1h 00m 00s"), "unexpected error: {err}");

        let dur_err = plan(1_000_000, 0.0, true).err().unwrap().to_string();
        assert!(dur_err.contains("duration"), "unexpected error: {dur_err}");
    }

    #[test]
    fn audio_bitrate_floor_error_is_descriptive() {
        let err = plan_audio_kbps(1_000_000, 3600.0).err().unwrap().to_string();
        assert!(err.contains("16 kbps AAC minimum"), "unexpected error: {err}");
        assert!(err.contains("1h 00m 00s"), "unexpected error: {err}");
    }

    #[test]
    fn short_clip_caps_video_bitrate() {
        // 10 MiB over 2 s = 41,943 kbps raw, should cap at MAX_VIDEO_KBPS and source bitrate
        let p_uncapped_src = plan_with_cap(10_000_000, 2.0, false, None).unwrap();
        assert_eq!(p_uncapped_src.video_kbps, 25_000);

        let p_src_capped = plan_with_cap(10_000_000, 2.0, false, Some(2_500)).unwrap();
        assert_eq!(p_src_capped.video_kbps, 2_500);
    }

    #[test]
    fn stream_copy_triggers_when_video_already_fits() {
        let info = MediaInfo {
            duration: 60.0,
            has_audio: true,
            video_kbps: Some(900),
            video_codec: Some("h264".to_string()),
        };
        // 9.5 MiB / 60s ≈ 1266 kbps total; 900 + 128 <= 1266 * 0.92 (1164)
        assert_eq!(can_stream_copy("mp4", &info, 9_500_000), Some(128));
        // Doesn't stream-copy mkv or vp9
        assert_eq!(can_stream_copy("mkv", &info, 9_500_000), None);
    }

    #[test]
    fn fit_deletes_partial_output_on_error() {
        let dir = std::env::temp_dir().join(format!("fts_fit_cleanup_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let out = dir.join("partial.mp4");
        let budget = Budget::from_mb(1);
        let mut progress = ProgressState::new();
        let mut msgs = Vec::new();

        let res = fit("video", budget, &out, &mut progress, &mut |m| msgs.push(m.to_string()), |_, _, _, _| {
            fs::write(&out, b"partial-corrupt-data").unwrap();
            bail!("simulated ffmpeg failure");
        });
        assert!(res.is_err());
        assert!(!out.exists(), "partial output file must be removed on failure");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fit_reports_overshoot_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("fts_fit_overshoot_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let out = dir.join("overshoot.mp4");
        let budget = Budget::from_mb(1);
        let mut progress = ProgressState::with_interval(Duration::ZERO);
        let mut msgs = Vec::new();
        let mut attempts = 0_u32;

        let res = fit(
            "GIF",
            budget,
            &out,
            &mut progress,
            &mut |m| msgs.push(m.to_string()),
            |_, attempt, _, _| {
                attempts = attempt;
                let size = 1_500_000 - (attempt as usize * 100_000);
                fs::write(&out, vec![0u8; size]).unwrap();
                Ok(())
            },
        );
        assert_eq!(attempts, MAX_ATTEMPTS);
        let err = res.err().unwrap().to_string();
        assert!(err.contains("Could not compress GIF under 1.00 MB after 3 attempts"), "err: {err}");
        assert!(err.contains("smallest output was 1.14 MB"), "err: {err}");
        assert!(!out.exists(), "oversized output must be removed");
        assert_eq!(msgs.len(), 2, "expected 2 retry messages: {msgs:?}");
        assert!(msgs[0].contains("Attempt 1/3"));
        assert!(msgs[1].contains("Attempt 2/3"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fit_succeeds_on_retry_and_preserves_output() {
        let dir = std::env::temp_dir().join(format!("fts_fit_retry_ok_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let out = dir.join("ok.mp4");
        let budget = Budget::from_mb(1);
        let mut progress = ProgressState::with_interval(Duration::ZERO);
        let mut msgs = Vec::new();

        let size = fit(
            "video",
            budget,
            &out,
            &mut progress,
            &mut |m| msgs.push(m.to_string()),
            |_, attempt, _, _| {
                let len = if attempt == 1 { 1_200_000 } else { 800_000 };
                fs::write(&out, vec![0u8; len]).unwrap();
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(size, 800_000);
        assert!(out.is_file());
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].contains("retrying (2/3)"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn progress_state_formats_pass_attempt_and_throttles() {
        let mut state = ProgressState::with_interval(Duration::from_secs(60));
        let mut msgs = Vec::new();
        state.maybe_emit_progress(1, 3, 1, 2, 50, &mut |m| msgs.push(m.to_string()));
        assert!(msgs.is_empty(), "must throttle within min_interval");

        let mut unthrottled = ProgressState::with_interval(Duration::ZERO);
        unthrottled.maybe_emit_progress(1, 3, 1, 2, 25, &mut |m| msgs.push(m.to_string()));
        unthrottled.maybe_emit_progress(1, 3, 1, 2, 30, &mut |m| msgs.push(m.to_string())); // < +15%
        unthrottled.maybe_emit_progress(2, 3, 2, 2, 60, &mut |m| msgs.push(m.to_string()));
        assert_eq!(
            msgs,
            vec![
                "Compressing (pass 1/2 — 25%)...",
                "Compressing (attempt 2/3, pass 2/2 — 60%)...",
            ]
        );
    }
}
