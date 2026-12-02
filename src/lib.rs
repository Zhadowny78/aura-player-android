use std::collections::{HashMap, HashSet};
use std::f32::consts::PI;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use eframe::egui::{
    self, Align, Color32, ColorImage, CornerRadius, FontId, Frame, Layout, Margin, Pos2, Rect,
    RichText, ScrollArea, Sense, Stroke, TextureHandle, TextureOptions, Vec2,
};
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::ItemKey;
use oboe::{
    AudioOutputCallback, AudioOutputStreamSafe, AudioStream, AudioStreamAsync, AudioStreamBuilder,
    DataCallbackResult, DefaultStreamValues, Output, PerformanceMode, SharingMode, Stereo,
};
use serde::{Deserialize, Serialize};
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use walkdir::WalkDir;

// ============================================================================
// 0. SOLICITUD NATIVA DE PERMISOS DE AUDIO EN ANDROID (JNI)
// ============================================================================

#[cfg(target_os = "android")]
fn request_android_audio_permissions() {
    use jni::objects::{JObject, JValue};
    use jni::JavaVM;

    let ctx = ndk_context::android_context();
    let vm_ptr = ctx.vm();
    let activity_ptr = ctx.context();
    if vm_ptr.is_null() || activity_ptr.is_null() {
        return;
    }

    let Ok(vm) = (unsafe { JavaVM::from_raw(vm_ptr.cast()) }) else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };

    let activity = unsafe { JObject::from_raw(activity_ptr.cast()) };
    let Ok(string_class) = env.find_class("java/lang/String") else {
        return;
    };
    let Ok(perm_media) = env.new_string("android.permission.READ_MEDIA_AUDIO") else {
        return;
    };
    let Ok(perm_storage) = env.new_string("android.permission.READ_EXTERNAL_STORAGE") else {
        return;
    };

    if let Ok(perm_array) = env.new_object_array(2, string_class, &perm_media) {
        let _ = env.set_object_array_element(&perm_array, 1, &perm_storage);
        let _ = env.call_method(
            &activity,
            "requestPermissions",
            "([Ljava/lang/String;I)V",
            &[JValue::Object(&perm_array), JValue::Int(1001)],
        );
    }
}

#[cfg(not(target_os = "android"))]
fn request_android_audio_permissions() {}

// ============================================================================
// 1. MODELOS DE DATOS E INDEXACIÓN DE BIBLIOTECA
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Track {
    pub id: usize,
    pub path: PathBuf,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub genre: String,
    pub date: String,
    pub bpm: u32,
    pub lyrics: String,
    pub vendor: String,
    pub duration_secs: u64,
    pub sample_rate: u32,
    pub bit_depth: u8,
    pub format_badge: String,
    pub is_liked: bool,
    pub play_count: u32,
    pub accent_color: [u8; 3],
    #[serde(skip)]
    pub cover_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryState {
    pub indexed_folder: Option<PathBuf>,
    pub tracks: Vec<Track>,
    pub recently_played: Vec<usize>,
    pub pinned_items: Vec<String>,
}

impl Default for LibraryState {
    fn default() -> Self {
        Self {
            indexed_folder: None,
            tracks: Vec::new(),
            recently_played: Vec::new(),
            pinned_items: vec!["Canciones fav...".to_string(), "Flow".to_string()],
        }
    }
}

fn generate_album_color(seed: &str) -> [u8; 3] {
    let mut hash: u32 = 2166136261;
    for b in seed.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(16777619);
    }
    let palette = [
        [68, 28, 24],
        [45, 25, 68],
        [22, 48, 66],
        [58, 38, 20],
        [24, 54, 42],
        [62, 24, 44],
    ];
    palette[(hash as usize) % palette.len()]
}

pub fn index_music_folder(folder: &Path) -> Vec<Track> {
    let supported_exts: HashSet<&str> = ["flac", "m4a", "mp3", "wav", "ogg", "aac", "alac"]
        .into_iter()
        .collect();

    let mut tracks = Vec::new();
    let mut current_id = 0;

    for entry in WalkDir::new(folder).follow_links(true).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let ext = match path.extension().and_then(|e| e.to_str()) {
            Some(e) => e.to_lowercase(),
            None => continue,
        };

        if !supported_exts.contains(ext.as_str()) {
            continue;
        }

        let fallback_title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Pista Desconocida")
            .to_string();

        let mut title = fallback_title;
        let mut artist = "Artista Desconocido".to_string();
        let mut album = "Álbum Desconocido".to_string();
        let mut genre = String::new();
        let mut date = String::new();
        let mut bpm: u32 = 0;
        let mut lyrics = String::new();
        let mut vendor = String::new();
        let mut duration_secs = 0;
        let mut sample_rate = 44100;
        let mut bit_depth = 16;
        let mut cover_bytes: Option<Vec<u8>> = None;
        let mut extracted_accent: Option<[u8; 3]> = None;

        if let Ok(tagged_file) = Probe::open(path).and_then(|p| p.read()) {
            let props = tagged_file.properties();
            duration_secs = props.duration().as_secs();
            sample_rate = props.sample_rate().unwrap_or(44100);
            bit_depth = props.bit_depth().unwrap_or(16);

            if let Some(tag) = tagged_file
                .primary_tag()
                .or_else(|| tagged_file.first_tag())
            {
                if let Some(t) = tag.title() {
                    if !t.trim().is_empty() {
                        title = t.to_string();
                    }
                }
                if let Some(a) = tag.artist() {
                    if !a.trim().is_empty() {
                        artist = a.to_string();
                    }
                }
                if let Some(al) = tag.album() {
                    if !al.trim().is_empty() {
                        album = al.to_string();
                    }
                }
                if let Some(g) = tag.genre() {
                    genre = g.to_string();
                }
                if let Some(y) = tag.year() {
                    date = y.to_string();
                }
                if let Some(d_str) = tag.get_string(&ItemKey::RecordingDate) {
                    if !d_str.is_empty() {
                        date = d_str.to_string();
                    }
                }
                if let Some(bpm_str) = tag.get_string(&ItemKey::Bpm) {
                    bpm = bpm_str.trim().parse::<u32>().unwrap_or(0);
                }
                if let Some(lyr) = tag.get_string(&ItemKey::Lyrics) {
                    lyrics = lyr.to_string();
                }
                if let Some(vnd) = tag.get_string(&ItemKey::EncoderSoftware) {
                    vendor = vnd.to_string();
                }

                if let Some(pic) = tag.pictures().first() {
                    let data = pic.data().to_vec();
                    if let Ok(dyn_img) = image::load_from_memory(&data) {
                        let thumb =
                            dyn_img.resize_exact(16, 16, image::imageops::FilterType::Triangle);
                        let rgb = thumb.to_rgb8();
                        let (mut r_sum, mut g_sum, mut b_sum, mut count) = (0u64, 0u64, 0u64, 0u64);
                        for px in rgb.pixels() {
                            r_sum += (px[0] as u64) * 35 / 100;
                            g_sum += (px[1] as u64) * 35 / 100;
                            b_sum += (px[2] as u64) * 35 / 100;
                            count += 1;
                        }
                        if count > 0 {
                            extracted_accent = Some([
                                (r_sum / count).max(18) as u8,
                                (g_sum / count).max(14) as u8,
                                (b_sum / count).max(18) as u8,
                            ]);
                        }
                    }
                    cover_bytes = Some(data);
                }
            }
        }

        let is_lossless = matches!(ext.as_str(), "flac" | "wav" | "alac") || bit_depth >= 24;
        let format_badge = if is_lossless {
            if sample_rate > 48000 {
                format!("Hi-Res Lossless · {}kHz", sample_rate / 1000)
            } else {
                "Lossless".to_string()
            }
        } else {
            ext.to_uppercase()
        };

        let accent_color = extracted_accent
            .unwrap_or_else(|| generate_album_color(&format!("{}-{}", artist, album)));

        tracks.push(Track {
            id: current_id,
            path: path.to_path_buf(),
            title,
            artist,
            album,
            genre,
            date,
            bpm,
            lyrics,
            vendor,
            duration_secs,
            sample_rate,
            bit_depth,
            format_badge,
            is_liked: false,
            play_count: 0,
            accent_color,
            cover_bytes,
        });
        current_id += 1;
    }

    tracks.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    for (idx, t) in tracks.iter_mut().enumerate() {
        t.id = idx;
    }
    tracks
}

// ============================================================================
// 2. MOTOR DSP: ECUALIZADOR PARAMÉTRICO DE 10 BANDAS (FILTROS BIQUAD IIR)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum FilterType {
    LowShelf,
    Peaking,
    HighShelf,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct EqBand {
    pub name: &'static str,
    pub filter_type: FilterType,
    pub freq_hz: f32,
    pub gain_db: f32,
    pub q_factor: f32,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct BiquadCoeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

#[derive(Debug, Clone, Copy, Default)]
struct BiquadState {
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl BiquadCoeffs {
    fn from_band(band: &EqBand, sample_rate: f32) -> Self {
        if !band.enabled || band.gain_db.abs() < 0.05 {
            return Self {
                b0: 1.0,
                b1: 0.0,
                b2: 0.0,
                a1: 0.0,
                a2: 0.0,
            };
        }

        let a = 10.0_f32.powf(band.gain_db / 40.0);
        let w0 = 2.0 * PI * (band.freq_hz.clamp(20.0, sample_rate * 0.45) / sample_rate);
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * band.q_factor.max(0.1));

        let (b0, b1, b2, a0, a1, a2) = match band.filter_type {
            FilterType::Peaking => (
                1.0 + alpha * a,
                -2.0 * cos_w0,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cos_w0,
                1.0 - alpha / a,
            ),
            FilterType::LowShelf => {
                let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
                    a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                    (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
                    (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
                )
            }
            FilterType::HighShelf => {
                let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
                    a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                    (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                    2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
                    (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
                )
            }
        };

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    #[inline(always)]
    fn process(&self, input: f32, state: &mut BiquadState) -> f32 {
        let output = self.b0 * input + self.b1 * state.x1 + self.b2 * state.x2
            - self.a1 * state.y1
            - self.a2 * state.y2;

        state.x2 = state.x1;
        state.x1 = input;
        state.y2 = state.y1;
        state.y1 = output;
        output
    }
}

#[derive(Debug, Clone)]
pub struct ParametricEq {
    pub master_enabled: bool,
    pub preamp_db: f32,
    pub bands: [EqBand; 10],
}

impl Default for ParametricEq {
    fn default() -> Self {
        Self {
            master_enabled: true,
            preamp_db: -1.5,
            bands: [
                EqBand {
                    name: "31 Hz",
                    filter_type: FilterType::LowShelf,
                    freq_hz: 31.5,
                    gain_db: 1.5,
                    q_factor: 0.71,
                    enabled: true,
                },
                EqBand {
                    name: "62 Hz",
                    filter_type: FilterType::Peaking,
                    freq_hz: 62.5,
                    gain_db: 2.0,
                    q_factor: 1.41,
                    enabled: true,
                },
                EqBand {
                    name: "125 Hz",
                    filter_type: FilterType::Peaking,
                    freq_hz: 125.0,
                    gain_db: 0.5,
                    q_factor: 1.41,
                    enabled: true,
                },
                EqBand {
                    name: "250 Hz",
                    filter_type: FilterType::Peaking,
                    freq_hz: 250.0,
                    gain_db: -1.0,
                    q_factor: 1.41,
                    enabled: true,
                },
                EqBand {
                    name: "500 Hz",
                    filter_type: FilterType::Peaking,
                    freq_hz: 500.0,
                    gain_db: 0.0,
                    q_factor: 1.41,
                    enabled: true,
                },
                EqBand {
                    name: "1 kHz",
                    filter_type: FilterType::Peaking,
                    freq_hz: 1000.0,
                    gain_db: 0.5,
                    q_factor: 1.41,
                    enabled: true,
                },
                EqBand {
                    name: "2 kHz",
                    filter_type: FilterType::Peaking,
                    freq_hz: 2000.0,
                    gain_db: 1.5,
                    q_factor: 1.41,
                    enabled: true,
                },
                EqBand {
                    name: "4 kHz",
                    filter_type: FilterType::Peaking,
                    freq_hz: 4000.0,
                    gain_db: 2.0,
                    q_factor: 1.41,
                    enabled: true,
                },
                EqBand {
                    name: "8 kHz",
                    filter_type: FilterType::Peaking,
                    freq_hz: 8000.0,
                    gain_db: 2.5,
                    q_factor: 1.41,
                    enabled: true,
                },
                EqBand {
                    name: "16 kHz",
                    filter_type: FilterType::HighShelf,
                    freq_hz: 16000.0,
                    gain_db: 2.0,
                    q_factor: 0.71,
                    enabled: true,
                },
            ],
        }
    }
}

impl ParametricEq {
    pub fn response_db_at(&self, freq: f32, sample_rate: f32) -> f32 {
        if !self.master_enabled {
            return 0.0;
        }
        let w = 2.0 * PI * (freq / sample_rate);
        let cos_w = w.cos();
        let cos_2w = (2.0 * w).cos();
        let sin_w = w.sin();
        let sin_2w = (2.0 * w).sin();

        let mut total_gain_db = self.preamp_db;
        for band in &self.bands {
            if !band.enabled {
                continue;
            }
            let c = BiquadCoeffs::from_band(band, sample_rate);
            let num_re = c.b0 + c.b1 * cos_w + c.b2 * cos_2w;
            let num_im = -(c.b1 * sin_w + c.b2 * sin_2w);
            let den_re = 1.0 + c.a1 * cos_w + c.a2 * cos_2w;
            let den_im = -(c.a1 * sin_w + c.a2 * sin_2w);

            let num_mag_sq = num_re * num_re + num_im * num_im;
            let den_mag_sq = (den_re * den_re + den_im * den_im).max(1e-12);
            let mag = (num_mag_sq / den_mag_sq).sqrt().max(1e-6);
            total_gain_db += 20.0 * mag.log10();
        }
        total_gain_db
    }
}

// ============================================================================
// 3. MOTOR DE AUDIO NATIVO (SYMPHONIA DECODER + OBOE ANDROID OUTPUT)
// ============================================================================

struct AudioRingBuffer {
    buffer: Vec<f32>,
    read_idx: usize,
    write_idx: usize,
    count: usize,
}

impl AudioRingBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            buffer: vec![0.0; capacity],
            read_idx: 0,
            write_idx: 0,
            count: 0,
        }
    }

    fn clear(&mut self) {
        self.read_idx = 0;
        self.write_idx = 0;
        self.count = 0;
    }

    fn push_samples(&mut self, samples: &[f32]) -> usize {
        let cap = self.buffer.len();
        let mut pushed = 0;
        for &s in samples {
            if self.count >= cap {
                break;
            }
            self.buffer[self.write_idx] = s;
            self.write_idx = (self.write_idx + 1) % cap;
            self.count += 1;
            pushed += 1;
        }
        pushed
    }

    fn pop_samples(&mut self, out: &mut [f32]) -> usize {
        let cap = self.buffer.len();
        let mut popped = 0;
        for slot in out.iter_mut() {
            if self.count == 0 {
                *slot = 0.0;
            } else {
                *slot = self.buffer[self.read_idx];
                self.read_idx = (self.read_idx + 1) % cap;
                self.count -= 1;
                popped += 1;
            }
        }
        popped
    }
}

enum DecoderCommand {
    PlayFile(PathBuf),
    Seek(f32),
    Stop,
}

pub struct AudioEngine {
    pub is_playing: Arc<AtomicBool>,
    pub position_ms: Arc<AtomicU64>,
    pub duration_ms: Arc<AtomicU64>,
    pub eq_params: Arc<Mutex<ParametricEq>>,
    cmd_tx: std::sync::mpsc::Sender<DecoderCommand>,
    _oboe_stream: Option<AudioStreamAsync<Output, OboeCallback>>,
}

struct OboeCallback {
    ring_buffer: Arc<Mutex<AudioRingBuffer>>,
    is_playing: Arc<AtomicBool>,
    eq_params: Arc<Mutex<ParametricEq>>,
    left_states: [BiquadState; 10],
    right_states: [BiquadState; 10],
    sample_rate: f32,
}

impl AudioOutputCallback for OboeCallback {
    type FrameType = (f32, Stereo);

    fn on_audio_ready(
        &mut self,
        _stream: &mut dyn AudioOutputStreamSafe,
        audio_data: &mut [(f32, f32)],
    ) -> DataCallbackResult {
        if !self.is_playing.load(Ordering::Relaxed) {
            for frame in audio_data.iter_mut() {
                *frame = (0.0, 0.0);
            }
            return DataCallbackResult::Continue;
        }

        let mut raw_interleaved = vec![0.0_f32; audio_data.len() * 2];
        if let Ok(mut rb) = self.ring_buffer.lock() {
            rb.pop_samples(&mut raw_interleaved);
        }

        let eq = self.eq_params.lock().map(|g| g.clone()).unwrap_or_default();
        let preamp_linear = if eq.master_enabled {
            10.0_f32.powf(eq.preamp_db / 20.0)
        } else {
            1.0
        };

        let coeffs: [BiquadCoeffs; 10] = [
            BiquadCoeffs::from_band(&eq.bands[0], self.sample_rate),
            BiquadCoeffs::from_band(&eq.bands[1], self.sample_rate),
            BiquadCoeffs::from_band(&eq.bands[2], self.sample_rate),
            BiquadCoeffs::from_band(&eq.bands[3], self.sample_rate),
            BiquadCoeffs::from_band(&eq.bands[4], self.sample_rate),
            BiquadCoeffs::from_band(&eq.bands[5], self.sample_rate),
            BiquadCoeffs::from_band(&eq.bands[6], self.sample_rate),
            BiquadCoeffs::from_band(&eq.bands[7], self.sample_rate),
            BiquadCoeffs::from_band(&eq.bands[8], self.sample_rate),
            BiquadCoeffs::from_band(&eq.bands[9], self.sample_rate),
        ];

        for (i, frame) in audio_data.iter_mut().enumerate() {
            let mut l = raw_interleaved[i * 2];
            let mut r = raw_interleaved[i * 2 + 1];

            if eq.master_enabled {
                l *= preamp_linear;
                r *= preamp_linear;
                for b in 0..10 {
                    l = coeffs[b].process(l, &mut self.left_states[b]);
                    r = coeffs[b].process(r, &mut self.right_states[b]);
                }
                l = l.clamp(-0.99, 0.99);
                r = r.clamp(-0.99, 0.99);
            }

            *frame = (l, r);
        }

        DataCallbackResult::Continue
    }
}

impl AudioEngine {
    pub fn new() -> Self {
        let is_playing = Arc::new(AtomicBool::new(false));
        let position_ms = Arc::new(AtomicU64::new(0));
        let duration_ms = Arc::new(AtomicU64::new(1));
        let eq_params = Arc::new(Mutex::new(ParametricEq::default()));
        let ring_buffer = Arc::new(Mutex::new(AudioRingBuffer::new(48000 * 4)));

        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<DecoderCommand>();

        let target_sample_rate = 48000;
        DefaultStreamValues::set_sample_rate(target_sample_rate);
        DefaultStreamValues::set_frames_per_burst(256);

        let callback = OboeCallback {
            ring_buffer: Arc::clone(&ring_buffer),
            is_playing: Arc::clone(&is_playing),
            eq_params: Arc::clone(&eq_params),
            left_states: [BiquadState::default(); 10],
            right_states: [BiquadState::default(); 10],
            sample_rate: target_sample_rate as f32,
        };

        let oboe_stream = AudioStreamBuilder::default()
            .set_performance_mode(PerformanceMode::LowLatency)
            .set_sharing_mode(SharingMode::Shared)
            .set_format::<f32>()
            .set_channel_count::<Stereo>()
            .set_sample_rate(target_sample_rate)
            .set_callback(callback)
            .open_stream()
            .ok();

        if let Some(ref stream) = oboe_stream {
            let _ = stream.request_start();
        }

        let rb_decoder = Arc::clone(&ring_buffer);
        let playing_decoder = Arc::clone(&is_playing);
        let pos_decoder = Arc::clone(&position_ms);
        let dur_decoder = Arc::clone(&duration_ms);

        thread::spawn(move || {
            let mut current_path: Option<PathBuf> = None;
            let mut seek_fraction: Option<f32> = None;

            loop {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        DecoderCommand::PlayFile(path) => {
                            current_path = Some(path);
                            seek_fraction = None;
                            if let Ok(mut rb) = rb_decoder.lock() {
                                rb.clear();
                            }
                            pos_decoder.store(0, Ordering::Relaxed);
                            playing_decoder.store(true, Ordering::Relaxed);
                        }
                        DecoderCommand::Seek(frac) => {
                            seek_fraction = Some(frac.clamp(0.0, 0.99));
                        }
                        DecoderCommand::Stop => {
                            playing_decoder.store(false, Ordering::Relaxed);
                            current_path = None;
                        }
                    }
                }

                let Some(ref path) = current_path.clone() else {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                };

                let Ok(file) = File::open(path) else {
                    current_path = None;
                    continue;
                };
                let mss = MediaSourceStream::new(Box::new(file), Default::default());
                let mut hint = Hint::new();
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    hint.with_extension(ext);
                }

                let Ok(probed) = symphonia::default::get_probe().format(
                    &hint,
                    mss,
                    &FormatOptions::default(),
                    &MetadataOptions::default(),
                ) else {
                    current_path = None;
                    continue;
                };

                let mut format = probed.format;
                let Some(track) = format
                    .tracks()
                    .iter()
                    .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
                else {
                    current_path = None;
                    continue;
                };

                let track_id = track.id;
                let src_rate = track.codec_params.sample_rate.unwrap_or(44100);
                let total_frames = track.codec_params.n_frames.unwrap_or(0);
                let total_ms = if src_rate > 0 {
                    (total_frames * 1000) / src_rate as u64
                } else {
                    180_000
                };
                dur_decoder.store(total_ms.max(1000), Ordering::Relaxed);

                let Ok(mut decoder) = symphonia::default::get_codecs()
                    .make(&track.codec_params, &DecoderOptions::default())
                else {
                    current_path = None;
                    continue;
                };

                let mut decoded_frames: u64 = 0;
                let mut restart_loop = false;

                loop {
                    if let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            DecoderCommand::PlayFile(new_p) => {
                                current_path = Some(new_p);
                                if let Ok(mut rb) = rb_decoder.lock() {
                                    rb.clear();
                                }
                                restart_loop = true;
                                break;
                            }
                            DecoderCommand::Seek(frac) => {
                                seek_fraction = Some(frac);
                            }
                            DecoderCommand::Stop => {
                                playing_decoder.store(false, Ordering::Relaxed);
                                current_path = None;
                                restart_loop = true;
                                break;
                            }
                        }
                    }

                    if let Some(frac) = seek_fraction.take() {
                        let target_ts = (total_frames as f32 * frac) as u64;
                        let _ = format.seek(
                            symphonia::core::formats::SeekMode::Coarse,
                            symphonia::core::formats::SeekTo::TimeStamp {
                                ts: target_ts,
                                track_id,
                            },
                        );
                        decoded_frames = target_ts;
                        if let Ok(mut rb) = rb_decoder.lock() {
                            rb.clear();
                        }
                    }

                    if !playing_decoder.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }

                    let needs_data = rb_decoder
                        .lock()
                        .map(|rb| rb.count < rb.buffer.len() / 2)
                        .unwrap_or(false);

                    if !needs_data {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }

                    let packet = match format.next_packet() {
                        Ok(pkt) => pkt,
                        Err(SymphoniaError::ResetRequired) => {
                            decoder.reset();
                            continue;
                        }
                        Err(_) => {
                            playing_decoder.store(false, Ordering::Relaxed);
                            current_path = None;
                            break;
                        }
                    };

                    if packet.track_id() != track_id {
                        continue;
                    }

                    if let Ok(decoded) = decoder.decode(&packet) {
                        let frames = decoded.frames() as u64;
                        decoded_frames += frames;
                        if src_rate > 0 {
                            pos_decoder.store(
                                (decoded_frames * 1000) / src_rate as u64,
                                Ordering::Relaxed,
                            );
                        }

                        let interleaved =
                            convert_to_stereo_f32(&decoded, src_rate, target_sample_rate as u32);
                        if let Ok(mut rb) = rb_decoder.lock() {
                            rb.push_samples(&interleaved);
                        }
                    }
                }

                if !restart_loop {
                    current_path = None;
                }
            }
        });

        Self {
            is_playing,
            position_ms,
            duration_ms,
            eq_params,
            cmd_tx,
            _oboe_stream: oboe_stream,
        }
    }

    pub fn play_track(&self, track: &Track) {
        let _ = self.cmd_tx.send(DecoderCommand::PlayFile(track.path.clone()));
    }

    pub fn toggle_play_pause(&self) {
        let current = self.is_playing.load(Ordering::Relaxed);
        self.is_playing.store(!current, Ordering::Relaxed);
    }

    pub fn seek(&self, fraction: f32) {
        let _ = self.cmd_tx.send(DecoderCommand::Seek(fraction));
    }
}

fn convert_to_stereo_f32(buf: &AudioBufferRef, src_rate: u32, dst_rate: u32) -> Vec<f32> {
    let mut left = Vec::new();
    let mut right = Vec::new();

    match buf {
        AudioBufferRef::F32(b) => {
            left.extend_from_slice(b.chan(0));
            if b.spec().channels.count() > 1 {
                right.extend_from_slice(b.chan(1));
            } else {
                right.extend_from_slice(b.chan(0));
            }
        }
        AudioBufferRef::S16(b) => {
            left.extend(b.chan(0).iter().map(|&s| s as f32 / 32768.0));
            if b.spec().channels.count() > 1 {
                right.extend(b.chan(1).iter().map(|&s| s as f32 / 32768.0));
            } else {
                right.extend_from_slice(&left);
            }
        }
        AudioBufferRef::S24(b) => {
            left.extend(b.chan(0).iter().map(|&s| s.inner() as f32 / 8388608.0));
            if b.spec().channels.count() > 1 {
                right.extend(b.chan(1).iter().map(|&s| s.inner() as f32 / 8388608.0));
            } else {
                right.extend_from_slice(&left);
            }
        }
        AudioBufferRef::S32(b) => {
            left.extend(b.chan(0).iter().map(|&s| s as f32 / 2147483648.0));
            if b.spec().channels.count() > 1 {
                right.extend(b.chan(1).iter().map(|&s| s as f32 / 2147483648.0));
            } else {
                right.extend_from_slice(&left);
            }
        }
        _ => {}
    }

    if left.is_empty() {
        return Vec::new();
    }

    if src_rate == dst_rate || src_rate == 0 {
        let mut out = Vec::with_capacity(left.len() * 2);
        for i in 0..left.len() {
            out.push(left[i]);
            out.push(right[i]);
        }
        return out;
    }

    let ratio = src_rate as f64 / dst_rate as f64;
    let out_frames = ((left.len() as f64) / ratio) as usize;
    let mut out = Vec::with_capacity(out_frames * 2);

    for i in 0..out_frames {
        let src_pos = i as f64 * ratio;
        let idx0 = src_pos.floor() as usize;
        let idx1 = (idx0 + 1).min(left.len() - 1);
        let frac = (src_pos - idx0 as f64) as f32;

        let l = left[idx0] * (1.0 - frac) + left[idx1] * frac;
        let r = right[idx0] * (1.0 - frac) + right[idx1] * frac;
        out.push(l);
        out.push(r);
    }

    out
}

// ============================================================================
// 4. INTERFAZ HÍBRIDA: DEEZER HOME / LIBRARY + APPLE MUSIC NOW PLAYING & BARRA
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Inicio,
    Biblioteca,
    Ecualizador,
    Buscar,
}

pub struct AuraMusicApp {
    library: LibraryState,
    audio: AudioEngine,
    active_tab: ActiveTab,
    current_track_idx: Option<usize>,
    now_playing_expanded: bool,
    show_lyrics_overlay: bool,
    search_query: String,
    show_only_liked: bool,
    selected_eq_band: usize,
    status_toast: Option<String>,
    cover_textures: HashMap<usize, TextureHandle>,
    // Estado del explorador de carpetas integrado en Android
    folder_picker_open: bool,
    browser_current_dir: PathBuf,
    custom_path_input: String,
}

impl AuraMusicApp {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        request_android_audio_permissions();
        let mut library = Self::load_saved_library().unwrap_or_default();

        if let Some(ref folder) = library.indexed_folder.clone() {
            if folder.exists() {
                let liked_paths: HashSet<PathBuf> = library
                    .tracks
                    .iter()
                    .filter(|t| t.is_liked)
                    .map(|t| t.path.clone())
                    .collect();

                let mut fresh_tracks = index_music_folder(folder);
                for t in &mut fresh_tracks {
                    if liked_paths.contains(&t.path) {
                        t.is_liked = true;
                    }
                }
                library.tracks = fresh_tracks;
            }
        }

        let current_track_idx = if !library.tracks.is_empty() {
            Some(0)
        } else {
            None
        };

        let start_dir = if Path::new("/storage/emulated/0").exists() {
            PathBuf::from("/storage/emulated/0")
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
        };

        Self {
            library,
            audio: AudioEngine::new(),
            active_tab: ActiveTab::Inicio,
            current_track_idx,
            now_playing_expanded: false,
            show_lyrics_overlay: false,
            search_query: String::new(),
            show_only_liked: false,
            selected_eq_band: 0,
            status_toast: None,
            cover_textures: HashMap::new(),
            folder_picker_open: false,
            custom_path_input: start_dir.to_string_lossy().to_string(),
            browser_current_dir: start_dir,
        }
    }

    fn get_or_load_cover(&mut self, ctx: &egui::Context, track_id: usize) -> Option<TextureHandle> {
        if let Some(tex) = self.cover_textures.get(&track_id) {
            return Some(tex.clone());
        }
        let bytes = self.library.tracks.get(track_id)?.cover_bytes.as_ref()?;
        let dyn_img = image::load_from_memory(bytes).ok()?;
        let resized = dyn_img.resize(400, 400, image::imageops::FilterType::Triangle);
        let rgba = resized.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let color_image = ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        let handle = ctx.load_texture(
            format!("cover_{}", track_id),
            color_image,
            TextureOptions::LINEAR,
        );
        self.cover_textures.insert(track_id, handle.clone());
        Some(handle)
    }

    fn storage_path() -> PathBuf {
        let base = std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/data/data/com.aura.player/files"));
        let _ = std::fs::create_dir_all(&base);
        base.join("aura_library_cache.json")
    }

    fn save_library(&self) {
        if let Ok(json) = serde_json::to_string_pretty(&self.library) {
            let _ = std::fs::write(Self::storage_path(), json);
        }
    }

    fn load_saved_library() -> Option<LibraryState> {
        let data = std::fs::read_to_string(Self::storage_path()).ok()?;
        serde_json::from_str(&data).ok()
    }

    fn prompt_folder_selection(&mut self) {
        request_android_audio_permissions();
        self.folder_picker_open = true;
    }

    fn apply_selected_folder(&mut self, folder: PathBuf) {
        let tracks = index_music_folder(&folder);
        let count = tracks.len();
        self.cover_textures.clear();
        self.library.indexed_folder = Some(folder.clone());
        self.library.tracks = tracks;
        self.library.recently_played = (0..count.min(6)).collect();
        if count > 0 {
            self.current_track_idx = Some(0);
        }
        self.save_library();
        self.folder_picker_open = false;
        self.status_toast = Some(format!(
            "Indexadas {} canciones desde {:?}",
            count,
            folder.file_name().unwrap_or_default()
        ));
    }

    fn render_folder_browser_modal(&mut self, ui: &mut egui::Ui) {
        Frame::none()
            .fill(Color32::from_rgb(22, 22, 28))
            .stroke(Stroke::new(1.5, Color32::from_rgb(138, 75, 255)))
            .corner_radius(CornerRadius::same(16))
            .inner_margin(Margin::same(14.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("📁 Seleccionar Carpeta de Música")
                            .size(17.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("✕ Cerrar").clicked() {
                            self.folder_picker_open = false;
                        }
                    });
                });

                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "Ruta actual: {}",
                        self.browser_current_dir.display()
                    ))
                    .size(12.0)
                    .color(Color32::LIGHT_GRAY),
                );
                ui.add_space(6.0);

                // Accesos directos rápidos en Android
                ui.horizontal(|ui| {
                    for (label, path_str) in [
                        ("Almacenamiento", "/storage/emulated/0"),
                        ("Music", "/storage/emulated/0/Music"),
                        ("Download", "/storage/emulated/0/Download"),
                    ] {
                        if ui.small_button(label).clicked() {
                            let p = PathBuf::from(path_str);
                            if p.exists() {
                                self.browser_current_dir = p.clone();
                                self.custom_path_input = p.to_string_lossy().to_string();
                            }
                        }
                    }
                });

                ui.add_space(6.0);

                // Campo editable por si quieres pegar ruta directa (ej. tarjeta SD)
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.custom_path_input)
                            .desired_width(ui.available_width() - 60.0),
                    );
                    if ui.button("Ir").clicked() {
                        let p = PathBuf::from(self.custom_path_input.trim());
                        if p.is_dir() {
                            self.browser_current_dir = p;
                        }
                    }
                });

                ui.add_space(8.0);

                // Botón principal para confirmar la carpeta actual
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("  ✓ Usar e Indexar esta Carpeta  ")
                                .size(14.0)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(45, 136, 255))
                        .corner_radius(CornerRadius::same(10))
                        .min_height(36.0),
                    )
                    .clicked()
                {
                    let chosen = self.browser_current_dir.clone();
                    self.apply_selected_folder(chosen);
                    return;
                }

                ui.add_space(8.0);
                ui.separator();

                // Lista de subcarpetas
                ScrollArea::vertical()
                    .id_salt("folder_browser_list")
                    .max_height(220.0)
                    .show(ui, |ui| {
                        if let Some(parent) = self.browser_current_dir.parent().map(Path::to_path_buf)
                        {
                            if ui
                                .selectable_label(false, "⬆ .. (Subir un nivel)")
                                .clicked()
                            {
                                self.browser_current_dir = parent.clone();
                                self.custom_path_input = parent.to_string_lossy().to_string();
                            }
                        }

                        let mut subdirs: Vec<PathBuf> = std::fs::read_dir(&self.browser_current_dir)
                            .into_iter()
                            .flatten()
                            .flatten()
                            .map(|e| e.path())
                            .filter(|p| p.is_dir())
                            .collect();
                        subdirs.sort();

                        if subdirs.is_empty() {
                            ui.label(
                                RichText::new("No hay subcarpetas visibles aquí (pulsa el botón azul de arriba si tus canciones están dentro).")
                                    .size(11.5)
                                    .color(Color32::GRAY),
                            );
                        }

                        for dir in subdirs {
                            let name = dir
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("Carpeta");
                            if ui
                                .selectable_label(false, format!("📁 {}", name))
                                .clicked()
                            {
                                self.browser_current_dir = dir.clone();
                                self.custom_path_input = dir.to_string_lossy().to_string();
                            }
                        }
                    });
            });
    }

    fn play_index(&mut self, idx: usize) {
        if let Some(track) = self.library.tracks.get_mut(idx) {
            track.play_count += 1;
            let track_clone = track.clone();
            self.current_track_idx = Some(idx);
            self.audio.play_track(&track_clone);

            self.library.recently_played.retain(|&id| id != idx);
            self.library.recently_played.insert(0, idx);
            self.library.recently_played.truncate(12);
            self.save_library();
        }
    }

    fn next_track(&mut self) {
        if self.library.tracks.is_empty() {
            return;
        }
        let next = match self.current_track_idx {
            Some(i) => (i + 1) % self.library.tracks.len(),
            None => 0,
        };
        self.play_index(next);
    }

    fn prev_track(&mut self) {
        if self.library.tracks.is_empty() {
            return;
        }
        let len = self.library.tracks.len();
        let prev = match self.current_track_idx {
            Some(0) | None => len - 1,
            Some(i) => i - 1,
        };
        self.play_index(prev);
    }

    fn build_artist_mixes(&self) -> Vec<(String, Vec<usize>, [u8; 3])> {
        let mut by_artist: HashMap<String, Vec<usize>> = HashMap::new();
        for t in &self.library.tracks {
            by_artist
                .entry(t.artist.clone())
                .or_default()
                .push(t.id);
        }
        let mut mixes: Vec<(String, Vec<usize>, [u8; 3])> = by_artist
            .into_iter()
            .map(|(artist, ids)| {
                let color = generate_album_color(&artist);
                (artist, ids, color)
            })
            .collect();
        mixes.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
        mixes.truncate(8);
        mixes
    }
}

impl eframe::App for AuraMusicApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.audio.is_playing.load(Ordering::Relaxed) {
            ctx.request_repaint_after(Duration::from_millis(60));
        }

        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(0, 0, 0);
        visuals.window_fill = Color32::from_rgb(16, 16, 18);
        visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(24, 24, 28);
        ctx.set_visuals(visuals);

        if self.now_playing_expanded {
            self.render_apple_now_playing_fullscreen(ctx);
            return;
        }

        egui::TopBottomPanel::bottom("apple_bottom_dock")
            .frame(
                Frame::none()
                    .fill(Color32::from_rgba_unmultiplied(10, 10, 12, 245))
                    .inner_margin(Margin::symmetric(12.0, 8.0)),
            )
            .show(ctx, |ui| {
                self.render_apple_floating_miniplayer(ui);
                ui.add_space(8.0);

                Frame::none()
                    .fill(Color32::from_rgb(24, 24, 27))
                    .corner_radius(CornerRadius::same(26))
                    .inner_margin(Margin::symmetric(8.0, 6.0))
                    .show(ui, |ui| {
                        ui.columns(4, |cols| {
                            let tabs = [
                                (ActiveTab::Inicio, "🏠", "Inicio"),
                                (ActiveTab::Biblioteca, "🎵", "Biblioteca"),
                                (ActiveTab::Ecualizador, "🎛️", "EQ Param"),
                                (ActiveTab::Buscar, "🔍", "Buscar"),
                            ];
                            for (i, (tab, icon, label)) in tabs.iter().enumerate() {
                                let selected = self.active_tab == *tab;
                                let color = if selected {
                                    Color32::from_rgb(45, 136, 255)
                                } else {
                                    Color32::from_rgb(155, 155, 165)
                                };
                                cols[i].vertical_centered(|ui| {
                                    let resp = ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("{}\n{}", icon, label))
                                                .size(11.5)
                                                .color(color)
                                                .strong(),
                                        )
                                        .sense(Sense::click()),
                                    );
                                    if resp.clicked() {
                                        self.active_tab = *tab;
                                    }
                                });
                            }
                        });
                    });
            });

        egui::CentralPanel::default()
            .frame(
                Frame::none()
                    .fill(Color32::BLACK)
                    .inner_margin(Margin::symmetric(14.0, 12.0)),
            )
            .show(ctx, |ui| {
                if self.folder_picker_open {
                    self.render_folder_browser_modal(ui);
                    ui.add_space(12.0);
                } else if self.library.indexed_folder.is_none() || self.library.tracks.is_empty() {
                    self.render_folder_picker_card(ui);
                    ui.add_space(12.0);
                }

                if let Some(ref msg) = self.status_toast.clone() {
                    Frame::none()
                        .fill(Color32::from_rgb(32, 22, 52))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::same(10.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(msg).color(Color32::WHITE).size(12.5));
                                if ui.small_button("✕").clicked() {
                                    self.status_toast = None;
                                }
                            });
                        });
                    ui.add_space(8.0);
                }

                match self.active_tab {
                    ActiveTab::Inicio => self.render_deezer_home_tab(ui),
                    ActiveTab::Biblioteca => self.render_library_tab(ui),
                    ActiveTab::Ecualizador => self.render_parametric_eq_tab(ui),
                    ActiveTab::Buscar => self.render_search_tab(ui),
                }
            });
    }
}

// ============================================================================
// 5. COMPONENTES VISUALES DETALLADOS
// ============================================================================

impl AuraMusicApp {
    fn render_folder_picker_card(&mut self, ui: &mut egui::Ui) {
        Frame::none()
            .fill(Color32::from_rgb(26, 20, 42))
            .stroke(Stroke::new(1.0, Color32::from_rgb(138, 75, 255)))
            .corner_radius(CornerRadius::same(16))
            .inner_margin(Margin::same(16.0))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("📂 Configura tu Carpeta de Música")
                        .size(18.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Selecciona la carpeta en tu Android donde guardas tus archivos FLAC, M4A, MP3 o WAV. La app indexará toda tu colección al instante.",
                    )
                    .size(13.0)
                    .color(Color32::from_rgb(190, 190, 200)),
                );
                ui.add_space(12.0);
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("  Elegir Carpeta en el Sistema  ")
                                .size(14.0)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(138, 75, 255))
                        .corner_radius(CornerRadius::same(12))
                        .min_height(40.0),
                    )
                    .clicked()
                {
                    self.prompt_folder_selection();
                }
            });
    }

    fn render_deezer_home_tab(&mut self, ui: &mut egui::Ui) {
        ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    Frame::none()
                        .fill(Color32::from_rgb(45, 45, 50))
                        .corner_radius(CornerRadius::same(18))
                        .inner_margin(Margin::symmetric(11.0, 6.0))
                        .show(ui, |ui| {
                            ui.label(RichText::new("G").strong().color(Color32::WHITE));
                        });
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Inicio")
                            .size(26.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("📁 Carpeta")
                                        .size(12.5)
                                        .color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(30, 30, 36))
                                .corner_radius(CornerRadius::same(14)),
                            )
                            .clicked()
                        {
                            self.prompt_folder_selection();
                        }
                    });
                });

                ui.add_space(14.0);

                ui.columns(4, |cols| {
                    cols[0].vertical(|ui| {
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(76.0, 76.0), Sense::click());
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(12), Color32::from_rgb(28, 28, 32));
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "+",
                            FontId::proportional(28.0),
                            Color32::from_rgb(160, 160, 170),
                        );
                        ui.label(
                            RichText::new("Fijar carpeta")
                                .size(11.0)
                                .color(Color32::LIGHT_GRAY),
                        );
                        if resp.clicked() {
                            self.prompt_folder_selection();
                        }
                    });

                    for slot in 1..=2 {
                        if let Some(track) = self.library.tracks.get(slot - 1).cloned() {
                            let cover_tex = self.get_or_load_cover(ui.ctx(), track.id);
                            cols[slot].vertical(|ui| {
                                let (rect, resp) =
                                    ui.allocate_exact_size(Vec2::new(76.0, 76.0), Sense::click());
                                if let Some(tex) = cover_tex {
                                    ui.painter().image(
                                        tex.id(),
                                        rect,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                } else {
                                    let [r, g, b] = track.accent_color;
                                    ui.painter().rect_filled(
                                        rect,
                                        CornerRadius::same(12),
                                        Color32::from_rgb(
                                            r.saturating_add(30),
                                            g.saturating_add(30),
                                            b.saturating_add(30),
                                        ),
                                    );
                                    ui.painter().text(
                                        rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        "🎵",
                                        FontId::proportional(26.0),
                                        Color32::WHITE,
                                    );
                                }
                                let short_title: String = track.title.chars().take(12).collect();
                                ui.label(
                                    RichText::new(short_title)
                                        .size(11.0)
                                        .color(Color32::LIGHT_GRAY),
                                );
                                if resp.clicked() {
                                    self.play_index(track.id);
                                }
                            });
                        }
                    }

                    cols[3].vertical(|ui| {
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(76.0, 76.0), Sense::click());
                        ui.painter().rect_filled(
                            rect,
                            CornerRadius::same(12),
                            Color32::from_rgb(76, 24, 130),
                        );
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "♥",
                            FontId::proportional(34.0),
                            Color32::from_rgb(175, 110, 255),
                        );
                        ui.label(
                            RichText::new("Canciones fav...")
                                .size(11.0)
                                .color(Color32::LIGHT_GRAY),
                        );
                        if resp.clicked() {
                            self.show_only_liked = true;
                            self.active_tab = ActiveTab::Biblioteca;
                        }
                    });
                });

                ui.add_space(18.0);

                ui.label(
                    RichText::new("Escuchado recientemente")
                        .size(19.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(10.0);

                ScrollArea::horizontal()
                    .id_salt("recent_scroll")
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                let (rect, resp) =
                                    ui.allocate_exact_size(Vec2::new(96.0, 96.0), Sense::click());
                                ui.painter().circle_filled(
                                    rect.center(),
                                    48.0,
                                    Color32::from_rgb(162, 56, 225),
                                );
                                ui.painter().text(
                                    rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    "Flow",
                                    FontId::proportional(20.0),
                                    Color32::WHITE,
                                );
                                ui.label(
                                    RichText::new("Flow infinito")
                                        .size(12.0)
                                        .strong()
                                        .color(Color32::WHITE),
                                );
                                if resp.clicked() && !self.library.tracks.is_empty() {
                                    let idx = (self.library.recently_played.len() * 7)
                                        % self.library.tracks.len();
                                    self.play_index(idx);
                                }
                            });

                            ui.add_space(10.0);

                            let recent_ids = self.library.recently_played.clone();
                            for id in recent_ids {
                                if let Some(track) = self.library.tracks.get(id).cloned() {
                                    let cover_tex = self.get_or_load_cover(ui.ctx(), track.id);
                                    ui.vertical(|ui| {
                                        let (rect, resp) = ui.allocate_exact_size(
                                            Vec2::new(96.0, 96.0),
                                            Sense::click(),
                                        );
                                        if let Some(tex) = cover_tex {
                                            ui.painter().image(
                                                tex.id(),
                                                rect,
                                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                                Color32::WHITE,
                                            );
                                        } else {
                                            let [r, g, b] = track.accent_color;
                                            ui.painter().rect_filled(
                                                rect,
                                                CornerRadius::same(14),
                                                Color32::from_rgb(
                                                    r.saturating_add(35),
                                                    g.saturating_add(35),
                                                    b.saturating_add(35),
                                                ),
                                            );
                                            ui.painter().text(
                                                rect.center(),
                                                egui::Align2::CENTER_CENTER,
                                                "💿",
                                                FontId::proportional(32.0),
                                                Color32::WHITE,
                                            );
                                        }
                                        let short: String = track.artist.chars().take(14).collect();
                                        ui.label(
                                            RichText::new(short)
                                                .size(12.0)
                                                .strong()
                                                .color(Color32::WHITE),
                                        );
                                        if resp.clicked() {
                                            self.play_index(track.id);
                                        }
                                    });
                                    ui.add_space(10.0);
                                }
                            }
                        });
                    });

                ui.add_space(18.0);

                ui.label(
                    RichText::new("Mixes de artistas para ti")
                        .size(19.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(10.0);

                let mixes = self.build_artist_mixes();
                ScrollArea::horizontal()
                    .id_salt("artist_mixes_scroll")
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for (artist, track_ids, color) in mixes {
                                Frame::none()
                                    .fill(Color32::from_rgb(24, 24, 28))
                                    .corner_radius(CornerRadius::same(16))
                                    .inner_margin(Margin::same(12.0))
                                    .show(ui, |ui| {
                                        ui.set_width(136.0);
                                        ui.label(
                                            RichText::new("Mix")
                                                .size(15.0)
                                                .strong()
                                                .color(Color32::WHITE),
                                        );
                                        ui.add_space(6.0);

                                        let (circle_rect, resp) = ui.allocate_exact_size(
                                            Vec2::new(112.0, 96.0),
                                            Sense::click(),
                                        );
                                        let [r, g, b] = color;
                                        ui.painter().circle_filled(
                                            circle_rect.center(),
                                            42.0,
                                            Color32::from_rgb(
                                                r.saturating_add(45),
                                                g.saturating_add(45),
                                                b.saturating_add(45),
                                            ),
                                        );
                                        let play_center = Pos2::new(
                                            circle_rect.left() + 20.0,
                                            circle_rect.bottom() - 18.0,
                                        );
                                        ui.painter().circle_filled(play_center, 16.0, Color32::WHITE);
                                        ui.painter().text(
                                            play_center,
                                            egui::Align2::CENTER_CENTER,
                                            "▶",
                                            FontId::proportional(13.0),
                                            Color32::BLACK,
                                        );

                                        ui.add_space(6.0);
                                        let name_short: String = artist.chars().take(16).collect();
                                        ui.label(
                                            RichText::new(name_short)
                                                .size(13.5)
                                                .strong()
                                                .color(Color32::WHITE),
                                        );
                                        ui.label(
                                            RichText::new(format!("{} canciones", track_ids.len()))
                                                .size(11.5)
                                                .color(Color32::GRAY),
                                        );

                                        if resp.clicked() {
                                            if let Some(&first_id) = track_ids.first() {
                                                self.play_index(first_id);
                                            }
                                        }
                                    });
                                ui.add_space(10.0);
                            }
                        });
                    });

                ui.add_space(18.0);

                ui.label(
                    RichText::new("Tus playlists  >")
                        .size(19.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(10.0);

                let liked_count = self.library.tracks.iter().filter(|t| t.is_liked).count();
                let lossless_count = self
                    .library
                    .tracks
                    .iter()
                    .filter(|t| t.format_badge.contains("Lossless"))
                    .count();

                ui.horizontal(|ui| {
                    Frame::none()
                        .fill(Color32::from_rgb(24, 24, 28))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::same(12.0))
                        .show(ui, |ui| {
                            ui.set_width(145.0);
                            ui.label(RichText::new("💜 Tus Me Gusta").strong().color(Color32::WHITE));
                            ui.label(
                                RichText::new(format!("{} canciones", liked_count))
                                    .size(12.0)
                                    .color(Color32::GRAY),
                            );
                            if ui.small_button("Abrir").clicked() {
                                self.show_only_liked = true;
                                self.active_tab = ActiveTab::Biblioteca;
                            }
                        });

                    Frame::none()
                        .fill(Color32::from_rgb(24, 24, 28))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::same(12.0))
                        .show(ui, |ui| {
                            ui.set_width(145.0);
                            ui.label(
                                RichText::new("〰️ Master Lossless")
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            ui.label(
                                RichText::new(format!("{} canciones", lossless_count))
                                    .size(12.0)
                                    .color(Color32::GRAY),
                            );
                            if ui.small_button("Ver todas").clicked() {
                                self.show_only_liked = false;
                                self.active_tab = ActiveTab::Biblioteca;
                            }
                        });
                });

                ui.add_space(120.0);
            });
    }

    fn render_library_tab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Biblioteca")
                    .size(26.0)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .button(RichText::new("📂 Cambiar Carpeta").color(Color32::WHITE))
                    .clicked()
                {
                    self.prompt_folder_selection();
                }
            });
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let all_selected = !self.show_only_liked;
            if ui
                .selectable_label(all_selected, format!("Todas ({})", self.library.tracks.len()))
                .clicked()
            {
                self.show_only_liked = false;
            }
            let liked_total = self.library.tracks.iter().filter(|t| t.is_liked).count();
            if ui
                .selectable_label(self.show_only_liked, format!("♥ Me gusta ({})", liked_total))
                .clicked()
            {
                self.show_only_liked = true;
            }
        });

        ui.add_space(10.0);

        ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                let mut track_to_play = None;
                let mut toggle_like_id = None;
                let tracks_snapshot = self.library.tracks.clone();

                for track in &tracks_snapshot {
                    if self.show_only_liked && !track.is_liked {
                        continue;
                    }

                    let is_current = self.current_track_idx == Some(track.id);
                    let row_bg = if is_current {
                        Color32::from_rgb(34, 28, 48)
                    } else {
                        Color32::from_rgb(16, 16, 20)
                    };
                    let cover_tex = self.get_or_load_cover(ui.ctx(), track.id);

                    Frame::none()
                        .fill(row_bg)
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let [r, g, b] = track.accent_color;
                                let (art_rect, art_resp) =
                                    ui.allocate_exact_size(Vec2::new(44.0, 44.0), Sense::click());
                                if let Some(tex) = cover_tex {
                                    ui.painter().image(
                                        tex.id(),
                                        art_rect,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                } else {
                                    ui.painter().rect_filled(
                                        art_rect,
                                        CornerRadius::same(8),
                                        Color32::from_rgb(
                                            r.saturating_add(30),
                                            g.saturating_add(30),
                                            b.saturating_add(30),
                                        ),
                                    );
                                    ui.painter().text(
                                        art_rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        if is_current { "🔊" } else { "🎵" },
                                        FontId::proportional(18.0),
                                        Color32::WHITE,
                                    );
                                }

                                ui.vertical(|ui| {
                                    let title_color = if is_current {
                                        Color32::from_rgb(175, 110, 255)
                                    } else {
                                        Color32::WHITE
                                    };
                                    let title_resp = ui.add(
                                        egui::Label::new(
                                            RichText::new(&track.title)
                                                .size(14.5)
                                                .strong()
                                                .color(title_color),
                                        )
                                        .sense(Sense::click()),
                                    );
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(&track.artist)
                                                .size(12.0)
                                                .color(Color32::GRAY),
                                        );
                                        Frame::none()
                                            .fill(Color32::from_rgb(36, 36, 42))
                                            .corner_radius(CornerRadius::same(4))
                                            .inner_margin(Margin::symmetric(5.0, 1.0))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new(&track.format_badge)
                                                        .size(10.0)
                                                        .color(Color32::LIGHT_GRAY),
                                                );
                                            });
                                    });

                                    if art_resp.clicked() || title_resp.clicked() {
                                        track_to_play = Some(track.id);
                                    }
                                });

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let heart = if track.is_liked { "♥" } else { "♡" };
                                    let heart_color = if track.is_liked {
                                        Color32::from_rgb(175, 110, 255)
                                    } else {
                                        Color32::GRAY
                                    };
                                    if ui
                                        .add(
                                            egui::Label::new(
                                                RichText::new(heart).size(20.0).color(heart_color),
                                            )
                                            .sense(Sense::click()),
                                        )
                                        .clicked()
                                    {
                                        toggle_like_id = Some(track.id);
                                    }
                                });
                            });
                        });
                    ui.add_space(6.0);
                }

                if let Some(id) = track_to_play {
                    self.play_index(id);
                }
                if let Some(id) = toggle_like_id {
                    if let Some(t) = self.library.tracks.get_mut(id) {
                        t.is_liked = !t.is_liked;
                    }
                    self.save_library();
                }

                ui.add_space(120.0);
            });
    }

    fn render_parametric_eq_tab(&mut self, ui: &mut egui::Ui) {
        let mut eq = self
            .audio
            .eq_params
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("EQ Paramétrico (10 Bandas)")
                    .size(22.0)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.checkbox(&mut eq.master_enabled, RichText::new("Activo").color(Color32::WHITE));
                if ui.small_button("Reset").clicked() {
                    eq = ParametricEq::default();
                }
            });
        });

        ui.add_space(8.0);

        let (graph_rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 165.0), Sense::hover());
        let painter = ui.painter_at(graph_rect);
        painter.rect_filled(graph_rect, CornerRadius::same(14), Color32::from_rgb(18, 18, 24));

        let zero_y = graph_rect.center().y;
        painter.line_segment(
            [
                Pos2::new(graph_rect.left() + 8.0, zero_y),
                Pos2::new(graph_rect.right() - 8.0, zero_y),
            ],
            Stroke::new(1.0, Color32::from_rgb(55, 55, 65)),
        );

        let steps = 110;
        let mut points = Vec::with_capacity(steps);
        for i in 0..steps {
            let t = i as f32 / (steps - 1) as f32;
            let freq = 20.0 * (1000.0_f32).powf(t);
            let db = eq.response_db_at(freq, 48000.0).clamp(-15.0, 15.0);
            let x = graph_rect.left() + 10.0 + t * (graph_rect.width() - 20.0);
            let y = zero_y - (db / 15.0) * (graph_rect.height() * 0.44);
            points.push(Pos2::new(x, y));
        }
        painter.add(egui::Shape::line(
            points,
            Stroke::new(2.5, Color32::from_rgb(165, 95, 255)),
        ));

        for (idx, band) in eq.bands.iter().enumerate() {
            let t = (band.freq_hz / 20.0).log10() / 3.0;
            let x = graph_rect.left() + 10.0 + t.clamp(0.0, 1.0) * (graph_rect.width() - 20.0);
            let y = zero_y - (band.gain_db.clamp(-15.0, 15.0) / 15.0) * (graph_rect.height() * 0.44);
            let is_sel = self.selected_eq_band == idx;
            let radius = if is_sel { 7.5 } else { 4.5 };
            let col = if is_sel {
                Color32::from_rgb(45, 136, 255)
            } else {
                Color32::WHITE
            };
            painter.circle_filled(Pos2::new(x, y), radius, col);
        }

        ui.add_space(10.0);

        ScrollArea::horizontal()
            .id_salt("eq_10_bands_tabs")
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (idx, band) in eq.bands.iter().enumerate() {
                        if ui
                            .selectable_label(
                                self.selected_eq_band == idx,
                                format!("B{} ({})", idx + 1, band.name),
                            )
                            .clicked()
                        {
                            self.selected_eq_band = idx;
                        }
                    }
                });
            });

        ui.add_space(8.0);

        let b = &mut eq.bands[self.selected_eq_band];
        Frame::none()
            .fill(Color32::from_rgb(24, 24, 30))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::same(14.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Banda {}: {}", self.selected_eq_band + 1, b.name))
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.checkbox(&mut b.enabled, "Activa");
                });
                ui.add_space(6.0);

                ui.add(
                    egui::Slider::new(&mut b.freq_hz, 20.0..=18000.0)
                        .logarithmic(true)
                        .text("Frecuencia (Hz)"),
                );
                ui.add(egui::Slider::new(&mut b.gain_db, -12.0..=12.0).text("Ganancia (dB)"));
                ui.add(egui::Slider::new(&mut b.q_factor, 0.3..=10.0).text("Factor Q (Ancho)"));
                ui.separator();
                ui.add(egui::Slider::new(&mut eq.preamp_db, -12.0..=6.0).text("Preamplificador (dB)"));
            });

        if let Ok(mut shared_eq) = self.audio.eq_params.lock() {
            *shared_eq = eq;
        }
    }

    fn render_search_tab(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Buscar")
                .size(26.0)
                .strong()
                .color(Color32::WHITE),
        );
        ui.add_space(8.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.search_query)
                .hint_text("Artistas, canciones o álbumes locales...")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(10.0);

        let q = self.search_query.to_lowercase();
        let mut chosen = None;
        ScrollArea::vertical().show(ui, |ui| {
            for t in &self.library.tracks {
                if !q.is_empty()
                    && !t.title.to_lowercase().contains(&q)
                    && !t.artist.to_lowercase().contains(&q)
                    && !t.album.to_lowercase().contains(&q)
                {
                    continue;
                }
                if ui
                    .selectable_label(false, format!("🎵 {} — {}", t.title, t.artist))
                    .clicked()
                {
                    chosen = Some(t.id);
                }
            }
        });
        if let Some(id) = chosen {
            self.play_index(id);
        }
    }

    fn render_apple_floating_miniplayer(&mut self, ui: &mut egui::Ui) {
        let Some(idx) = self.current_track_idx else {
            return;
        };
        let Some(track) = self.library.tracks.get(idx).cloned() else {
            return;
        };
        let is_playing = self.audio.is_playing.load(Ordering::Relaxed);
        let cover_tex = self.get_or_load_cover(ui.ctx(), track.id);

        let frame_resp = Frame::none()
            .fill(Color32::from_rgb(34, 34, 38))
            .corner_radius(CornerRadius::same(16))
            .inner_margin(Margin::symmetric(10.0, 8.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let [r, g, b] = track.accent_color;
                    let (art_rect, _) = ui.allocate_exact_size(Vec2::new(40.0, 40.0), Sense::click());
                    if let Some(tex) = cover_tex {
                        ui.painter().image(
                            tex.id(),
                            art_rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        ui.painter().rect_filled(
                            art_rect,
                            CornerRadius::same(8),
                            Color32::from_rgb(
                                r.saturating_add(40),
                                g.saturating_add(40),
                                b.saturating_add(40),
                            ),
                        );
                        ui.painter().text(
                            art_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "🎵",
                            FontId::proportional(18.0),
                            Color32::WHITE,
                        );
                    }

                    ui.add_space(6.0);

                    let text_resp = ui
                        .vertical(|ui| {
                            let t_short: String = track.title.chars().take(24).collect();
                            let a_short: String = track.artist.chars().take(26).collect();
                            ui.label(
                                RichText::new(t_short)
                                    .size(14.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            ui.label(
                                RichText::new(a_short)
                                    .size(12.0)
                                    .color(Color32::from_rgb(175, 175, 182)),
                            );
                        })
                        .response
                        .interact(Sense::click());

                    if text_resp.clicked() {
                        self.now_playing_expanded = true;
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new("⏩").size(20.0).color(Color32::WHITE),
                                )
                                .sense(Sense::click()),
                            )
                            .clicked()
                        {
                            self.next_track();
                        }
                        ui.add_space(10.0);
                        let play_icon = if is_playing { "⏸" } else { "▶" };
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new(play_icon).size(22.0).color(Color32::WHITE),
                                )
                                .sense(Sense::click()),
                            )
                            .clicked()
                        {
                            self.audio.toggle_play_pause();
                        }
                    });
                });
            });

        if frame_resp.response.interact(Sense::click()).clicked() {
            self.now_playing_expanded = true;
        }
    }

    fn render_apple_now_playing_fullscreen(&mut self, ctx: &egui::Context) {
        let Some(idx) = self.current_track_idx else {
            self.now_playing_expanded = false;
            return;
        };
        let Some(track) = self.library.tracks.get(idx).cloned() else {
            self.now_playing_expanded = false;
            return;
        };

        let [r, g, b] = track.accent_color;
        let bg_color = Color32::from_rgb(r, g, b);
        let is_playing = self.audio.is_playing.load(Ordering::Relaxed);
        let pos_ms = self.audio.position_ms.load(Ordering::Relaxed);
        let dur_ms = self.audio.duration_ms.load(Ordering::Relaxed).max(1);
        let mut progress = (pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
        let cover_tex = self.get_or_load_cover(ctx, track.id);

        egui::CentralPanel::default()
            .frame(
                Frame::none()
                    .fill(bg_color)
                    .inner_margin(Margin::symmetric(24.0, 18.0)),
            )
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    if ui
                        .add(
                            egui::Label::new(
                                RichText::new("⌄")
                                    .size(26.0)
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 160)),
                            )
                            .sense(Sense::click()),
                        )
                        .clicked()
                    {
                        self.now_playing_expanded = false;
                    }
                });

                ui.add_space(16.0);

                ui.vertical_centered(|ui| {
                    let art_size = (ui.available_width() - 16.0).min(310.0);
                    let (art_rect, _) =
                        ui.allocate_exact_size(Vec2::new(art_size, art_size), Sense::hover());
                    if let Some(tex) = cover_tex {
                        ui.painter().image(
                            tex.id(),
                            art_rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        ui.painter().rect_filled(
                            art_rect,
                            CornerRadius::same(18),
                            Color32::from_rgb(
                                r.saturating_add(42),
                                g.saturating_add(42),
                                b.saturating_add(42),
                            ),
                        );
                        ui.painter().text(
                            art_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "🎧",
                            FontId::proportional(86.0),
                            Color32::WHITE,
                        );
                    }
                });

                ui.add_space(28.0);

                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(&track.title)
                                .size(22.0)
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.label(
                            RichText::new(&track.artist)
                                .size(17.0)
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 185)),
                        );
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let star = if track.is_liked { "★" } else { "☆" };
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new(star).size(24.0).color(Color32::WHITE),
                                )
                                .sense(Sense::click()),
                            )
                            .clicked()
                        {
                            if let Some(t) = self.library.tracks.get_mut(idx) {
                                t.is_liked = !t.is_liked;
                            }
                            self.save_library();
                        }
                    });
                });

                ui.add_space(16.0);

                let slider_resp = ui.add(
                    egui::Slider::new(&mut progress, 0.0..=1.0)
                        .show_value(false)
                        .trailing_fill(true),
                );
                if slider_resp.changed() {
                    self.audio.seek(progress);
                }

                ui.horizontal(|ui| {
                    let elapsed_s = pos_ms / 1000;
                    let rem_s = (dur_ms.saturating_sub(pos_ms)) / 1000;
                    ui.label(
                        RichText::new(format!("{}:{:02}", elapsed_s / 60, elapsed_s % 60))
                            .size(11.5)
                            .color(Color32::from_rgba_unmultiplied(255, 255, 255, 160)),
                    );

                    ui.with_layout(
                        Layout::centered_and_justified(Layout::left_to_right(Align::Center)),
                        |ui| {
                            Frame::none()
                                .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 28))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::symmetric(8.0, 2.0))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!("〰 {}", track.format_badge))
                                            .size(11.0)
                                            .strong()
                                            .color(Color32::from_rgba_unmultiplied(
                                                255, 255, 255, 220,
                                            )),
                                    );
                                });
                        },
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("-{}:{:02}", rem_s / 60, rem_s % 60))
                                .size(11.5)
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 160)),
                        );
                    });
                });

                ui.add_space(28.0);

                ui.columns(3, |cols| {
                    cols[0].vertical_centered(|ui| {
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new("⏪").size(36.0).color(Color32::WHITE),
                                )
                                .sense(Sense::click()),
                            )
                            .clicked()
                        {
                            self.prev_track();
                        }
                    });
                    cols[1].vertical_centered(|ui| {
                        let icon = if is_playing { "⏸" } else { "▶" };
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new(icon).size(42.0).color(Color32::WHITE),
                                )
                                .sense(Sense::click()),
                            )
                            .clicked()
                        {
                            self.audio.toggle_play_pause();
                        }
                    });
                    cols[2].vertical_centered(|ui| {
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new("⏩").size(36.0).color(Color32::WHITE),
                                )
                                .sense(Sense::click()),
                            )
                            .clicked()
                        {
                            self.next_track();
                        }
                    });
                });

                ui.add_space(28.0);

                ui.columns(3, |cols| {
                    cols[0].vertical_centered(|ui| {
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new("💬")
                                        .size(20.0)
                                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 210)),
                                )
                                .sense(Sense::click()),
                            )
                            .clicked()
                        {
                            self.show_lyrics_overlay = !self.show_lyrics_overlay;
                        }
                    });
                    cols[1].vertical_centered(|ui| {
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new("🎛️ EQ 10")
                                        .size(16.0)
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .sense(Sense::click()),
                            )
                            .clicked()
                        {
                            self.now_playing_expanded = false;
                            self.active_tab = ActiveTab::Ecualizador;
                        }
                    });
                    cols[2].vertical_centered(|ui| {
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new("☰")
                                        .size(20.0)
                                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 170)),
                                )
                                .sense(Sense::click()),
                            )
                            .clicked()
                        {
                            self.now_playing_expanded = false;
                            self.active_tab = ActiveTab::Biblioteca;
                        }
                    });
                });

                if self.show_lyrics_overlay {
                    ui.add_space(12.0);
                    Frame::none()
                        .fill(Color32::from_rgba_unmultiplied(0, 0, 0, 140))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::same(12.0))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Álbum: {} · Género: {} · Fecha: {}",
                                    track.album,
                                    if track.genre.is_empty() {
                                        "N/A"
                                    } else {
                                        &track.genre
                                    },
                                    if track.date.is_empty() {
                                        "N/A"
                                    } else {
                                        &track.date
                                    }
                                ))
                                .size(12.0)
                                .color(Color32::WHITE),
                            );
                            if !track.vendor.is_empty() {
                                ui.label(
                                    RichText::new(format!("Codificador: {}", track.vendor))
                                        .size(11.0)
                                        .color(Color32::LIGHT_GRAY),
                                );
                            }
                            if !track.lyrics.is_empty() {
                                ui.separator();
                                ScrollArea::vertical().max_height(90.0).show(ui, |ui| {
                                    ui.label(RichText::new(&track.lyrics).color(Color32::WHITE));
                                });
                            }
                        });
                }
            });
    }
}

// ============================================================================
// 6. PUNTO DE ENTRADA NATIVO DE ANDROID (`android_main`)
// ============================================================================

#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: eframe::winit::platform::android::activity::AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info),
    );

    let mut options = eframe::NativeOptions::default();
    options.android_app = Some(app);

    let _ = eframe::run_native(
        "Aura Player",
        options,
        Box::new(|cc| Ok(Box::new(AuraMusicApp::new(cc)))),
    );
}
