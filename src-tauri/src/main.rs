#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod recorder;
mod settings;
mod util;

use audio::{AudioEngine, AudioStatus};
use recorder::{Phase, Recorder};
use serde::Serialize;
use settings::Settings;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use util::{hide_window, lk, reveal};

pub struct AppState {
    settings: Mutex<Settings>,
    config_path: PathBuf,
    audio: AudioEngine,
    rec: Mutex<Recorder>,
    qsv: Mutex<Option<bool>>, // None = still checking
    ffmpeg: PathBuf,
    ffmpeg_ok: AtomicBool,
    busy: Mutex<Option<&'static str>>,
    shortcut_ok: AtomicBool,
}

#[derive(Serialize, Clone)]
struct Status {
    phase: &'static str,
    busy_label: String,
    elapsed_ms: Option<u64>,
    encoder: String,
    qsv: Option<bool>,
    ffmpeg_ok: bool,
    shortcut_ok: bool,
    audio: AudioStatus,
}

#[derive(Serialize, Clone)]
struct Toast {
    kind: &'static str,
    msg: String,
}

#[derive(Serialize)]
struct RecItem {
    name: String,
    path: String,
    size: u64,
    modified: i64,
    kind: String,
}

fn find_ffmpeg() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for n in ["ffmpeg.exe", "ffmpeg-x86_64-pc-windows-msvc.exe"] {
                let p = dir.join(n);
                if p.exists() {
                    return p;
                }
            }
        }
    }
    PathBuf::from("ffmpeg")
}

fn begin(st: &AppState, label: &'static str) -> Result<(), String> {
    let mut b = lk(&st.busy);
    if b.is_some() {
        return Err("Please wait - another action is still in progress.".into());
    }
    *b = Some(label);
    Ok(())
}

fn end(st: &AppState) {
    *lk(&st.busy) = None;
}

fn apply_gains(st: &AppState, s: &Settings) {
    st.audio
        .set_gains(s.record_mic, s.mic_gain, s.record_system, s.system_gain);
}

fn do_start(st: &AppState) -> Result<(), String> {
    if lk(&st.qsv).is_some() && !st.ffmpeg_ok.load(Ordering::Relaxed) {
        return Err("FFmpeg was not found next to the application. Reinstall Cypher Recorder.".into());
    }
    begin(st, "Starting...")?;
    let s = lk(&st.settings).clone();
    let qsv = (*lk(&st.qsv)).unwrap_or(false);
    apply_gains(st, &s);
    let r = lk(&st.rec).start(&st.ffmpeg, &s, &st.audio, qsv);
    end(st);
    r
}

fn do_pause(st: &AppState) -> Result<(), String> {
    begin(st, "Pausing...")?;
    let r = lk(&st.rec).pause(&st.audio);
    end(st);
    r
}

fn do_resume(st: &AppState) -> Result<(), String> {
    begin(st, "Resuming...")?;
    let qsv = (*lk(&st.qsv)).unwrap_or(false);
    let r = lk(&st.rec).resume(&st.ffmpeg, &st.audio, qsv);
    end(st);
    r
}

fn do_stop(st: &AppState) -> Result<String, String> {
    begin(st, "Saving...")?;
    let r = lk(&st.rec).stop(&st.ffmpeg, &st.audio);
    end(st);
    r.map(|p| p.to_string_lossy().to_string())
}

fn toggle_recording(app: &AppHandle) {
    let st = app.state::<AppState>();
    let phase = match st.rec.try_lock() {
        Ok(r) => r.phase(),
        Err(_) => return,
    };
    let res = if phase == Phase::Idle {
        do_start(&st).map(|_| "Recording started".to_string())
    } else {
        do_stop(&st).map(|p| format!("Saved: {}", p))
    };
    match res {
        Ok(m) => {
            let _ = app.emit("toast", Toast { kind: "ok", msg: m });
        }
        Err(e) => {
            let _ = app.emit("toast", Toast { kind: "error", msg: e });
        }
    }
    let _ = app.emit("history-changed", ());
}

fn beep() {
    thread::spawn(|| {
        let mut c = Command::new("powershell");
        c.args([
            "-NoProfile",
            "-WindowStyle",
            "Hidden",
            "-Command",
            "[console]::beep(880,350); [console]::beep(660,350)",
        ]);
        hide_window(&mut c);
        let _ = c.status();
    });
}

fn qsv_test(ffmpeg: &PathBuf) -> bool {
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
        "testsrc2=size=1920x1080:rate=30", "-frames:v", "10", "-vf", "format=nv12",
        "-c:v", "h264_qsv", "-f", "null", "-",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    hide_window(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return false,
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return false,
        }
    }
}

fn spawn_status_thread(app: AppHandle) {
    thread::spawn(move || {
        let mut mic_warned = false;
        loop {
            thread::sleep(Duration::from_millis(125));
            let st = app.state::<AppState>();
            let busy = *lk(&st.busy);
            let snap = match st.rec.try_lock() {
                Ok(mut r) => {
                    let crashed = r.phase() == Phase::Recording && r.child_exited();
                    Some((r.phase(), r.elapsed().as_millis() as u64, r.encoder().to_string(), crashed))
                }
                Err(_) => None,
            };

            if matches!(snap, Some((_, _, _, true))) {
                let msg = match do_stop(&st) {
                    Ok(p) => format!("Recording stopped unexpectedly (ffmpeg exited). Saved what was captured: {}", p),
                    Err(e) => format!("Recording failed: {}", e),
                };
                let _ = app.emit("toast", Toast { kind: "error", msg });
                let _ = app.emit("history-changed", ());
                continue;
            }

            let audio = st.audio.status();
            let rec_mic = lk(&st.settings).record_mic;
            let active = matches!(snap, Some((Phase::Recording, _, _, _)));
            let bad = active
                && rec_mic
                && matches!(audio.mic_status.as_str(), "disconnected" | "stalled" | "silent");
            if bad && !mic_warned {
                mic_warned = true;
                let _ = app.emit(
                    "toast",
                    Toast {
                        kind: "error",
                        msg: format!("Microphone is NOT being captured: {}", audio.mic_detail),
                    },
                );
                beep();
            } else if mic_warned && !bad {
                mic_warned = false;
                if active && audio.mic_status == "capturing" {
                    let _ = app.emit(
                        "toast",
                        Toast { kind: "ok", msg: "Microphone audio is being captured again.".into() },
                    );
                }
            }

            let (phase, elapsed, encoder) = match &snap {
                Some((p, e, enc, _)) => (
                    if busy.is_some() {
                        "busy"
                    } else {
                        match p {
                            Phase::Idle => "idle",
                            Phase::Recording => "recording",
                            Phase::Paused => "paused",
                        }
                    },
                    Some(*e),
                    enc.clone(),
                ),
                None => ("busy", None, String::new()),
            };
            let payload = Status {
                phase,
                busy_label: busy.unwrap_or("Working...").to_string(),
                elapsed_ms: elapsed,
                encoder,
                qsv: *lk(&st.qsv),
                ffmpeg_ok: st.ffmpeg_ok.load(Ordering::Relaxed),
                shortcut_ok: st.shortcut_ok.load(Ordering::Relaxed),
                audio,
            };
            let _ = app.emit("status", payload);
        }
    });
}

fn check_path(st: &AppState, path: &str) -> Result<(), String> {
    let dir = fs::canonicalize(&lk(&st.settings).output_dir).map_err(|e| e.to_string())?;
    let p = fs::canonicalize(path).map_err(|e| e.to_string())?;
    if p.starts_with(&dir) && p.is_file() {
        Ok(())
    } else {
        Err("That file is outside the recordings folder.".into())
    }
}

// ------------------------------------------------------------------ commands

#[tauri::command]
fn get_settings(st: State<'_, AppState>) -> Settings {
    lk(&st.settings).clone()
}

#[tauri::command]
fn save_settings(st: State<'_, AppState>, mut settings: Settings) -> Result<(), String> {
    if !["low", "medium", "high"].contains(&settings.quality.as_str()) {
        settings.quality = "medium".into();
    }
    if !["auto", "qsv", "cpu"].contains(&settings.encoder.as_str()) {
        settings.encoder = "auto".into();
    }
    settings.mic_gain = settings.mic_gain.clamp(0.0, 3.0);
    settings.system_gain = settings.system_gain.clamp(0.0, 3.0);
    let mic_changed;
    {
        let mut cur = lk(&st.settings);
        if settings.output_dir.trim().is_empty() {
            settings.output_dir = cur.output_dir.clone();
        }
        mic_changed = cur.mic_device != settings.mic_device;
        *cur = settings.clone();
    }
    apply_gains(&st, &settings);
    if mic_changed {
        st.audio.set_mic(&settings.mic_device);
    }
    settings::save(&st.config_path, &settings)
}

#[tauri::command]
async fn list_mics() -> Vec<String> {
    audio::list_mics()
}

#[tauri::command]
async fn choose_folder(app: AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let picked = app.dialog().file().blocking_pick_folder();
    match picked {
        None => Ok(None),
        Some(p) => {
            let path = p.into_path().map_err(|e| e.to_string())?;
            Ok(Some(path.to_string_lossy().to_string()))
        }
    }
}

#[tauri::command]
async fn start_recording(st: State<'_, AppState>) -> Result<(), String> {
    do_start(&st)
}

#[tauri::command]
async fn pause_recording(st: State<'_, AppState>) -> Result<(), String> {
    do_pause(&st)
}

#[tauri::command]
async fn resume_recording(st: State<'_, AppState>) -> Result<(), String> {
    do_resume(&st)
}

#[tauri::command]
async fn stop_recording(st: State<'_, AppState>) -> Result<String, String> {
    do_stop(&st)
}

#[tauri::command]
async fn take_screenshot(st: State<'_, AppState>) -> Result<String, String> {
    let s = lk(&st.settings).clone();
    fs::create_dir_all(&s.output_dir).map_err(|e| e.to_string())?;
    let ts = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
    let out = PathBuf::from(&s.output_dir).join(format!("Cypher_Screenshot_{}.png", ts));
    let mut cmd = Command::new(&st.ffmpeg);
    cmd.args([
        "-hide_banner", "-loglevel", "error", "-y", "-f", "gdigrab", "-draw_mouse",
        if s.show_cursor { "1" } else { "0" }, "-framerate", "5", "-i", "desktop", "-frames:v", "1",
    ])
    .arg(&out);
    hide_window(&mut cmd);
    let o = cmd.output().map_err(|e| format!("Cannot run ffmpeg: {}", e))?;
    if !o.status.success() || !out.exists() {
        return Err(format!("Screenshot failed: {}", String::from_utf8_lossy(&o.stderr)));
    }
    Ok(out.to_string_lossy().to_string())
}

#[tauri::command]
fn list_recordings(st: State<'_, AppState>) -> Vec<RecItem> {
    let dir = PathBuf::from(&lk(&st.settings).output_dir);
    let mut v = Vec::new();
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            let ext = p
                .extension()
                .and_then(|x| x.to_str())
                .unwrap_or("")
                .to_lowercase();
            let kind = match ext.as_str() {
                "mp4" => "video",
                "png" => "image",
                _ => continue,
            };
            let md = match e.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let modified = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            v.push(RecItem {
                name: e.file_name().to_string_lossy().to_string(),
                path: p.to_string_lossy().to_string(),
                size: md.len(),
                modified,
                kind: kind.to_string(),
            });
        }
    }
    v.sort_by(|a, b| b.modified.cmp(&a.modified));
    v.truncate(200);
    v
}

#[tauri::command]
fn open_path(st: State<'_, AppState>, path: String) -> Result<(), String> {
    check_path(&st, &path)?;
    Command::new("explorer")
        .arg(&path)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn show_in_folder(st: State<'_, AppState>, path: String) -> Result<(), String> {
    check_path(&st, &path)?;
    reveal(&path);
    Ok(())
}

#[tauri::command]
fn delete_recording(st: State<'_, AppState>, path: String) -> Result<(), String> {
    check_path(&st, &path)?;
    fs::remove_file(&path).map_err(|e| e.to_string())
}

#[tauri::command]
fn open_folder(st: State<'_, AppState>) -> Result<(), String> {
    let dir = lk(&st.settings).output_dir.clone();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Command::new("explorer")
        .arg(&dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

// ------------------------------------------------------------------ main

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let cfg_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
            let _ = fs::create_dir_all(&cfg_dir);
            let config_path = cfg_dir.join("settings.json");
            let mut s = settings::load(&config_path);
            if s.output_dir.trim().is_empty() {
                let base = app
                    .path()
                    .video_dir()
                    .unwrap_or_else(|_| PathBuf::from("."));
                s.output_dir = base.join("Cypher Recorder").to_string_lossy().to_string();
            }
            let engine = AudioEngine::start(&s.mic_device);
            engine.set_gains(s.record_mic, s.mic_gain, s.record_system, s.system_gain);
            app.manage(AppState {
                settings: Mutex::new(s),
                config_path,
                audio: engine,
                rec: Mutex::new(Recorder::new()),
                qsv: Mutex::new(None),
                ffmpeg: find_ffmpeg(),
                ffmpeg_ok: AtomicBool::new(false),
                busy: Mutex::new(None),
                shortcut_ok: AtomicBool::new(false),
            });

            // Global shortcut: Ctrl + Alt + F9 toggles start / stop
            {
                use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
                let shortcut = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::F9);
                let handler_sc = shortcut.clone();
                let h2 = app.handle().clone();
                app.handle().plugin(
                    tauri_plugin_global_shortcut::Builder::new()
                        .with_handler(move |_app, sc, event| {
                            if sc == &handler_sc && event.state() == ShortcutState::Pressed {
                                let h = h2.clone();
                                thread::spawn(move || toggle_recording(&h));
                            }
                        })
                        .build(),
                )?;
                let ok = app.global_shortcut().register(shortcut).is_ok();
                app.state::<AppState>().shortcut_ok.store(ok, Ordering::Relaxed);
            }

            // Check FFmpeg and Quick Sync availability in the background
            let h = app.handle().clone();
            thread::spawn(move || {
                let st = h.state::<AppState>();
                let mut c = Command::new(&st.ffmpeg);
                c.arg("-version").stdout(Stdio::null()).stderr(Stdio::null());
                hide_window(&mut c);
                let ok = c.status().map(|s| s.success()).unwrap_or(false);
                st.ffmpeg_ok.store(ok, Ordering::Relaxed);
                let q = ok && qsv_test(&st.ffmpeg);
                *lk(&st.qsv) = Some(q);
            });

            spawn_status_thread(app.handle().clone());
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle().clone();
                let (busy, active) = {
                    let st = app.state::<AppState>();
                    let busy = lk(&st.busy).is_some();
                    let active = match st.rec.try_lock() {
                        Ok(r) => r.phase() != Phase::Idle,
                        Err(_) => true,
                    };
                    (busy, active)
                };
                if busy {
                    api.prevent_close();
                } else if active {
                    api.prevent_close();
                    thread::spawn(move || {
                        {
                            let st = app.state::<AppState>();
                            let _ = do_stop(&st);
                        }
                        app.exit(0);
                    });
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            save_settings,
            list_mics,
            choose_folder,
            start_recording,
            pause_recording,
            resume_recording,
            stop_recording,
            take_screenshot,
            list_recordings,
            open_path,
            show_in_folder,
            delete_recording,
            open_folder,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Cypher Recorder");
}
