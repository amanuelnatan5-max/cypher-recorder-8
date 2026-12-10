# Cypher Recorder

Lightweight Windows 10/11 (x64) screen recorder built with Tauri (Rust) and a bundled FFmpeg.

- Whole desktop, upscaled to 1920x1080, 30 FPS, MP4 (H.264)
- Intel Quick Sync (`h264_qsv`) with automatic CPU (`libx264`) fallback
- System audio (WASAPI loopback) plus a selectable microphone, mixed into one AAC track
- Live level meters, microphone connection status, and a warning (banner + beep) if the mic disconnects or stops delivering sound
- Start / stop / pause / resume, timer, screenshot, cursor on/off, custom folder, history
- Global shortcut: **Ctrl + Alt + F9** (start / stop)

## Status: written, NOT yet compiled or tested

This code was written without being able to compile it. Expect the first GitHub Actions run
to possibly fail with a Rust compile error; send the log lines and it can be fixed.
Nothing about screen capture, Quick Sync, system audio, your wireless microphone, pause/resume
or A/V sync has been run on real hardware yet.

## Get the app (no tools needed on your PC)

1. Create a **private** repository on github.com named `cypher-recorder`.
2. Add the files (see "Upload to GitHub" below).
3. Open the **Actions** tab, choose **Build Windows app**, click **Run workflow**.
   (It also runs on every push to `main`.) The first build takes roughly 10-20 minutes.
4. When it shows a green check, open the run and download from **Artifacts**:
   - `Cypher-Recorder-Windows-Installer`: a setup `.exe` (recommended)
   - `Cypher-Recorder-Windows-Portable`: unzip, keep `ffmpeg.exe` next to `Cypher Recorder.exe`
5. Unzip the downloaded artifact and run the setup `.exe`. Windows SmartScreen may warn
   because the app is unsigned: choose **More info > Run anyway**.
   The installer downloads Microsoft WebView2 if it is missing (Windows 10 may need internet once).

Recordings are saved to `Videos\Cypher Recorder` by default.

## Upload to GitHub

1. Unzip `cypher-recorder.zip` on your PC.
2. On your new repository page click **Add file > Upload files** and drag in the **contents** of the
   unzipped folder (`ui`, `src-tauri`, `package.json`, `README.md`, `.gitignore`).
3. The workflow lives in a folder starting with a dot, which some browsers skip. Create it by hand:
   **Add file > Create new file**, type exactly `.github/workflows/build-windows.yml` in the name box
   (typing the slashes creates the folders), paste the contents of the separate `build-windows.yml`
   file, and click **Commit changes**.
4. Check that the repository shows `.github/workflows/build-windows.yml`, then run the workflow.

## How it works

- `ui/` plain HTML/CSS/JS (no Node build step for the UI).
- `src-tauri/src/audio.rs` captures mic + loopback with cpal, resamples to 48 kHz, mixes, and
  feeds raw PCM to FFmpeg over a local TCP socket. Silence is inserted if a source disappears so
  the audio track stays continuous.
- `src-tauri/src/recorder.rs` runs FFmpeg (`gdigrab` video + the PCM feed). Pause finishes the
  current MKV segment; resume starts a new one; stop merges all segments to MP4 with stream copy
  (`-c copy`, fast start). Stopping sends FFmpeg a clean quit, so files are finalized properly.
- Settings are stored in your Windows app-config folder.

## Known limits / things to check first on your PC

- Pause/resume joins can have a tiny audio gap (about 20 ms) at the join.
- If the app is killed or power is lost mid-recording, the raw segments stay in a hidden-style
  `.cypher-tmp-...` folder inside your recordings folder and can be opened with VLC.
- Bluetooth headsets that switch to "hands-free" mode lower audio quality in Windows itself.
- gdigrab at 1080p on an i5-4300U is demanding. If frames drop, set Quality to Low.
- Quick Sync on a 4th-gen (Haswell) CPU should work for H.264, but this is unverified here.
