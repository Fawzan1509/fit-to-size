# Fit to Size

A lightweight Windows Explorer right-click utility (`Compress to...`) that shrinks images, videos, audio files, GIFs, PDFs, and general files under a target size in MB—without opening a terminal window or overwriting your originals.

---

## Features

- **Windows Explorer integration (no admin required):** Registers strictly under `HKEY_CURRENT_USER` (`HKCU\Software\Classes\*\shell\FitToSize`) with dynamic `AppliesTo` extension filtering and:
  - Customizable MB presets (defaulting to **Under 2 MB**, **Under 10 MB**, **Under 25 MB**)
  - **Custom size...** (prompts for any limit from `1` to `4096` MB)
  - **Custom size (replace original)...** (compresses first, then moves the original to the Recycle Bin via `SHFileOperationW` with `FOF_ALLOWUNDO`—never touching originals if already under the limit or on error)
- **Smart image compression:**
  - Accepts `.jpg`, `.jpeg`, `.png`, `.webp`, `.bmp`, `.tif`, `.tiff`, plus `.heic`, `.heif`, and `.avif` (via `ffmpeg`).
  - Applies EXIF orientation before re-encoding so rotated phone photos stay upright.
  - Converts opaque images to `.jpg` using binary search on JPEG quality (`10..=95`), downscaling with Lanczos3 only if needed.
  - Keeps images with real transparency as `.png` and downscales to fit.
- **Smart video & GIF compression:**
  - Accepts `.mp4`, `.mov`, `.mkv`, `.webm`, `.avi`, and `.gif`, outputting H.264/AAC `.mp4` with `+faststart`.
  - Fast-paths `h264`/`hevc` `.mp4`/`.mov` files with `-c:v copy` when only lowering audio bitrate is enough.
  - Tries GPU encoders (`h264_nvenc`, `h264_qsv`, `h264_amf`) and automatically falls back to two-pass `libx264`.
  - Runs `ffmpeg`/`ffprobe` hidden and at below-normal CPU priority so your PC stays responsive.
  - Retries up to 3 times if output overshoots the limit, and cleans up partial files/pass logs on failure.
- **Audio, PDF, and ZIP fallback:**
  - Audio (`.mp3`, `.wav`, `.flac`, `.m4a`, `.aac`, `.ogg`, `.opus`) → single-pass AAC `.m4a`.
  - PDF (`.pdf`) → compressed via Ghostscript (`gswin64c.exe` / `gswin32c.exe` / `gs.exe`) if installed, or `.zip` fallback otherwise.
  - Any other file passed via CLI → Deflate `.zip` archive (if it can fit under the limit).
- **Multi-select safe & non-destructive:**
  - Uses a Win32 named mutex (`Local\FitToSizeCompressionQueue`) so multi-selected files queue sequentially instead of launching concurrent `ffmpeg` jobs.
  - Never overwrites existing files (auto-suffixes `<stem>_10mb (1).ext`, `(2)`, etc.).
- **Windows toast notifications & diagnostics:**
  - Uses a registered custom AppUserModelID (`FitToSize.App`) so toasts show under **Fit to Size**.
  - Logs runs and errors to `%LOCALAPPDATA%\FitToSize\log.txt`.

---

## Quick Start

### 1. External Runtime Dependencies

Place `ffmpeg.exe` and `ffprobe.exe` next to `fit-to-size.exe` (or ensure both are on your `PATH`).

- **Optional PDF support:** Install Ghostscript (`gswin64c.exe` / `gswin32c.exe` / `gs.exe`) on `PATH` or next to `fit-to-size.exe` for native PDF shrinking (otherwise `.pdf` falls back to `.zip`).
- **Redistribution note:** If you bundle `ffmpeg.exe`/`ffprobe.exe` alongside `fit-to-size.exe` in a release archive, check the license of the FFmpeg build you distribute (GPL builds with `libx264` carry GPL obligations).

### 2. Install the Explorer Context Menu

```powershell
# Default presets: 2 MB, 10 MB, 25 MB (+ Custom size and Custom size + replace)
.\target\release\fit-to-size.exe --install

# Or customize the preset sizes (1..=4096 MB)
.\target\release\fit-to-size.exe --install --presets 5,15,50
```

On **Windows 11**, right-click a supported file and select **Show more options** → **Compress to...**.

To remove the context menu and AUMID registration (keeping `%LOCALAPPDATA%\FitToSize\log.txt` intact):

```powershell
.\target\release\fit-to-size.exe --uninstall

# Or also delete %LOCALAPPDATA%\FitToSize\log.txt:
.\target\release\fit-to-size.exe --uninstall --purge-logs
```

---

## CLI Usage

```text
fit-to-size.exe [OPTIONS] <--install|--uninstall|--file <PATH>>

Options:
      --install          Add the Explorer context menu (current user, no admin needed)
      --presets <MB>     Comma-separated preset limits in MB for --install (default: 2,10,25)
      --uninstall        Remove the Explorer context menu and toast AppUserModelID
      --purge-logs       Also remove %LOCALAPPDATA%\FitToSize\log.txt when uninstalling
      --file <PATH>      File to compress
      --target-mb <MB>   Size limit in MB, 1..=4096 (prompts if omitted)
      --replace          Move the original file to the Recycle Bin after successful compression
      --mode <MODE>      Compression mode: `smart` (default: skip if under limit, stream-copy when eligible) or `reencode`
  -h, --help             Print help
  -V, --version          Print version
```

Examples:

```powershell
# Compress a video under 10 MB
fit-to-size.exe --file "C:\Videos\clip.mov" --target-mb 10

# Prompt for a custom target size and send the original to the Recycle Bin on success
fit-to-size.exe --file "C:\Pictures\photo.png" --replace
```

---

## Building from Source

### Prerequisites

- Rust toolchain (`x86_64-pc-windows-gnu` with MinGW-w64 such as WinLibs, or `x86_64-pc-windows-msvc` with Visual Studio Build Tools)
- `ffmpeg.exe` and `ffprobe.exe` (runtime requirement for video/audio/HEIC/AVIF)

### Build & Test

```powershell
cargo test
cargo build --release
```

The compiled binary is written to `target\release\fit-to-size.exe`.

> **Note:** Release builds use `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` so Explorer launches don't flash a console window. Check `%LOCALAPPDATA%\FitToSize\log.txt` if you want to inspect detailed logs.

---

## Project Layout

```text
fit-to-size/
├─ .github/
│  ├─ RELEASE_TEMPLATE.md
│  └─ workflows/ci.yml
├─ .gitignore
├─ Cargo.toml
├─ Cargo.lock
├─ LICENSE
├─ README.md
├─ HOW_IT_WORKS.md
├─ src/
│  ├─ main.rs              # CLI parsing, custom-size prompt, orchestration
│  ├─ registry.rs          # Explorer HKCU context menu & AUMID registration
│  ├─ notify.rs            # Windows toast notifications
│  ├─ queue.rs             # Named-mutex single-instance job queue
│  ├─ log.rs               # Rotating file logger (%LOCALAPPDATA%\FitToSize\log.txt)
│  └─ compressor/
│     ├─ mod.rs            # File detection, budget math, output naming, process helpers
│     ├─ image.rs          # JPEG quality binary search, PNG downscaling, EXIF rotation
│     ├─ video.rs          # Bitrate planner, stream-copy, HW/x264 encode, audio, progress
│     └─ extra.rs          # HEIC/AVIF decode, Ghostscript PDF, ZIP writer, Recycle Bin, prompt
└─ tests/
   └─ e2e.rs               # End-to-end CLI tests (images, EXIF, video, GIF, ZIP, error cases)
```

For a deep dive into the compression algorithms and Windows integration details, see [HOW_IT_WORKS.md](HOW_IT_WORKS.md).

## License

Licensed under the [MIT License](LICENSE).
