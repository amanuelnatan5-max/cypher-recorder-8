//! FFmpeg-driven recorder. Each recording is a series of crash-safe MKV segments
//! (one per start/resume). Pause = finish the current segment cleanly; Resume = start a new
//! one; Stop = finish and losslessly merge all segments into one MP4 (stream copy).

use crate::audio::AudioEngine;
use crate::settings::Settings;
use crate::util::hide_window;
use std::fs::{self, File};
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Recording,
    Paused,
}

pub struct Recorder {
    phase: Phase,
    child: Option<Child>,
    segments: Vec<PathBuf>,
    session_dir: PathBuf,
    final_path: PathBuf,
    accumulated: Duration,
    seg_started: Option<Instant>,
    snapshot: Settings,
    locked_cpu: Option<bool>, // Some(true) = x264, Some(false) = Quick Sync
    encoder: String,
}

fn tail(p: &Path, n: usize) -> String {
    let t = fs::read(p)
        .map(|b| String::from_utf8_lossy(&b).to_string())
        .unwrap_or_default();
    let lines: Vec<&str> = t.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn add(a: &mut Vec<String>, xs: &[&str]) {
    for x in xs {
        a.push((*x).to_string());
    }
}

fn spawn_capture(
    ffmpeg: &Path,
    s: &Settings,
    cpu: bool,
    seg: &Path,
    log: &Path,
    audio: &AudioEngine,
) -> Result<Child, String> {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        l.local_addr().map_err(|e| e.to_string())?.port()
    };
    let (kbps, crf, preset) = match s.quality.as_str() {
        "low" => (3000u32, "30", "ultrafast"),
        "high" => (12000u32, "22", "veryfast"),
        _ => (6000u32, "26", "superfast"),
    };

    let mut a: Vec<String> = Vec::new();
    add(&mut a, &["-hide_banner", "-loglevel", "warning", "-y"]);
    // video: whole desktop
    add(&mut a, &["-f", "gdigrab", "-framerate", "30", "-draw_mouse"]);
    add(&mut a, &[if s.show_cursor { "1" } else { "0" }]);
    add(&mut a, &["-rtbufsize", "150M", "-i", "desktop"]);
    // audio: raw PCM from the app's mixer over local TCP
    add(&mut a, &["-thread_queue_size", "1024", "-use_wallclock_as_timestamps", "1"]);
    add(&mut a, &["-f", "s16le", "-ar", "48000", "-ac", "2", "-i"]);
    a.push(format!("tcp://127.0.0.1:{}?listen=1", port));
    add(&mut a, &["-map", "0:v:0", "-map", "1:a:0"]);
    // upscale to 1080p
    if cpu {
        add(&mut a, &["-vf", "scale=1920:1080:flags=bilinear,format=yuv420p"]);
    } else {
        add(&mut a, &["-vf", "scale=1920:1080:flags=bilinear,format=nv12"]);
    }
    add(&mut a, &["-fps_mode:v", "cfr", "-r:v", "30", "-g", "60"]);
    if cpu {
        add(&mut a, &["-c:v", "libx264", "-preset", preset, "-crf", crf]);
    } else {
        add(&mut a, &["-c:v", "h264_qsv", "-preset", "veryfast", "-b:v"]);
        a.push(format!("{}k", kbps));
        add(&mut a, &["-maxrate"]);
        a.push(format!("{}k", kbps * 3 / 2));
        add(&mut a, &["-bufsize"]);
        a.push(format!("{}k", kbps * 2));
    }
    add(&mut a, &["-af", "aresample=async=1", "-c:a", "aac", "-b:a", "160k"]);
    a.push(seg.to_string_lossy().to_string());

    let logf = File::create(log).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(ffmpeg);
    cmd.args(&a)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(logf));
    hide_window(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Cannot start ffmpeg ({}): {}", ffmpeg.display(), e))?;

    // connect the audio feed (ffmpeg listens on the port)
    let addr: SocketAddr = format!("127.0.0.1:{}", port)
        .parse()
        .map_err(|_| "bad address".to_string())?;
    let mut sock: Option<TcpStream> = None;
    for _ in 0..60 {
        if let Ok(Some(_)) = child.try_wait() {
            return Err(format!(
                "ffmpeg exited before the audio link was established.\n{}",
                tail(log, 12)
            ));
        }
        if let Ok(s) = TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
            sock = Some(s);
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let sock = match sock {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Timed out connecting the audio feed to ffmpeg.".into());
        }
    };
    let _ = sock.set_nodelay(true);
    let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));
    audio.set_sink(Some(sock));
    Ok(child)
}

fn merge(ffmpeg: &Path, segs: &[PathBuf], dir: &Path, out: &Path) -> Result<(), String> {
    let list = dir.join("list.txt");
    let mut txt = String::new();
    for s in segs {
        let p = s.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
        txt.push_str(&format!("file '{}'\n", p));
    }
    fs::write(&list, txt).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list)
        .args(["-c", "copy", "-movflags", "+faststart"])
        .arg(out);
    hide_window(&mut cmd);
    let o = cmd
        .output()
        .map_err(|e| format!("Cannot run ffmpeg for merging: {}", e))?;
    if !o.status.success() {
        return Err(format!("Merge failed: {}", String::from_utf8_lossy(&o.stderr)));
    }
    if fs::metadata(out).map(|m| m.len() < 2048).unwrap_or(true) {
        return Err("Merged file is empty".into());
    }
    Ok(())
}

impl Recorder {
    pub fn new() -> Self {
        Recorder {
            phase: Phase::Idle,
            child: None,
            segments: Vec::new(),
            session_dir: PathBuf::new(),
            final_path: PathBuf::new(),
            accumulated: Duration::ZERO,
            seg_started: None,
            snapshot: Settings::default(),
            locked_cpu: None,
            encoder: String::new(),
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn encoder(&self) -> &str {
        &self.encoder
    }

    pub fn elapsed(&self) -> Duration {
        self.accumulated + self.seg_started.map(|t| t.elapsed()).unwrap_or(Duration::ZERO)
    }

    pub fn child_exited(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(Some(_))),
            None => false,
        }
    }

    pub fn start(
        &mut self,
        ffmpeg: &Path,
        s: &Settings,
        audio: &AudioEngine,
        qsv_ok: bool,
    ) -> Result<(), String> {
        if self.phase != Phase::Idle {
            return Err("A recording is already in progress".into());
        }
        let dir = PathBuf::from(&s.output_dir);
        fs::create_dir_all(&dir).map_err(|e| format!("Cannot create the recording folder: {}", e))?;
        let ts = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
        self.session_dir = dir.join(format!(".cypher-tmp-{}", ts));
        fs::create_dir_all(&self.session_dir).map_err(|e| e.to_string())?;
        self.final_path = dir.join(format!("Cypher_{}.mp4", ts));
        self.segments.clear();
        self.accumulated = Duration::ZERO;
        self.seg_started = None;
        self.snapshot = s.clone();
        self.locked_cpu = None;
        match self.start_segment(ffmpeg, audio, qsv_ok) {
            Ok(()) => {
                self.phase = Phase::Recording;
                Ok(())
            }
            Err(e) => {
                let _ = fs::remove_dir_all(&self.session_dir);
                Err(e)
            }
        }
    }

    fn start_segment(&mut self, ffmpeg: &Path, audio: &AudioEngine, qsv_ok: bool) -> Result<(), String> {
        let idx = self.segments.len() + 1;
        let seg = self.session_dir.join(format!("seg{:03}.mkv", idx));
        let log = self.session_dir.join(format!("ffmpeg-seg{:03}.log", idx));
        // true = CPU (x264), false = Quick Sync
        let attempts: Vec<bool> = match self.locked_cpu {
            Some(cpu) => vec![cpu],
            None => match self.snapshot.encoder.as_str() {
                "cpu" => vec![true],
                "qsv" => vec![false, true],
                _ => {
                    if qsv_ok {
                        vec![false, true]
                    } else {
                        vec![true]
                    }
                }
            },
        };
        let mut last_err = String::from("Unknown error");
        for cpu in attempts {
            let _ = fs::remove_file(&seg);
            let s = self.snapshot.clone();
            match spawn_capture(ffmpeg, &s, cpu, &seg, &log, audio) {
                Ok(child) => {
                    self.child = Some(child);
                    thread::sleep(Duration::from_millis(2000));
                    if self.child_exited() {
                        last_err = format!(
                            "ffmpeg stopped during startup ({}).\n{}",
                            if cpu { "CPU x264" } else { "Intel Quick Sync" },
                            tail(&log, 12)
                        );
                        self.child = None;
                        audio.set_sink(None);
                        continue;
                    }
                    self.locked_cpu = Some(cpu);
                    self.encoder = if cpu {
                        "CPU (x264)".into()
                    } else {
                        "Intel Quick Sync (H.264)".into()
                    };
                    self.segments.push(seg);
                    self.seg_started = Some(Instant::now());
                    return Ok(());
                }
                Err(e) => {
                    last_err = e;
                    audio.set_sink(None);
                }
            }
        }
        Err(last_err)
    }

    /// Ask ffmpeg to finish the segment cleanly ("q"), kill only as a last resort.
    fn end_segment(&mut self, audio: &AudioEngine) {
        if let Some(mut child) = self.child.take() {
            let mut stdin = child.stdin.take();
            if let Some(si) = stdin.as_mut() {
                let _ = si.write_all(b"q");
                let _ = si.flush();
            }
            audio.set_sink(None);
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        if Instant::now() > deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(_) => break,
                }
            }
            drop(stdin);
        }
        if let Some(t) = self.seg_started.take() {
            self.accumulated += t.elapsed();
        }
    }

    pub fn pause(&mut self, audio: &AudioEngine) -> Result<(), String> {
        if self.phase != Phase::Recording {
            return Err("Not recording".into());
        }
        self.end_segment(audio);
        self.phase = Phase::Paused;
        Ok(())
    }

    pub fn resume(&mut self, ffmpeg: &Path, audio: &AudioEngine, qsv_ok: bool) -> Result<(), String> {
        if self.phase != Phase::Paused {
            return Err("Not paused".into());
        }
        self.start_segment(ffmpeg, audio, qsv_ok)?;
        self.phase = Phase::Recording;
        Ok(())
    }

    pub fn stop(&mut self, ffmpeg: &Path, audio: &AudioEngine) -> Result<PathBuf, String> {
        if self.phase == Phase::Idle {
            return Err("Not recording".into());
        }
        self.end_segment(audio);
        self.phase = Phase::Idle;

        let segs: Vec<PathBuf> = self
            .segments
            .iter()
            .filter(|p| fs::metadata(p).map(|m| m.len() > 2048).unwrap_or(false))
            .cloned()
            .collect();
        if segs.is_empty() {
            let msg = format!(
                "No video data was captured. Details are in {}",
                self.session_dir.display()
            );
            return Err(msg);
        }
        let merged = self.session_dir.join("final.mp4");
        if let Err(e) = merge(ffmpeg, &segs, &self.session_dir, &merged) {
            return Err(format!(
                "{}\nYour raw segments were kept in: {}",
                e,
                self.session_dir.display()
            ));
        }
        if fs::rename(&merged, &self.final_path).is_err() {
            fs::copy(&merged, &self.final_path).map_err(|e| e.to_string())?;
        }
        let _ = fs::remove_dir_all(&self.session_dir);
        Ok(self.final_path.clone())
    }
}
