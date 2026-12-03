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
    apply_faststart_args, apply_metadata_args, format_bytes, format_duration, hidden_command,
    run_checked, tool_path, Budget, OutputGuard,
};

const MIN_VIDEO_KBPS: f64 = 20.0;
const MAX_VIDEO_KBPS: f64 = 25_000.0;
pub(crate) const MAX_ATTEMPTS: u32 = 3;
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
    plan_for(
        "video",
        target_bytes,
        duration_secs,
        has_audio,
        source_video_kbps,
    )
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
    Ok(Plan {
        video_kbps: video_kbps as u64,
        audio_kbps,
        max_height,
    })
}

pub fn can_stream_copy(ext: &str, info: &MediaInfo, target_bytes: u64) -> Option<u64> {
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

pub(crate) fn probe_duration(input: &Path) -> Result<f64> {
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
                if d.is_finite() && d > 0.0 {
                    return Ok(d);
                }
            }
        }
    }
    bail!("ffprobe returned no usable duration")
}

pub(crate) fn probe_dimensions(input: &Path) -> Result<(u32, u32)> {
    let mut cmd = hidden_command(tool_path("ffprobe"));
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height",
        "-of",
        "csv=p=0",
        "-i",
    ])
    .arg(input);
    let out = run_checked(cmd)?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().unwrap_or("").trim();
    let mut parts = line.split(',');
    let w = parts
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&v| v > 0);
    let h = parts
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&v| v > 0);
    match (w, h) {
        (Some(w), Some(h)) => Ok((w, h)),
        _ => bail!("ffprobe returned no usable video dimensions ({line:?})"),
    }
}

#[derive(Default)]
struct StreamProps {
    codec_type: Option<String>,
    codec_name: Option<String>,
    duration: Option<f64>,
    bps: Option<u64>,
}

enum ProbeSection {
    None,
    Stream(StreamProps),
    Format,
}

fn parse_positive_duration(val: &str) -> Option<f64> {
    let d: f64 = val.trim().parse().ok()?;
    (d.is_finite() && d > 0.0).then_some(d)
}

fn parse_positive_bps(val: &str) -> Option<u64> {
    let bps: u64 = val.trim().parse().ok()?;
    (bps > 0).then_some(bps)
}

struct ProbeAccumulator {
    format_duration: Option<f64>,
    format_bps: Option<u64>,
    seen_video: bool,
    video_codec: Option<String>,
    video_stream_bps: Option<u64>,
    video_duration: Option<f64>,
    has_audio: bool,
    // Tracks the sum of all audio bitrates only if every audio stream reports a valid positive value.
    audio_total_bps: Option<u64>,
    audio_duration: Option<f64>,
}

impl Default for ProbeAccumulator {
    fn default() -> Self {
        Self {
            format_duration: None,
            format_bps: None,
            seen_video: false,
            video_codec: None,
            video_stream_bps: None,
            video_duration: None,
            has_audio: false,
            audio_total_bps: Some(0),
            audio_duration: None,
        }
    }
}

impl ProbeAccumulator {
    fn commit_stream(&mut self, props: StreamProps) {
        let Some(kind) = props.codec_type.as_deref() else {
            return;
        };
        if kind.eq_ignore_ascii_case("video") {
            if !self.seen_video {
                self.seen_video = true;
                self.video_codec = props.codec_name;
                self.video_stream_bps = props.bps;
            }
            if self.video_duration.is_none() {
                self.video_duration = props.duration;
            }
        } else if kind.eq_ignore_ascii_case("audio") {
            self.has_audio = true;
            self.audio_total_bps = match (self.audio_total_bps, props.bps) {
                (Some(sum), Some(bps)) => sum.checked_add(bps),
                _ => None,
            };
            if self.audio_duration.is_none() {
                self.audio_duration = props.duration;
            }
        }
    }
}

pub(crate) fn parse_probe_output(text: &str) -> Result<MediaInfo> {
    let mut section = ProbeSection::None;
    let mut acc = ProbeAccumulator::default();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        match line {
            "[STREAM]" => {
                if let ProbeSection::Stream(prev) =
                    std::mem::replace(&mut section, ProbeSection::Stream(StreamProps::default()))
                {
                    acc.commit_stream(prev);
                }
                continue;
            }
            "[/STREAM]" => {
                if let ProbeSection::Stream(prev) =
                    std::mem::replace(&mut section, ProbeSection::None)
                {
                    acc.commit_stream(prev);
                }
                continue;
            }
            "[FORMAT]" => {
                if let ProbeSection::Stream(prev) =
                    std::mem::replace(&mut section, ProbeSection::Format)
                {
                    acc.commit_stream(prev);
                }
                continue;
            }
            "[/FORMAT]" => {
                section = ProbeSection::None;
                continue;
            }
            _ => {}
        }

        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if val.is_empty() || val.eq_ignore_ascii_case("N/A") {
            continue;
        }

        match &mut section {
            ProbeSection::Stream(props) => match key {
                "codec_type" => props.codec_type = Some(val.to_string()),
                "codec_name" => props.codec_name = Some(val.to_string()),
                "duration" if props.duration.is_none() => {
                    props.duration = parse_positive_duration(val);
                }
                "bit_rate" if props.bps.is_none() => {
                    props.bps = parse_positive_bps(val);
                }
                _ => {}
            },
            ProbeSection::Format => match key {
                "duration" if acc.format_duration.is_none() => {
                    acc.format_duration = parse_positive_duration(val);
                }
                "bit_rate" if acc.format_bps.is_none() => {
                    acc.format_bps = parse_positive_bps(val);
                }
                _ => {}
            },
            ProbeSection::None => {}
        }
    }

    if let ProbeSection::Stream(prev) = section {
        acc.commit_stream(prev);
    }

    let duration = acc
        .format_duration
        .or(acc.video_duration)
        .or(acc.audio_duration)
        .context("ffprobe returned no usable duration")?;

    let stream_kbps = acc
        .video_stream_bps
        .map(|bps| bps / 1000)
        .filter(|&k| k > 0);
    let video_kbps = stream_kbps.or_else(|| {
        let fb = acc.format_bps?;
        let audio_bps = if acc.has_audio {
            acc.audio_total_bps?
        } else {
            0
        };
        let video_bps = fb.checked_sub(audio_bps)?;
        let kbps = video_bps / 1000;
        (kbps > 0).then_some(kbps)
    });

    Ok(MediaInfo {
        duration,
        has_audio: acc.has_audio,
        video_kbps,
        video_codec: acc.video_codec,
    })
}

pub fn probe_media(input: &Path) -> Result<MediaInfo> {
    let mut cmd = hidden_command(tool_path("ffprobe"));
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration,bit_rate:stream=codec_type,codec_name,duration,bit_rate",
        "-of",
        "default=noprint_wrappers=0",
        "-i",
    ])
    .arg(input);
    let out = run_checked(cmd)?;
    parse_probe_output(&String::from_utf8_lossy(&out.stdout))
}

// ---------- GPU hardware encoder probing (1-frame test encode) ----------

fn test_hw_encoder(encoder: &str) -> bool {
    let mut cmd = hidden_command(tool_path("ffmpeg"));
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=256x256:d=0.1",
        "-frames:v",
        "1",
        "-c:v",
        encoder,
        "-f",
        "null",
        "-",
    ]);
    matches!(cmd.output(), Ok(out) if out.status.success())
}

fn probe_working_hw_encoder() -> Option<&'static str> {
    static WORKING: OnceLock<Option<&'static str>> = OnceLock::new();
    *WORKING.get_or_init(|| {
        let found = HW_ENCODERS
            .iter()
            .copied()
            .find(|&enc| test_hw_encoder(enc));
        match found {
            Some(enc) => crate::log::info(&format!("Detected working hardware encoder: {enc}")),
            None => crate::log::info("No working GPU H.264 encoder detected; using libx264"),
        }
        found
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

pub(crate) fn ffmpeg_base(input: &Path) -> Command {
    let mut c = hidden_command(tool_path("ffmpeg"));
    c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"])
        .arg(input);
    c
}

pub(crate) struct ProgressState {
    last_emit: Instant,
    min_interval: Duration,
    last_pct: u8,
}

impl ProgressState {
    pub(crate) fn new() -> Self {
        Self::with_interval(Duration::from_secs(10))
    }

    pub(crate) fn with_interval(min_interval: Duration) -> Self {
        Self {
            last_emit: Instant::now(),
            min_interval,
            last_pct: 0,
        }
    }

    pub(crate) fn reset_for_attempt(&mut self) {
        self.last_pct = 0;
    }

    fn format_progress(
        attempt: u32,
        max_attempts: u32,
        pass: u8,
        total_passes: u8,
        pct: u8,
    ) -> String {
        match (attempt > 1, total_passes > 1) {
            (true, true) => format!(
                "Compressing (attempt {attempt}/{max_attempts}, pass {pass}/{total_passes} — {pct}%)..."
            ),
            (true, false) => format!("Compressing (attempt {attempt}/{max_attempts} — {pct}%)..."),
            (false, true) => format!("Compressing (pass {pass}/{total_passes} — {pct}%)..."),
            (false, false) => format!("Compressing ({pct}%)..."),
        }
    }

    pub(crate) fn maybe_emit_progress(
        &mut self,
        attempt: u32,
        max_attempts: u32,
        pass: u8,
        total_passes: u8,
        pct: u8,
        on_progress: &mut dyn FnMut(&str),
    ) {
        if self.last_emit.elapsed() >= self.min_interval && pct >= self.last_pct.saturating_add(15)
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

    pub(crate) fn maybe_emit_status(&mut self, msg: &str, on_progress: &mut dyn FnMut(&str)) {
        if self.last_emit.elapsed() >= self.min_interval {
            self.last_emit = Instant::now();
            on_progress(msg);
        }
    }
}

pub(crate) fn run_with_progress(
    mut cmd: Command,
    duration_secs: f64,
    attempt: u32,
    pass_index: u8,
    total_passes: u8,
    state: &mut ProgressState,
    on_progress: &mut dyn FnMut(&str),
) -> Result<()> {
    cmd.args(["-progress", "pipe:1", "-nostats"])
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

fn vf_filter(max_height: Option<u32>) -> Option<String> {
    max_height.map(|h| format!("scale=-2:'min({h},ih)'"))
}

fn apply_audio_args(cmd: &mut Command, audio_kbps: u64) {
    if audio_kbps > 0 {
        cmd.args(["-map", "0:a:0", "-c:a", "aac", "-b:a"])
            .arg(format!("{audio_kbps}k"));
    } else {
        cmd.arg("-an");
    }
}

struct EncodeJob<'a> {
    input: &'a Path,
    output: &'a Path,
    plan: &'a Plan,
    duration: f64,
    attempt: u32,
    keep_metadata: bool,
}

fn build_x264_pass_cmd(job: &EncodeJob<'_>, log: &PassLog, pass: u8) -> Command {
    let preset = if pass == 1 { "veryfast" } else { "medium" };
    let mut c = ffmpeg_base(job.input);
    c.args([
        "-map", "0:v:0", "-c:v", "libx264", "-preset", preset, "-pix_fmt", "yuv420p", "-b:v",
    ])
    .arg(format!("{}k", job.plan.video_kbps));
    if let Some(vf) = vf_filter(job.plan.max_height) {
        c.arg("-vf").arg(vf);
    }
    c.args(["-pass", &pass.to_string(), "-passlogfile"])
        .arg(&log.prefix);
    apply_metadata_args(&mut c, job.keep_metadata);
    c
}

fn encode_two_pass_x264(
    job: &EncodeJob<'_>,
    progress: &mut ProgressState,
    on_progress: &mut dyn FnMut(&str),
) -> Result<()> {
    let log = PassLog::new();

    let mut pass1 = build_x264_pass_cmd(job, &log, 1);
    pass1.args(["-an", "-f", "null", "NUL"]);
    run_with_progress(
        pass1,
        job.duration,
        job.attempt,
        0,
        2,
        progress,
        on_progress,
    )?;

    let mut pass2 = build_x264_pass_cmd(job, &log, 2);
    apply_audio_args(&mut pass2, job.plan.audio_kbps);
    apply_faststart_args(&mut pass2);
    pass2.arg(job.output);
    run_with_progress(
        pass2,
        job.duration,
        job.attempt,
        1,
        2,
        progress,
        on_progress,
    )?;
    Ok(())
}

fn build_hw_video_cmd(encoder: &str, job: &EncodeJob<'_>) -> Command {
    let maxrate = ((job.plan.video_kbps as f64) * 1.2).round().max(1.0) as u64;
    let bufsize = job.plan.video_kbps.saturating_mul(2);

    let mut c = ffmpeg_base(job.input);
    c.args([
        "-map", "0:v:0", "-c:v", encoder, "-pix_fmt", "yuv420p", "-b:v",
    ])
    .arg(format!("{}k", job.plan.video_kbps))
    .arg("-maxrate")
    .arg(format!("{maxrate}k"))
    .arg("-bufsize")
    .arg(format!("{bufsize}k"));
    if encoder == "h264_nvenc" {
        c.args(["-multipass", "fullres"]);
    }
    if let Some(vf) = vf_filter(job.plan.max_height) {
        c.arg("-vf").arg(vf);
    }
    apply_audio_args(&mut c, job.plan.audio_kbps);
    apply_metadata_args(&mut c, job.keep_metadata);
    apply_faststart_args(&mut c);
    c.arg(job.output);
    c
}

fn encode_hw_single_pass(
    encoder: &str,
    job: &EncodeJob<'_>,
    progress: &mut ProgressState,
    on_progress: &mut dyn FnMut(&str),
) -> Result<()> {
    let c = build_hw_video_cmd(encoder, job);
    run_with_progress(c, job.duration, job.attempt, 0, 1, progress, on_progress)
}

fn build_stream_copy_cmd(
    input: &Path,
    output: &Path,
    audio_kbps: u64,
    keep_metadata: bool,
) -> Command {
    let mut c = ffmpeg_base(input);
    c.args(["-map", "0:v:0", "-c:v", "copy"]);
    apply_audio_args(&mut c, audio_kbps);
    apply_metadata_args(&mut c, keep_metadata);
    apply_faststart_args(&mut c);
    c.arg(output);
    c
}

fn try_stream_copy(
    input: &Path,
    output: &Path,
    audio_kbps: u64,
    budget: Budget,
    keep_metadata: bool,
) -> Result<Option<u64>> {
    let guard = OutputGuard::new(output);
    let c = build_stream_copy_cmd(input, output, audio_kbps, keep_metadata);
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
pub(crate) fn fit(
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
    allow_stream_copy: bool,
    keep_metadata: bool,
    on_progress: &mut impl FnMut(&str),
) -> Result<u64> {
    let info = probe_media(input)?;
    let ext = input
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();

    if allow_stream_copy {
        if let Some(audio_kbps) = can_stream_copy(&ext, &info, budget.target) {
            crate::log::info(&format!(
                "Trying stream-copy fast path ({}, {:?} kbps video, {} kbps audio)",
                info.video_codec.as_deref().unwrap_or("unknown"),
                info.video_kbps,
                audio_kbps
            ));
            if let Ok(Some(size)) =
                try_stream_copy(input, output, audio_kbps, budget, keep_metadata)
            {
                crate::log::info(&format!(
                    "Stream-copy fast path succeeded ({})",
                    format_bytes(size)
                ));
                return Ok(size);
            }
        }
    }

    let mut progress = ProgressState::new();

    if let Some(hw) = probe_working_hw_encoder() {
        let res = fit(
            "video",
            budget,
            output,
            &mut progress,
            on_progress,
            |target, attempt, state, cb| {
                let p = plan_for(
                    "video",
                    target,
                    info.duration,
                    info.has_audio,
                    info.video_kbps,
                )?;
                let job = EncodeJob {
                    input,
                    output,
                    plan: &p,
                    duration: info.duration,
                    attempt,
                    keep_metadata,
                };
                encode_hw_single_pass(hw, &job, state, cb)
            },
        );
        match res {
            Ok(size) => return Ok(size),
            Err(e) => {
                crate::log::info(&format!(
                    "Hardware encoder {hw} did not complete ({e:#}); falling back to libx264"
                ));
                let _ = fs::remove_file(output);
                progress.reset_for_attempt();
                progress.maybe_emit_status(
                    "Hardware encoder fallback: retrying with software encoder (libx264)...",
                    on_progress,
                );
            }
        }
    }

    fit(
        "video",
        budget,
        output,
        &mut progress,
        on_progress,
        |target, attempt, state, cb| {
            let p = plan_for(
                "video",
                target,
                info.duration,
                info.has_audio,
                info.video_kbps,
            )?;
            let job = EncodeJob {
                input,
                output,
                plan: &p,
                duration: info.duration,
                attempt,
                keep_metadata,
            };
            encode_two_pass_x264(&job, state, cb)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd_args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn normal_video_gets_128k_audio_and_no_downscale() {
        // 9.5 MiB over 60 s ≈ 1328 kbps total
        let p = plan(9_961_472, 60.0, true).unwrap();
        assert_eq!(
            p,
            Plan {
                video_kbps: 1200,
                audio_kbps: 128,
                max_height: None
            }
        );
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
    fn short_clip_caps_video_bitrate() {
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
        assert_eq!(can_stream_copy("mp4", &info, 9_500_000), Some(128));
        assert_eq!(can_stream_copy("mkv", &info, 9_500_000), None);
    }

    #[test]
    fn generated_video_commands_include_privacy_faststart_and_nvenc_multipass() {
        let plan = Plan {
            video_kbps: 1000,
            audio_kbps: 128,
            max_height: None,
        };
        let input = Path::new("in.mp4");
        let output = Path::new("out.mp4");

        // Strip metadata by default + faststart + NVENC multipass & 1.2x/2x rate control
        let job_strip = EncodeJob {
            input,
            output,
            plan: &plan,
            duration: 10.0,
            attempt: 1,
            keep_metadata: false,
        };
        let nvenc_args = cmd_args(&build_hw_video_cmd("h264_nvenc", &job_strip));
        assert!(nvenc_args.windows(2).any(|w| w == ["-map_metadata", "-1"]));
        assert!(nvenc_args
            .windows(2)
            .any(|w| w == ["-movflags", "+faststart"]));
        assert!(nvenc_args
            .windows(2)
            .any(|w| w == ["-multipass", "fullres"]));
        assert!(nvenc_args.windows(2).any(|w| w == ["-maxrate", "1200k"]));
        assert!(nvenc_args.windows(2).any(|w| w == ["-bufsize", "2000k"]));

        // Keep metadata when requested
        let job_keep = EncodeJob {
            keep_metadata: true,
            ..job_strip
        };
        let qsv_args = cmd_args(&build_hw_video_cmd("h264_qsv", &job_keep));
        assert!(!qsv_args.windows(2).any(|w| w == ["-map_metadata", "-1"]));
        assert!(!qsv_args.iter().any(|a| a == "-multipass"));
        assert!(qsv_args
            .windows(2)
            .any(|w| w == ["-movflags", "+faststart"]));

        // Stream copy strips metadata & sets faststart
        let copy_args = cmd_args(&build_stream_copy_cmd(input, output, 96, false));
        assert!(copy_args.windows(2).any(|w| w == ["-map_metadata", "-1"]));
        assert!(copy_args
            .windows(2)
            .any(|w| w == ["-movflags", "+faststart"]));

        // Software 2-pass libx264 uses veryfast for pass 1 and medium for pass 2
        let log = PassLog::new();
        let p1_args = cmd_args(&build_x264_pass_cmd(&job_strip, &log, 1));
        assert!(p1_args.windows(2).any(|w| w == ["-preset", "veryfast"]));
        assert!(p1_args.windows(2).any(|w| w == ["-pass", "1"]));
        assert!(p1_args.windows(2).any(|w| w == ["-map_metadata", "-1"]));

        let p2_args = cmd_args(&build_x264_pass_cmd(&job_strip, &log, 2));
        assert!(p2_args.windows(2).any(|w| w == ["-preset", "medium"]));
        assert!(p2_args.windows(2).any(|w| w == ["-pass", "2"]));
    }

    #[test]
    fn parse_probe_normal_video_with_audio() {
        let out = "\
[STREAM]
codec_name=h264
codec_type=video
duration=60.500000
bit_rate=1500000
[/STREAM]
[STREAM]
codec_name=aac
codec_type=audio
duration=60.500000
bit_rate=128000
[/STREAM]
[FORMAT]
duration=60.500000
bit_rate=1635000
[/FORMAT]
";
        let info = parse_probe_output(out).unwrap();
        assert_eq!(info.duration, 60.5);
        assert!(info.has_audio);
        assert_eq!(info.video_codec.as_deref(), Some("h264"));
        assert_eq!(info.video_kbps, Some(1500));
    }

    #[test]
    fn parse_probe_video_without_audio() {
        let out = "\
[STREAM]
codec_name=hevc
codec_type=video
duration=12.0
bit_rate=900000
[/STREAM]
[FORMAT]
duration=12.0
bit_rate=905000
[/FORMAT]
";
        let info = parse_probe_output(out).unwrap();
        assert_eq!(info.duration, 12.0);
        assert!(!info.has_audio);
        assert_eq!(info.video_codec.as_deref(), Some("hevc"));
        assert_eq!(info.video_kbps, Some(900));
    }

    #[test]
    fn parse_probe_handles_na_invalid_values_and_stream_duration_fallback() {
        let out = "\
[STREAM]
codec_type=video
codec_name=vp9
duration=42.25
bit_rate=N/A
[/STREAM]
[STREAM]
codec_type=audio
codec_name=opus
duration=N/A
bit_rate=-500
[/STREAM]
[FORMAT]
duration=N/A
bit_rate=0
[/FORMAT]
";
        let info = parse_probe_output(out).unwrap();
        assert_eq!(info.duration, 42.25);
        assert!(info.has_audio);
        assert_eq!(info.video_codec.as_deref(), Some("vp9"));
        assert_eq!(info.video_kbps, None);
    }

    #[test]
    fn parse_probe_derives_video_bitrate_from_format_minus_audio() {
        let out = "\
[STREAM]
codec_type=video
codec_name=h264
duration=N/A
bit_rate=N/A
[/STREAM]
[STREAM]
codec_type=audio
codec_name=aac
duration=30.0
bit_rate=128000
[/STREAM]
[FORMAT]
duration=30.0
bit_rate=1128000
[/FORMAT]
";
        let info = parse_probe_output(out).unwrap();
        assert_eq!(info.duration, 30.0);
        assert!(info.has_audio);
        assert_eq!(info.video_kbps, Some(1000));

        // Non-positive derived bitrate returns None instead of Some(0)
        let too_small = "\
[STREAM]
codec_type=video
codec_name=h264
bit_rate=N/A
[/STREAM]
[STREAM]
codec_type=audio
codec_name=aac
bit_rate=128000
[/STREAM]
[FORMAT]
duration=30.0
bit_rate=100000
[/FORMAT]
";
        assert_eq!(parse_probe_output(too_small).unwrap().video_kbps, None);
    }

    #[test]
    fn parse_probe_multi_audio_subtracts_all_known_bitrates() {
        let out = "\
[STREAM]
codec_type=video
codec_name=h264
bit_rate=N/A
[/STREAM]
[STREAM]
codec_type=audio
codec_name=aac
bit_rate=128000
[/STREAM]
[STREAM]
codec_type=audio
codec_name=ac3
bit_rate=192000
[/STREAM]
[FORMAT]
duration=25.0
bit_rate=1320000
[/FORMAT]
";
        let info = parse_probe_output(out).unwrap();
        assert!(info.has_audio);
        assert_eq!(info.video_kbps, Some(1000));

        // Subtraction leaving < 1000 bps or <= 0 bps returns None
        let sub_kbps = "\
[STREAM]
codec_type=video
codec_name=h264
bit_rate=N/A
[/STREAM]
[STREAM]
codec_type=audio
codec_name=aac
bit_rate=128000
[/STREAM]
[STREAM]
codec_type=audio
codec_name=aac
bit_rate=192000
[/STREAM]
[FORMAT]
duration=25.0
bit_rate=320500
[/FORMAT]
";
        assert_eq!(parse_probe_output(sub_kbps).unwrap().video_kbps, None);
    }

    #[test]
    fn parse_probe_multi_audio_with_unknown_bitrate_returns_none() {
        let out = "\
[STREAM]
codec_type=video
codec_name=h264
bit_rate=N/A
[/STREAM]
[STREAM]
codec_type=audio
codec_name=aac
bit_rate=128000
[/STREAM]
[STREAM]
codec_type=audio
codec_name=dts
bit_rate=N/A
[/STREAM]
[FORMAT]
duration=45.0
bit_rate=1500000
[/FORMAT]
";
        let info = parse_probe_output(out).unwrap();
        assert!(info.has_audio);
        assert_eq!(info.video_kbps, None);
    }

    #[test]
    fn parse_probe_no_audio_with_missing_direct_video_bitrate_uses_format_bitrate() {
        let out = "\
[STREAM]
codec_type=video
codec_name=vp9
bit_rate=N/A
[/STREAM]
[FORMAT]
duration=15.0
bit_rate=1200000
[/FORMAT]
";
        let info = parse_probe_output(out).unwrap();
        assert!(!info.has_audio);
        assert_eq!(info.video_kbps, Some(1200));
    }

    #[test]
    fn parse_probe_direct_video_bitrate_authoritative_when_audio_incomplete() {
        let out = "\
[STREAM]
codec_type=video
codec_name=h264
bit_rate=1500000
[/STREAM]
[STREAM]
codec_type=audio
codec_name=aac
bit_rate=N/A
[/STREAM]
[STREAM]
codec_type=audio
codec_name=opus
bit_rate=128000
[/STREAM]
[FORMAT]
duration=20.0
bit_rate=N/A
[/FORMAT]
";
        let info = parse_probe_output(out).unwrap();
        assert!(info.has_audio);
        assert_eq!(info.video_kbps, Some(1500));
    }

    #[test]
    fn parse_probe_ignores_subtitle_and_data_streams_and_picks_first_video() {
        let out = "\
[STREAM]
codec_type=data
codec_name=bin_data
duration=999.0
bit_rate=10000
[/STREAM]
[STREAM]
codec_type=subtitle
codec_name=mov_text
duration=999.0
bit_rate=5000
[/STREAM]
[STREAM]
codec_type=video
codec_name=h264
duration=20.0
bit_rate=800000
[/STREAM]
[STREAM]
codec_type=video
codec_name=mjpeg
duration=20.0
bit_rate=50000
[/STREAM]
[FORMAT]
duration=20.0
bit_rate=850000
[/FORMAT]
";
        let info = parse_probe_output(out).unwrap();
        assert_eq!(info.duration, 20.0);
        assert!(!info.has_audio);
        assert_eq!(info.video_codec.as_deref(), Some("h264"));
        assert_eq!(info.video_kbps, Some(800));
    }

    #[test]
    fn parse_probe_rejects_incomplete_or_invalid_input() {
        assert!(parse_probe_output("").is_err());
        assert!(parse_probe_output("garbage without sections\n").is_err());
        assert!(parse_probe_output("[FORMAT]\nduration=NaN\n[/FORMAT]\n").is_err());
        assert!(parse_probe_output("[FORMAT]\nduration=-5.0\n[/FORMAT]\n").is_err());
        assert!(parse_probe_output("[FORMAT]\nduration=inf\n[/FORMAT]\n").is_err());
    }

    #[test]
    fn fit_deletes_partial_output_on_error() {
        let dir = std::env::temp_dir().join(format!("fts_fit_cleanup_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let out = dir.join("partial.mp4");
        let budget = Budget::from_mb(1.0);
        let mut progress = ProgressState::new();
        let mut msgs = Vec::new();

        let res = fit(
            "video",
            budget,
            &out,
            &mut progress,
            &mut |m| msgs.push(m.to_string()),
            |_, _, _, _| {
                fs::write(&out, b"partial-corrupt-data").unwrap();
                bail!("simulated ffmpeg failure");
            },
        );
        assert!(res.is_err());
        assert!(
            !out.exists(),
            "partial output file must be removed on failure"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fit_reports_overshoot_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("fts_fit_overshoot_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let out = dir.join("overshoot.mp4");
        let budget = Budget::from_mb(1.0);
        let mut progress = ProgressState::with_interval(Duration::ZERO);
        let mut msgs = Vec::new();
        let mut attempts = 0_u32;

        let res = fit(
            "video",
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
        assert!(
            err.contains("Could not compress video under 1.00 MB after 3 attempts"),
            "err: {err}"
        );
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
        let budget = Budget::from_mb(1.0);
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
        unthrottled.maybe_emit_progress(1, 3, 1, 2, 30, &mut |m| msgs.push(m.to_string()));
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
