# How Fit to Size Works (Architecture & Feature Reference)

This document explains the internal design, decision rules, and Windows integration details of `fit-to-size`.

---

## 1. End-to-End Execution Flow

When you click an item under **Compress to...** in Explorer (or invoke `fit-to-size.exe` from the CLI), [src/main.rs](src/main.rs) executes the following pipeline:

1. **CLI parsing & interactive modes (`clap`):**
   - Double-clicking `fit-to-size.exe` with no arguments opens a Win32 `MessageBoxW` setup dialog offering one-click Install, Reinstall, or Uninstall.
   - Otherwise requires one action: `--install`, `--uninstall`, `--copy-only <PATH>`, or `--file <PATH>` (with `--target-mb <f64>`, `--target-percent <5..=95>`, or `--custom`).
   - In release builds (`windows_subsystem = "windows"`), there is no console attached, so parse errors and runtime errors are logged to `%LOCALAPPDATA%\FitToSize\log.txt` and surfaced as Windows toast notifications.
2. **Custom size prompt (`--custom`):**
   - `extra::prompt_target_mb` launches a hidden PowerShell `Microsoft.VisualBasic.Interaction::InputBox` asking for a size in MB (`> 0` and `<= 4096`). Canceling exits cleanly without error.
3. **Single-instance queue (`src/queue.rs`):**
   - `QueueGuard::acquire` creates/opens the Win32 named mutex `Local\FitToSize_QueueMutex` and waits with `INFINITE`.
   - If multiple files are selected in Explorer, Windows launches one process per file; the mutex serializes them so only one heavy compression job runs at a time.
   - If a previous process crashed while holding the mutex, `WaitForSingleObject` returns `WAIT_ABANDONED`; `QueueGuard` logs the event, still takes ownership cleanly, and releases/closes the handle on `Drop`.
4. **Pre-flight inspection & smart target mode (`src/compressor/mod.rs`):**
   - `compressor::inspect` determines the file `Kind`, current byte size, and `Budget` from `TargetSpec`:
     - `TargetSpec::Mb(mb)`: `limit = round(mb * 1024 * 1024)`
     - `TargetSpec::Percent(pct)`: `limit = floor(input_size * (pct / 100.0))`
     - `target = floor(limit * 0.95)` (aiming 5% under the ceiling to absorb container/header overhead)
   - In `TargetMode::Smart` (default), if the input file's byte size is already `<= budget.limit`, it immediately returns `Outcome::AlreadySmall`, skips the `"Compressing..."` toast, writes no output file, and leaves `--replace` untouched. Compatible H.264/HEVC `.mp4`/`.mov` videos within bitrate headroom also take a `-c:v copy` fast path before re-encoding.
   - Passing `--mode reencode` (`TargetMode::Reencode`) bypasses both shortcuts and forces a full re-encode.
5. **Compression dispatch (`compressor::compress`):**
   - Fires `on_start` (`"Compressing..."` toast), detects the file type by extension (or `--to-gif` for video-to-GIF), runs the appropriate compressor (stripping metadata by default unless `--keep-metadata` is set), and writes a non-overwriting output path next to the original.
6. **Optional Recycle Bin replacement (`--replace`):**
   - Only after `Outcome::Done` succeeds and the output file is safely on disk, `extra::move_to_recycle_bin` calls `SHFileOperationW` (`FO_DELETE` with `FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI`) to send the original file to the Recycle Bin.
7. **Completion toast, buttons & logging (`src/notify.rs`, `src/clipboard.rs`):**
   - Drops `QueueGuard` first so queued batch jobs can proceed immediately, logs the result to `log.txt`, and shows a completion toast (`"Done: X.X MB\n<filename>"`) with **"Copy file"** (`CF_HDROP` via `clipboard::copy_file`) and **"Open folder"** (`explorer.exe /select,...`) buttons.

---

## 2. Format Routing & Compression Algorithms

### Supported Extensions & Output Formats

| Category | Input Extensions | Output Format | Handler |
|---|---|---|---|
| **Native Images** | `jpg`, `jpeg`, `png`, `webp`, `bmp`, `tif`, `tiff` | `.jpg` (opaque) or `.png` (alpha) | `compressor::image` |
| **FFmpeg-Decoded Images** | `heic`, `heif`, `avif` | `.jpg` (opaque) or `.png` (alpha) | `compressor::extra` → `image` |
| **Video** | `mp4`, `mov`, `mkv`, `webm`, `avi` | `.mp4` (H.264 + AAC) or `.gif` (`--to-gif`) | `compressor::video` / `gif` |
| **Animated GIF** | `gif` | `.gif` (palettegen/paletteuse) | `compressor::gif` |
| **Audio** | `mp3`, `wav`, `flac`, `m4a`, `aac`, `ogg`, `opus` | `.mp3` or `.m4a` | `compressor::audio` |
| **PDF** | `pdf` | `.pdf` (Ghostscript) or `.zip` fallback | `compressor::extra` |
| **Fallback (CLI `--file`)** | Any other extension | `.zip` (Deflate level 9) | `compressor::extra` |

---

### Image Pipeline (`src/compressor/image.rs`)

1. **EXIF orientation baking:**
   - Re-encoding strips EXIF metadata, which would otherwise cause phone photos to appear rotated sideways.
   - `compress_file` opens the file via `ImageReader`, reads `decoder.orientation()`, decodes into `DynamicImage`, and calls `img.apply_orientation(orientation)` so the rotation is baked into the pixel buffer.
2. **Transparency detection:**
   - `has_transparency` checks `img.color().has_alpha()` **and** scans pixels for any `alpha < 255`.
   - Images with an unused alpha channel (all pixels `255`) are treated as opaque so they can benefit from JPEG compression.
3. **Opaque path (`shrink_jpeg`):**
   - Converts to `RgbImage` and performs a **binary search** on JPEG quality (`10..=95`, at most 7 in-memory encodes per resolution) to find the highest quality whose encoded byte length is `<= target`.
   - If even `quality = 10` exceeds `target`, dimensions are multiplied by `0.75` using `FilterType::Lanczos3` and the quality search repeats until it fits (stopping with an error if either dimension drops below `32` px).
4. **Transparent path (`shrink_png`):**
   - Encodes as `Rgba8` PNG with `CompressionType::Best` and `PngFilter::Adaptive`.
   - Because PNG has no lossy quality slider, it downscales by `0.75` per step (`Lanczos3`) until the encoded PNG is `<= target` (or `< 32` px).
5. **HEIC / HEIF / AVIF (`extra::compress_ffmpeg_image`):**
   - Extracts frame 1 to a RAII-guarded temporary `.png` via `ffmpeg`, then passes it into `image::compress_file` so all EXIF/transparency/sizing rules apply identically.

---

### Video, Audio & GIF Pipelines (`src/compressor/video.rs`, `audio.rs`, `gif.rs`)

1. **Media probing (`ffprobe`):**
   - `probe_duration` queries `format=duration`, falling back to `stream=duration` if container format duration is `N/A`.
   - `probe_dimensions`, `probe_has_audio`, and `probe_video_stream` read resolution, audio presence, codec, and bitrate (with `format=bit_rate - audio_bit_rate` fallback).
2. **Bitrate & resolution planning (`plan_for`):**
   - `total_kbps = (target_bytes * 8.0) / duration_secs / 1000.0`
   - Audio allocation:
     - No audio track → `0` kbps (`-an`)
     - `total_kbps >= 1000` → `128` kbps AAC
     - `total_kbps >= 300` → `96` kbps AAC
     - Otherwise → `64` kbps AAC
   - `video_kbps = total_kbps - audio_kbps` (errors cleanly if `< 20` kbps).
   - **Bitrate capping:** Caps `video_kbps` at `25,000` kbps and, when source video bitrate is known, caps at the source bitrate so short clips are never inflated unnecessarily.
   - **Auto-downscaling:**
     - `video_kbps < 60` → caps height to `360p` (`scale=-2:'min(360,ih)'`)
     - `video_kbps < 150` → caps height to `480p` (`scale=-2:'min(480,ih)'`)
     - Otherwise preserves original height (never upscales).
3. **Stream-copy fast path (`can_stream_copy` + `try_stream_copy`):**
   - For `.mp4` / `.mov` files whose video stream is already `h264` or `hevc`, if `source_video_kbps + audio_kbps <= total_kbps * 0.92`, it attempts `-c:v copy` and only re-encodes audio (with `-movflags +faststart`).
   - If that lands `<= budget.limit`, it finishes without re-encoding video.
4. **Hardware encoder probing with `libx264` fallback (`probe_working_hw_encoder`):**
   - Runs a fast 1-frame `lavfi` test encode (`color=c=black:s=256x256:d=0.1`) in priority order (`h264_nvenc`, `h264_qsv`, `h264_amf`) and caches the first working encoder (`OnceLock`).
   - Hardware encodes use `-b:v <rate>k -maxrate <rate*1.2>k -bufsize <rate*2>k` (plus `-multipass fullres` for `h264_nvenc`) and `-movflags +faststart`.
   - If no GPU encoder works or if a hardware encode fails/overshoots at runtime, it falls back to **two-pass `libx264`** (`-preset medium -pix_fmt yuv420p -movflags +faststart`).
5. **Privacy metadata stripping (`apply_metadata_args`):**
   - All `ffmpeg` video, stream-copy, audio, and GIF commands pass `-map_metadata -1` by default to strip EXIF, GPS, and creation tags (omitted only when `--keep-metadata` is passed).
6. **Retry loop (`fit`) & cleanup guards:**
   - Checks actual output file size against `budget.limit` (up to `3` attempts). On overshoot, removes the file, logs/reports retry status, and scales the target by `(budget.target / actual_size) * 0.97`.
   - `OutputGuard` removes partial outputs on drop unless disarmed; `PassLog` removes temporary `fts_<pid>_<nanos>*` two-pass `.log` / `.log.mbtree` files on drop.
7. **Live progress reporting (`run_with_progress`):**
   - Passes `-progress pipe:1 -nostats` to `ffmpeg`, drains `stderr` on a background thread (preventing pipe deadlocks), parses `out_time_us=...` against `duration_secs`, and sends throttled toast updates (every `>= 10s` and `>= 15%` progress) including attempt and pass info.
8. **Audio-only path (`src/compressor/audio.rs`):**
   - Computes `clamp(floor((target_bytes * 8) / duration / 1000), 32, 320)` kbps (errors if `< 32` kbps), encoding `.mp3` inputs via `libmp3lame` and other audio formats via `aac` (`-movflags +faststart`) with `-progress pipe:1 -nostats` inside `fit()`.
9. **GIF path (`src/compressor/gif.rs`):**
   - Handles `.gif` inputs (and video inputs when `--to-gif` is passed) using two-step `palettegen` (into a RAII `TempFile` palette) + `paletteuse`, iteratively stepping FPS (`15 → 12 → 10 → 8`) and scaling width down by 20% per step until `<= budget.limit` (or `< 64px` width floor).

---

### PDF & ZIP Fallback (`src/compressor/extra.rs`)

- **PDF (`compress_pdf_or_zip`):**
  - Searches for `gswin64c.exe`, `gswin32c.exe`, or `gs.exe` (next to `fit-to-size.exe` or on `PATH`).
  - Tries Ghostscript presets in order of quality: `/printer`, `/ebook`, `/screen`, and `/screen` with 96 DPI image downsampling until the output is `<= budget.limit`.
  - If Ghostscript is not installed, falls back to `.zip` compression.
- **ZIP (`compress_zip`):**
  - Streams the input through `crc32fast::Hasher` and `flate2::write::DeflateEncoder` (`Compression::best()`) and emits a standard single-entry PKZIP archive with UTF-8 filename flag (`0x0800`). Fails cleanly if the compressed archive still exceeds `budget.limit` or the file exceeds 4 GiB.

---

## 3. Windows Integration Details

### Explorer Context Menu (`src/registry.rs`)

Writes strictly to `HKEY_CURRENT_USER` (no UAC elevation required):

- Root key: `HKCU\Software\Classes\*\shell\FitToSize`
  - `MUIVerb`: `"Compress to..."`
  - `Icon`: `"<exe_path>",0`
  - `SubCommands`: `""` (empty string tells Explorer to populate the cascading menu from the `shell` subkey)
  - `AppliesTo`: `System.FileExtension:=".jpg" OR ...` built dynamically from `compressor::all_extensions()`, hiding the menu on unsupported file types.
- Submenu keys under `...\FitToSize\shell\` (ordered alphabetically by key name; stale keys under `shell` are cleared on re-install):
  - `001_<mb>mb`, `002_<mb>mb`, ... → `"<exe>" --file "%1" --target-mb <mb>` (defaults to `2`, `10`, `25` MB, or custom `--presets` values)
  - `04_50pct` (`CommandFlags = 0x20` separator) → `"<exe>" --file "%1" --target-percent 50` (`"Shrink to 50%"`)
  - `05_25pct` → `"<exe>" --file "%1" --target-percent 25` (`"Shrink to 25%"`)
  - `998_custom` → `"<exe>" --file "%1" --custom`
  - `999_custom_replace` → `"<exe>" --file "%1" --custom --replace`

`--install` also registers `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\FitToSize` (`DisplayName`, `DisplayVersion`, `DisplayIcon`, `InstallLocation`, `EstimatedSize`, `UninstallString = "<exe>" --uninstall-app`, `QuietUninstallString = "<exe>" --uninstall --purge-logs`) so **Fit to Size** appears in **Windows Settings → Apps → Installed apps** without admin rights.

`--uninstall` removes `HKCU\Software\Classes\*\shell\FitToSize`, `HKCU\Software\Classes\AppUserModelId\FitToSize.App`, `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\FitToSize`, and any Start Menu shortcut while preserving `%LOCALAPPDATA%\FitToSize\log.txt` unless `--purge-logs` is also passed. Uninstalling from Windows Settings launches `--uninstall-app`, which confirms via `MessageBoxW`, removes all registry entries and logs, and exits cleanly.

> On Windows 11, classic `HKCU\Software\Classes\*\shell` verbs appear under **Show more options** (Shift+F10). Promoting an item to the Windows 11 top-level menu requires a COM `IExplorerCommand` DLL + sparse MSIX identity package.

### Custom Toast App ID (`src/notify.rs` & `src/registry.rs`)

- `--install` creates `HKCU\Software\Classes\AppUserModelId\FitToSize.App` with `DisplayName = "Fit to Size"` and `IconUri = <exe_path>`.
- `notify::show` detects that registry key and attaches `.app_id("FitToSize.App")` to `notify_rust::Notification` so Windows attributes toasts to **Fit to Size** rather than Windows PowerShell.

### Hidden & Low-Priority Subprocesses (`src/compressor/mod.rs`)

- `hidden_command` applies `CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS` (`0x0800_0000 | 0x0000_4000`) via `std::os::windows::process::CommandExt::creation_flags` to `ffmpeg`, `ffprobe`, and Ghostscript calls.
- `tool_path` prefers `<tool>.exe` in the same directory as `fit-to-size.exe` before falling back to `PATH`.

### Non-Overwriting Output Naming (`compressor::output_path`)

- Produces `<stem>_<target_mb>mb.<ext>` (e.g. `_2mb`, `_1.5mb`) or `<stem>_<percent>pct.<ext>` (e.g. `_50pct`, `_25pct`) in the input file's parent directory.
- If that path already exists (or equals `input`), increments `<stem>_<suffix> (1).<ext>`, `(2)`, etc.

### Rotating File Logger (`src/log.rs`)

- Writes `[YYYY-MM-DD HH:MM:SS.mmm] [INFO|ERROR] ...` lines to `%LOCALAPPDATA%\FitToSize\log.txt` (protected by an in-process `Mutex`).
- When `log.txt` reaches `1 MiB`, it rotates to `log.old.txt` before opening a fresh `log.txt`.
