//! Audio engine: captures the microphone and system audio (WASAPI loopback via cpal),
//! mixes both into one 48 kHz stereo s16le stream and sends it to FFmpeg over a local
//! TCP socket. It also produces level meters and connection/"is it really capturing" status.

use crate::util::lk;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use serde::Serialize;
use std::collections::VecDeque;
use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const RATE: u32 = 48_000;
const TICK_FRAMES: usize = 960; // 20 ms
const SIGNAL_THRESHOLD: f32 = 0.001; // about -60 dBFS
const SILENT_AFTER_MS: u64 = 8_000;
const STALL_AFTER_MS: u64 = 2_000;

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
}

struct Source {
    queue: Mutex<VecDeque<f32>>, // interleaved stereo, 48 kHz
    peak: std::sync::atomic::AtomicU32,
    last_data: AtomicU64,
    last_signal: AtomicU64,
    opened: AtomicU64,
    connected: AtomicBool,
    error: AtomicBool,
    primed: AtomicBool,
    device: Mutex<String>,
    detail: Mutex<String>,
}

impl Source {
    fn new() -> Self {
        Source {
            queue: Mutex::new(VecDeque::with_capacity(RATE as usize * 2)),
            peak: AtomicU32::new(0),
            last_data: AtomicU64::new(0),
            last_signal: AtomicU64::new(0),
            opened: AtomicU64::new(0),
            connected: AtomicBool::new(false),
            error: AtomicBool::new(false),
            primed: AtomicBool::new(false),
            device: Mutex::new(String::new()),
            detail: Mutex::new(String::new()),
        }
    }
    fn reset(&self, now: u64) {
        lk(&self.queue).clear();
        self.peak.store(0, Relaxed);
        self.last_data.store(0, Relaxed);
        self.last_signal.store(now, Relaxed);
        self.opened.store(now, Relaxed);
        self.error.store(false, Relaxed);
        self.primed.store(false, Relaxed);
    }
}

struct Shared {
    epoch: Instant,
    mic: Source,
    sys: Source,
    sink: Mutex<Option<TcpStream>>,
    mic_gain: AtomicU32,
    sys_gain: AtomicU32,
    mic_on: AtomicBool,
    sys_on: AtomicBool,
}

impl Shared {
    fn now(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64 + 1
    }
}

enum Cmd {
    SetMic(String),
}

#[derive(Serialize, Clone, Default)]
pub struct AudioStatus {
    pub mic_level: f32,
    pub sys_level: f32,
    pub mic_status: String,
    pub mic_detail: String,
    pub mic_device: String,
    pub sys_status: String,
    pub sys_device: String,
}

pub struct AudioEngine {
    shared: Arc<Shared>,
    tx: Mutex<Sender<Cmd>>,
}

impl AudioEngine {
    pub fn start(mic_device: &str) -> Self {
        let shared = Arc::new(Shared {
            epoch: Instant::now(),
            mic: Source::new(),
            sys: Source::new(),
            sink: Mutex::new(None),
            mic_gain: AtomicU32::new(1.0f32.to_bits()),
            sys_gain: AtomicU32::new(1.0f32.to_bits()),
            mic_on: AtomicBool::new(true),
            sys_on: AtomicBool::new(true),
        });
        let (tx, rx) = mpsc::channel();
        let _ = tx.send(Cmd::SetMic(mic_device.to_string()));
        let s1 = shared.clone();
        let _ = thread::Builder::new()
            .name("audio-devices".into())
            .spawn(move || manager(s1, rx));
        let s2 = shared.clone();
        let _ = thread::Builder::new()
            .name("audio-mixer".into())
            .spawn(move || mixer(s2));
        AudioEngine { shared, tx: Mutex::new(tx) }
    }

    pub fn set_mic(&self, name: &str) {
        let _ = lk(&self.tx).send(Cmd::SetMic(name.to_string()));
    }

    pub fn set_gains(&self, mic_on: bool, mic_gain: f32, sys_on: bool, sys_gain: f32) {
        self.shared.mic_on.store(mic_on, Relaxed);
        self.shared.sys_on.store(sys_on, Relaxed);
        self.shared.mic_gain.store(mic_gain.clamp(0.0, 3.0).to_bits(), Relaxed);
        self.shared.sys_gain.store(sys_gain.clamp(0.0, 3.0).to_bits(), Relaxed);
    }

    /// Set (or clear) the socket that receives the mixed PCM stream.
    pub fn set_sink(&self, s: Option<TcpStream>) {
        *lk(&self.shared.sink) = s;
    }

    /// Snapshot of levels and statuses. Call from ONE place only (it resets peak counters).
    pub fn status(&self) -> AudioStatus {
        let sh = &self.shared;
        let now = sh.now();
        let mic = &sh.mic;
        let sys = &sh.sys;
        let mic_level = meter(mic.peak.swap(0, Relaxed));
        let sys_level = meter(sys.peak.swap(0, Relaxed));

        let (mic_status, mic_detail): (&str, String) = if !mic.connected.load(Relaxed) {
            let d = lk(&mic.detail).clone();
            (
                "disconnected",
                if d.is_empty() { "No microphone connected".to_string() } else { d },
            )
        } else {
            let last = mic.last_data.load(Relaxed);
            let opened = mic.opened.load(Relaxed);
            if last == 0 {
                if now.saturating_sub(opened) > 3_000 {
                    ("stalled", "The device is open but sends no audio data".to_string())
                } else {
                    ("waiting", "Starting...".to_string())
                }
            } else if now.saturating_sub(last) > STALL_AFTER_MS {
                ("stalled", "The microphone stopped delivering audio".to_string())
            } else if now.saturating_sub(mic.last_signal.load(Relaxed)) > SILENT_AFTER_MS {
                ("silent", "Data is arriving but there is no sound (muted or dead signal)".to_string())
            } else {
                ("capturing", "Receiving audio".to_string())
            }
        };

        let sys_status = if !sys.connected.load(Relaxed) {
            "disconnected"
        } else if sys.last_data.load(Relaxed) != 0
            && now.saturating_sub(sys.last_signal.load(Relaxed)) < 1_500
        {
            "playing"
        } else {
            "idle"
        };

        AudioStatus {
            mic_level,
            sys_level,
            mic_status: mic_status.to_string(),
            mic_detail,
            mic_device: lk(&mic.device).clone(),
            sys_status: sys_status.to_string(),
            sys_device: lk(&sys.device).clone(),
        }
    }
}

fn meter(p: u32) -> f32 {
    let a = p as f32 / 10_000.0;
    if a <= 0.00001 {
        0.0
    } else {
        ((20.0 * a.log10() + 60.0) / 60.0).clamp(0.0, 1.0)
    }
}

/// List capture devices (runs on a scratch thread so COM state never conflicts with the UI thread).
pub fn list_mics() -> Vec<String> {
    thread::spawn(|| {
        let host = cpal::default_host();
        host.input_devices()
            .map(|it| it.filter_map(|d| d.name().ok()).collect::<Vec<String>>())
            .unwrap_or_default()
    })
    .join()
    .unwrap_or_default()
}

// ---------------------------------------------------------------- resampler

struct Resampler {
    ratio: f64, // input rate / output rate
    pos: f64,
    prev: [f32; 2],
}

impl Resampler {
    fn new(ratio: f64) -> Self {
        Resampler { ratio, pos: 0.0, prev: [0.0, 0.0] }
    }

    fn process(&mut self, inp: &[[f32; 2]], out: &mut Vec<f32>) {
        let n = inp.len();
        if n == 0 {
            return;
        }
        if (self.ratio - 1.0).abs() < 1e-9 {
            for f in inp {
                out.push(f[0]);
                out.push(f[1]);
            }
            return;
        }
        while self.pos < n as f64 {
            let i = self.pos.floor() as isize;
            let b_idx = i + 1;
            if b_idx >= n as isize {
                break;
            }
            let frac = (self.pos - i as f64) as f32;
            let a = if i < 0 { self.prev } else { inp[i as usize] };
            let b = inp[b_idx as usize];
            out.push(a[0] + (b[0] - a[0]) * frac);
            out.push(a[1] + (b[1] - a[1]) * frac);
            self.pos += self.ratio;
        }
        self.pos -= n as f64;
        self.prev = inp[n - 1];
    }
}

// ---------------------------------------------------------------- streams

fn build_stream<T>(
    dev: &cpal::Device,
    cfg: &StreamConfig,
    sh: Arc<Shared>,
    is_mic: bool,
) -> Result<Stream, String>
where
    T: SizedSample + Send + 'static,
    f32: cpal::FromSample<T>,
{
    let ch = cfg.channels.max(1) as usize;
    let ratio = cfg.sample_rate.0 as f64 / RATE as f64;
    let mut rs = Resampler::new(ratio);
    let mut frames: Vec<[f32; 2]> = Vec::with_capacity(4096);
    let mut out: Vec<f32> = Vec::with_capacity(8192);
    let sh_cb = sh.clone();
    let sh_err = sh;

    dev.build_input_stream(
        cfg,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            let src = if is_mic { &sh_cb.mic } else { &sh_cb.sys };
            frames.clear();
            for f in data.chunks_exact(ch) {
                let l: f32 = <f32 as Sample>::from_sample(f[0]);
                let r: f32 = if ch > 1 { <f32 as Sample>::from_sample(f[1]) } else { l };
                frames.push([l, r]);
            }
            if frames.is_empty() {
                return;
            }
            out.clear();
            rs.process(&frames, &mut out);
            let mut peak = 0f32;
            for v in out.iter() {
                let a = v.abs();
                if a > peak {
                    peak = a;
                }
            }
            let now = sh_cb.now();
            src.last_data.store(now, Relaxed);
            if peak > SIGNAL_THRESHOLD {
                src.last_signal.store(now, Relaxed);
            }
            src.peak.fetch_max((peak.min(4.0) * 10_000.0) as u32, Relaxed);
            let mut q = lk(&src.queue);
            q.extend(out.iter().copied());
            let cap = RATE as usize * 2; // 1 s of stereo samples
            let over = q.len().saturating_sub(cap);
            if over > 0 {
                q.drain(..over);
            }
        },
        move |err| {
            let src = if is_mic { &sh_err.mic } else { &sh_err.sys };
            src.error.store(true, Relaxed);
            *lk(&src.detail) = format!("Audio device error: {}", err);
        },
        None,
    )
    .map_err(|e| e.to_string())
}

fn build(
    dev: &cpal::Device,
    fmt: SampleFormat,
    cfg: &StreamConfig,
    sh: Arc<Shared>,
    is_mic: bool,
) -> Result<Stream, String> {
    match fmt {
        SampleFormat::F32 => build_stream::<f32>(dev, cfg, sh, is_mic),
        SampleFormat::I16 => build_stream::<i16>(dev, cfg, sh, is_mic),
        SampleFormat::U16 => build_stream::<u16>(dev, cfg, sh, is_mic),
        SampleFormat::I32 => build_stream::<i32>(dev, cfg, sh, is_mic),
        other => Err(format!("Unsupported sample format: {:?}", other)),
    }
}

fn open_mic(host: &cpal::Host, name: &str, sh: &Arc<Shared>) -> Result<Stream, String> {
    let dev = if name.is_empty() {
        host.default_input_device().ok_or("No microphone found")?
    } else {
        host.input_devices()
            .map_err(|e| e.to_string())?
            .find(|d| d.name().map(|n| n == name).unwrap_or(false))
            .ok_or_else(|| format!("Microphone \"{}\" is not connected", name))?
    };
    let cfg = dev.default_input_config().map_err(|e| e.to_string())?;
    let dev_name = dev.name().unwrap_or_default();
    sh.mic.reset(sh.now());
    let stream = build(&dev, cfg.sample_format(), &cfg.config(), sh.clone(), true)?;
    stream.play().map_err(|e| e.to_string())?;
    *lk(&sh.mic.device) = dev_name;
    lk(&sh.mic.detail).clear();
    sh.mic.connected.store(true, Relaxed);
    Ok(stream)
}

/// System audio = WASAPI loopback of the default output device.
fn open_sys(host: &cpal::Host, sh: &Arc<Shared>) -> Result<(Stream, String), String> {
    let dev = host.default_output_device().ok_or("No audio output device found")?;
    let cfg = dev.default_output_config().map_err(|e| e.to_string())?;
    let dev_name = dev.name().unwrap_or_default();
    sh.sys.reset(sh.now());
    // On WASAPI, building an *input* stream on an output device enables loopback capture.
    let stream = build(&dev, cfg.sample_format(), &cfg.config(), sh.clone(), false)?;
    stream.play().map_err(|e| e.to_string())?;
    *lk(&sh.sys.device) = dev_name.clone();
    lk(&sh.sys.detail).clear();
    sh.sys.connected.store(true, Relaxed);
    Ok((stream, dev_name))
}

/// Owns the cpal streams (they are not Send), reconnects after unplug / device changes.
fn manager(sh: Arc<Shared>, rx: Receiver<Cmd>) {
    let host = cpal::default_host();
    let mut mic_stream: Option<Stream> = None;
    let mut sys_stream: Option<Stream> = None;
    let mut mic_name = String::new();
    let mut sys_dev_name = String::new();
    let mut next_mic = Instant::now();
    let mut next_sys = Instant::now();

    loop {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Cmd::SetMic(n)) => {
                mic_name = n;
                mic_stream = None;
                sh.mic.connected.store(false, Relaxed);
                next_mic = Instant::now();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // microphone
        if mic_stream.is_some() && sh.mic.error.load(Relaxed) {
            mic_stream = None;
            sh.mic.connected.store(false, Relaxed);
            next_mic = Instant::now() + Duration::from_millis(500);
        }
        if mic_stream.is_none() && Instant::now() >= next_mic {
            match open_mic(&host, &mic_name, &sh) {
                Ok(s) => mic_stream = Some(s),
                Err(e) => {
                    sh.mic.connected.store(false, Relaxed);
                    *lk(&sh.mic.detail) = e;
                }
            }
            next_mic = Instant::now() + Duration::from_secs(2);
        }

        // system audio (follows the default output device)
        let current_out = host
            .default_output_device()
            .and_then(|d| d.name().ok())
            .unwrap_or_default();
        if sys_stream.is_some() && (sh.sys.error.load(Relaxed) || current_out != sys_dev_name) {
            sys_stream = None;
            sh.sys.connected.store(false, Relaxed);
            next_sys = Instant::now();
        }
        if sys_stream.is_none() && Instant::now() >= next_sys {
            match open_sys(&host, &sh) {
                Ok((s, n)) => {
                    sys_stream = Some(s);
                    sys_dev_name = n;
                }
                Err(e) => {
                    sh.sys.connected.store(false, Relaxed);
                    *lk(&sh.sys.detail) = e;
                }
            }
            next_sys = Instant::now() + Duration::from_secs(2);
        }
    }
}

// ---------------------------------------------------------------- mixer

fn pull(src: &Source, need: usize, buf: &mut [f32]) {
    let mut q = lk(&src.queue);
    if q.len() > need * 5 {
        let drop = q.len() - need * 3;
        q.drain(..drop); // keep latency bounded
    }
    if !src.primed.load(Relaxed) {
        if q.len() >= need * 2 {
            src.primed.store(true, Relaxed);
        } else {
            return;
        }
    }
    let take = need.min(q.len());
    for (i, v) in q.drain(..take).enumerate() {
        buf[i] = v;
    }
    if take < need {
        src.primed.store(false, Relaxed); // underrun: re-buffer
    }
}

/// Produces one continuous, wall-clock-paced stream (silence if a source is missing),
/// so FFmpeg always sees steady audio and A/V stay in sync.
fn mixer(sh: Arc<Shared>) {
    #[cfg(windows)]
    unsafe {
        timeBeginPeriod(1);
    }
    let need = TICK_FRAMES * 2;
    let mut mic = vec![0f32; need];
    let mut sys = vec![0f32; need];
    let mut bytes = vec![0u8; need * 2];
    let start = Instant::now();
    let mut tick: u64 = 0;
    loop {
        let target = start + Duration::from_millis(tick * 20);
        let now = Instant::now();
        if target > now {
            thread::sleep(target - now);
        } else if now - target > Duration::from_millis(300) {
            tick = now.duration_since(start).as_millis() as u64 / 20;
        }
        tick += 1;

        mic.fill(0.0);
        sys.fill(0.0);
        pull(&sh.mic, need, &mut mic);
        pull(&sh.sys, need, &mut sys);
        let mg = if sh.mic_on.load(Relaxed) { f32::from_bits(sh.mic_gain.load(Relaxed)) } else { 0.0 };
        let sg = if sh.sys_on.load(Relaxed) { f32::from_bits(sh.sys_gain.load(Relaxed)) } else { 0.0 };
        for i in 0..need {
            let v = (mic[i] * mg + sys[i] * sg).clamp(-1.0, 1.0);
            let s = (v * 32767.0) as i16;
            bytes[i * 2..i * 2 + 2].copy_from_slice(&s.to_le_bytes());
        }
        let mut g = lk(&sh.sink);
        let failed = match g.as_mut() {
            Some(sock) => sock.write_all(&bytes).is_err(),
            None => false,
        };
        if failed {
            *g = None;
        }
    }
}
