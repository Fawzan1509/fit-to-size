# How Fit to Size Works (Architecture & Feature Reference)

This document explains the internal design, decision rules, and Windows integration details of `fit-to-size`.

---

## 1. End-to-End Execution Flow

When you click an item under **Compress to...** in Explorer (or invoke `fit-to-size.exe` from the CLI), [src/main.rs](src/main.rs) executes the following pipeline:

1. **CLI parsing (`clap`):**
   - Requires one mode: `--install`, `--uninstall`, or `--file <PATH>`.
   - In release builds (`windows_subsystem = "windows"`), there is no console attached, so parse errors and runtime errors are logged to `%LOCALAPPDATA%\FitToSize\log.txt` and surfaced as Windows toast notifications.
2. **Custom size prompt (when `--target-mb` is omitted):**
   - `extra::prompt_target_mb` launches a hidden PowerShell `Microsoft.VisualBasic.Interaction::InputBox` asking for a whole number in `1..=4096`. Canceling exits cleanly without error.
3. **Single-instance queue (`src/queue.rs`):**
   - `QueueGuard::acquire` creates/opens the Win32 named mutex `Local\FitToSizeCompressionQueue` and waits with `INFINITE`.
   - If multiple files are selected in Explorer, Windows launches one process per file; the mutex serializes them so only one heavy compression job runs at a time.
   - If a previous process crashed while holding the mutex, `WaitForSingleObject` returns `WAIT_ABANDONED`; `QueueGuard` logs the event, still takes ownership cleanly, and releases/closes the handle on `Drop`.
4. **Pre-flight inspection & smart target mode (`src/compressor/mod.rs`):**
   - `compressor::inspect` determines the file `Kind`, current byte size, and `Budget::from_mb(mb)`:
     - `limit = mb * 1024 * 1024` (hard ceiling in MiB)
     - `target = floor(limit * 0.95)` (aiming 5% under the ceiling to absorb container/header overhead)
   - In `TargetMode::Smart` (default), if the input file's byte size is already `<= budget.limit`, it immediately returns `Outcome::AlreadySmall`, skips the `"Compressing..."` toast, writes no output file, and leaves `--replace` untouched. Compatible H.264/HEVC `.mp4`/`.mov` videos within bitrate headroom also take a `-c:v copy` fast path before re-encoding.
   - Passing `--mode reencode` (`TargetMode::Reencode`) bypasses both shortcuts and forces a full re-encode.
5. **Compression dispatch (`compressor::compress`):**
   - Fires `on_start` (`"Compressing..."` toast), detects the file type by extension, runs the appropriate compressor, and writes a non-overwriting output path next to the original.
6. **Optional Recycle Bin replacement (`--replace`):**
   - Only after `Outcome::Done` succeeds and the output file is safely on disk, `extra::move_to_recycle_bin` calls `SHFileOperationW` (`FO_DELETE` with `FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI`) to send the original file to the Recycle Bin.
7. **Completion toast & logging:**
   - Displays `"Done: X.X MB\n<filename>"` and appends the result to `log.txt`.

---

## 2. Format Routing & Compression Algorithms

### Supported Extensions & Output Formats

| Category | Input Extensions | Output Format | Handler |
|---|---|---|---|
| **Native Images** | `jpg`, `jpeg`, `png`, `webp`, `bmp`, `tif`, `tiff` | `.jpg` (opaque) or `.png` (alpha) | `compressor::image` |
| **FFmpeg-Decoded Images** | `heic`, `heif`, `avif` | `.jpg` (opaque) or `.png` (alpha) | `compressor::extra` → `image` |
| **Video & Animated GIF** | `mp4`, `mov`, `mkv`, `webm`, `avi`, `gif` | `.mp4` (H.264 + AAC) | `compressor::video` |
| **Audio** | `mp3`, `wav`, `flac`, `m4a`, `aac`, `ogg`, `opus` | `.m4a` (AAC) | `compressor::video` |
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

### Video, GIF & Audio Pipeline (`src/compressor/video.rs`)

1. **Media probing (`ffprobe`):**
   - `probe_duration` queries `format=duration`, falling back to `stream=duration` if container format duration is `N/A`.
   - `probe_has_audio` checks for stream `a:0`.
   - `probe_video_stream` reads `codec_name` and `bit_rate` from `v:0`.
2. **Bitrate & resolution planning (`plan_with_cap`):**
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
   - **GIF handling:** Applies Lanczos scaling and even-dimension padding (`scale=...` / `pad=ceil(iw/2)*2:ceil(ih/2)*2`) because `yuv420p` H.264 requires even width and height.
3. **Stream-copy fast path (`can_stream_copy` + `try_stream_copy`):**
   - For `.mp4` / `.mov` files whose video stream is already `h264` or `hevc`, if `source_video_kbps + audio_kbps <= total_kbps * 0.92`, it attempts `-c:v copy` and only re-encodes audio (with `-movflags +faststart`).
   - If that lands `<= budget.limit`, it finishes without re-encoding video.
4. **Hardware encoder selection with `libx264` fallback:**
   - Queries `ffmpeg -hide_banner -encoders` once per process (`OnceLock`).
   - Tries detected GPU encoders in order (`h264_nvenc`, `h264_qsv`, `h264_amf`) in single-pass constrained VBR (`-b:v`, `-maxrate`, `-bufsize`).
   - If no hardware encoder is available, or if a hardware encoder fails at runtime (e.g., missing GPU/driver) or overshoots within 3 attempts, it falls back to **two-pass `libx264`** (`-preset medium -pix_fmt yuv420p`).
5. **Retry loop (`fit`) & cleanup guards:**
   - Checks actual output file size against `budget.limit` (up to `3` attempts). On overshoot, removes the file and scales the target by `(budget.target / actual_size) * 0.97`.
   - `OutputGuard` removes partial outputs on drop unless disarmed; `PassLog` removes temporary `fts_<pid>_<nanos>*` two-pass `.log` / `.log.mbtree` files on drop.
6. **Live progress reporting (`run_with_progress`):**
   - Passes `-progress pipe:1` to `ffmpeg`, drains `stderr` on a background thread (preventing pipe deadlocks), parses `out_time_us=...` against `duration_secs` (spanning 2 passes when running `libx264`), and sends a toast update whenever at least 10 seconds have elapsed and progress increased by at least 15%.
7. **Audio-only path (`compress_audio`):**
   - Single-pass AAC `.m4a` at `floor((target_bytes * 8) / duration / 1000)` kbps, capped at `256` kbps (errors if `< 16` kbps), wrapped in the same `fit()` retry loop.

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
  - `998_custom` → `"<exe>" --file "%1"`
  - `999_custom_replace` → `"<exe>" --file "%1" --replace`

`--uninstall` removes `HKCU\Software\Classes\*\shell\FitToSize`, `HKCU\Software\Classes\AppUserModelId\FitToSize.App`, and any Start Menu shortcut while preserving `%LOCALAPPDATA%\FitToSize\log.txt` unless `--purge-logs` is also passed.

> On Windows 11, classic `HKCU\Software\Classes\*\shell` verbs appear under **Show more options** (Shift+F10). Promoting an item to the Windows 11 top-level menu requires a COM `IExplorerCommand` DLL + sparse MSIX identity package.

### Custom Toast App ID (`src/notify.rs` & `src/registry.rs`)

- `--install` creates `HKCU\Software\Classes\AppUserModelId\FitToSize.App` with `DisplayName = "Fit to Size"` and `IconUri = <exe_path>`.
- `notify::show` detects that registry key and attaches `.app_id("FitToSize.App")` to `notify_rust::Notification` so Windows attributes toasts to **Fit to Size** rather than Windows PowerShell.

### Hidden & Low-Priority Subprocesses (`src/compressor/mod.rs`)

- `hidden_command` applies `CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS` (`0x0800_0000 | 0x0000_4000`) via `std::os::windows::process::CommandExt::creation_flags` to `ffmpeg`, `ffprobe`, and Ghostscript calls.
- `tool_path` prefers `<tool>.exe` in the same directory as `fit-to-size.exe` before falling back to `PATH`.

### Non-Overwriting Output Naming (`compressor::output_path`)

- Produces `<stem>_<target_mb>mb.<ext>` in the input file's parent directory.
- If that path already exists (or equals `input`), increments `<stem>_<target_mb>mb (1).<ext>`, `(2)`, etc.

### Rotating File Logger (`src/log.rs`)

- Writes `[YYYY-MM-DD HH:MM:SS.mmm] [INFO|ERROR] ...` lines to `%LOCALAPPDATA%\FitToSize\log.txt` (protected by an in-process `Mutex`).
- When `log.txt` reaches `1 MiB`, it rotates to `log.old.txt` before opening a fresh `log.txt`.
