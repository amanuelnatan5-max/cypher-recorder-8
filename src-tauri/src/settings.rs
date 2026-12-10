use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub output_dir: String,
    pub quality: String, // low | medium | high
    pub encoder: String, // auto | qsv | cpu
    pub show_cursor: bool,
    pub record_system: bool,
    pub record_mic: bool,
    pub mic_device: String, // "" = Windows default
    pub mic_gain: f32,
    pub system_gain: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            output_dir: String::new(),
            quality: "medium".into(),
            encoder: "auto".into(),
            show_cursor: true,
            record_system: true,
            record_mic: true,
            mic_device: String::new(),
            mic_gain: 1.0,
            system_gain: 1.0,
        }
    }
}

pub fn load(path: &Path) -> Settings {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save(path: &Path, s: &Settings) -> Result<(), String> {
    let t = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    fs::write(path, t).map_err(|e| e.to_string())
}
