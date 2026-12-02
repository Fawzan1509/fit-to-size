## Fit to Size vX.Y.Z

### Highlights
- <!-- Summarize key changes or fixes in this release -->

### Installation
1. Download `fit-to-size.exe` from the release assets below.
2. Place `ffmpeg.exe` and `ffprobe.exe` next to `fit-to-size.exe` (or ensure both are on your Windows `PATH`).
   - *Optional:* Install [Ghostscript](https://www.ghostscript.com/) (`gswin64c.exe`) for native PDF shrinking (otherwise `.pdf` files fall back to `.zip`).
3. Run once from PowerShell or Command Prompt to register the Explorer right-click menu (current user only, no admin required):
   ```powershell
   .\fit-to-size.exe --install
   ```
   *(Optional custom presets, e.g. `.\fit-to-size.exe --install --presets 5,15,50`)*
4. On Windows 11, right-click a supported file and select **Show more options** → **Compress to...**.

### Notes
- **Registry & Toasts:** Registers under `HKCU\Software\Classes\*\shell\FitToSize` and `HKCU\Software\Classes\AppUserModelId\FitToSize.App`.
- **Logs:** Diagnostics are written to `%LOCALAPPDATA%\FitToSize\log.txt`.
- **Uninstalling:** Run `.\fit-to-size.exe --uninstall` (add `--purge-logs` to also delete `%LOCALAPPDATA%\FitToSize\log.txt`).
- **SHA-256:**
  ```powershell
  Get-FileHash .\fit-to-size.exe -Algorithm SHA256
  ```
