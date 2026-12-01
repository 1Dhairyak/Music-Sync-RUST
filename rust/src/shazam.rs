//! Recognizes the song playing by its sound, like the Shazam app. Python twin: media.recognize() (shazamio there).
//!
//! The fingerprint ("signature") is a Rust port of SongRec's fingerprinting (src/core/fingerprinting/algorithm.rs and
//! signature_format.rs), Copyright (C) Marin Moulinier and contributors, https://github.com/marin-m/SongRec,
//! licensed GPL-3.0-or-later, by way of the Android app's Signature.java. This file is licensed the same way.
//!
//! 1. The speakers' sound is kept here (the last 6 s), fed by audio::Speakers like every other listener.
//! 2. signature(): find the loudest peaks of each slice of sound, in four pitch bands, and pack them in Shazam's format.
//! 3. ask(): send it to the endpoint Shazam's own apps use (unofficial: it may change or stop answering).
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use rustfft::{num_complex::Complex, Fft, FftPlanner};
use serde_json::{json, Value};

use crate::audio::RATE;
use crate::lock;

const SECONDS: usize = 6; // how much sound we send

/// The last SECONDS of what the speakers played.
static HEARD: Mutex<Vec<f32>> = Mutex::new(Vec::new());

/// A Speakers listener: keep the newest sound.
pub fn hear(block: &[f32]) {
    let mut h = lock(&HEARD);
    h.extend_from_slice(block);
    let too_old = h.len().saturating_sub(SECONDS * RATE);
    h.drain(..too_old);
}

/// A song recognized by sound: who, what, its cover, and where in the song we are now.
pub struct Heard {
    pub artist: String,
    pub title: String,
    pub cover: Option<String>,
    pub pos: f64,
}

/// Listen to the next ~6 s of the speakers and ask Shazam what it is. None for silence, an unknown song, or no network.
pub fn recognize() -> Option<Heard> {
    let started = Instant::now();
    std::thread::sleep(Duration::from_secs(SECONDS as u64)); // the sound fills in meanwhile
    let sound = lock(&HEARD).clone();
    if sound.len() < SECONDS * RATE / 2 || sound.iter().all(|x| x.abs() < 0.005) {
        return None; // silence: don't bother Shazam
    }
    let pcm: Vec<i16> = sound.iter().map(|x| (x.clamp(-1.0, 1.0) * 32767.0) as i16).collect();
    let answer = match ask(&signature(&pcm), pcm.len() * 1000 / RATE) {
        Ok(a) => a,
        Err(e) => {
            log::error!("shazam: {e}");
            return None;
        }
    };
    let track = answer.get("track")?;
    let text = |v: &Value| v.as_str().unwrap_or("").to_string();
    // Shazam says where in the song our clip started; add the time that passed since we started listening.
    let offset = answer["matches"][0]["offset"].as_f64().unwrap_or(0.0);
    log::info!("shazam: {} - {}", text(&track["subtitle"]), text(&track["title"]));
    Some(Heard {
        artist: text(&track["subtitle"]),
        title: text(&track["title"]),
        cover: track["images"]["coverart"].as_str().map(String::from),
        pos: offset + started.elapsed().as_secs_f64(),
    })
}

/// Shazam's JSON answer (track title/subtitle/images, matches[0].offset in seconds) for a signature.
fn ask(signature_uri: &str, sample_ms: usize) -> Result<Value, ureq::Error> {
    let uuid = || {
        let (a, b) = (random(), random());
        format!("{:08X}-{:04X}-4{:03X}-{:04X}-{:012X}", a >> 32, (a >> 16) & 0xFFFF, a & 0xFFF, b >> 48, b & 0xFFFF_FFFF_FFFF)
    };
    let url = format!(
        "https://amp.shazam.com/discovery/v5/en/US/android/-/tag/{}/{}?sync=true&webv3=true&sampling=true&connected=&shazamapiversion=v3&sharehub=true&video=v3",
        uuid(),
        uuid()
    );
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let body = json!({"timezone": "UTC", "signature": {"uri": signature_uri, "samplems": sample_ms},
                      "timestamp": now, "context": {}, "geolocation": {}});
    AGENT
        .post(&url)
        .header("Accept", "application/json")
        .header("X-Shazam-Platform", "IPHONE")
        .header("X-Shazam-AppVersion", "14.1.0")
        .send_json(&body)?
        .body_mut()
        .read_json()
}

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .user_agent("Dalvik/2.1.0 (Linux; U; Android 6.0.1; SM-G920F Build/MMB29K)")
        .build()
        .into()
});

/// A random number (the standard library seeds every RandomState from the OS).
fn random() -> u64 {
    RandomState::new().build_hasher().finish()
}

// ---------- the signature (SongRec's algorithm) ----------

const N: usize = 2048; // FFT size
const BINS: usize = N / 2 + 1;
const NEAR: [i32; 8] = [-10, -7, -4, -3, 1, 2, 5, 8];
const OTHER: [i32; 14] = [-53, -45, 165, 172, 179, 186, 193, 200, 214, 221, 228, 235, 242, 249];

struct Peak {
    pass: u32,
    magnitude: u16,
    bin: u16,
}

/// Works through the sound 128 samples at a time, keeping the last 256 spectra in rings.
struct Fingerprint {
    fft: Arc<dyn Fft<f64>>,
    window: Vec<f64>,
    ring: [i16; N],
    ring_index: usize,
    spectra: Vec<[f32; BINS]>, // power of each pitch, the last 256 slices
    spread: Vec<[f32; BINS]>,  // the same, each peak smeared over its neighbours in pitch and time
    fft_index: usize,
    spread_index: usize,
    spread_done: u32,
    bands: [Vec<Peak>; 4],
}

/// The data: URI Shazam expects ("data:audio/vnd.shazam.sig;base64,..."), from 16 kHz mono 16-bit samples.
pub fn signature(pcm: &[i16]) -> String {
    let mut f = Fingerprint {
        fft: FftPlanner::new().plan_fft_forward(N),
        window: (0..N).map(|i| 0.5 * (1.0 - (2.0 * std::f64::consts::PI * (i + 1) as f64 / (N + 1) as f64).cos())).collect(),
        ring: [0; N],
        ring_index: 0,
        spectra: vec![[0.0; BINS]; 256],
        spread: vec![[0.0; BINS]; 256],
        fft_index: 0,
        spread_index: 0,
        spread_done: 0,
        bands: Default::default(),
    };
    for chunk in pcm.chunks_exact(128) {
        f.do_fft(chunk);
        f.do_peak_spreading();
        f.spread_done += 1;
        if f.spread_done >= 46 {
            f.do_peak_recognition();
        }
    }
    let bytes = f.encode(pcm.len());
    format!("data:audio/vnd.shazam.sig;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// Ring index `back` slices before `index` (or ahead, for a negative `back`).
fn at(index: usize, back: i32) -> usize {
    (index as i32 - back).rem_euclid(256) as usize
}

impl Fingerprint {
    fn do_fft(&mut self, chunk: &[i16]) {
        self.ring[self.ring_index..self.ring_index + 128].copy_from_slice(chunk);
        self.ring_index = (self.ring_index + 128) % N;
        let mut buf: Vec<Complex<f64>> =
            (0..N).map(|i| Complex::new(self.ring[(i + self.ring_index) % N] as f64 * self.window[i] as f32 as f64, 0.0)).collect();
        self.fft.process(&mut buf);
        let out = &mut self.spectra[self.fft_index];
        for (o, c) in out.iter_mut().zip(&buf) {
            *o = (c.norm_sqr() / (1 << 17) as f64).max(1e-10) as f32;
        }
        self.fft_index = (self.fft_index + 1) % 256;
    }

    fn do_peak_spreading(&mut self) {
        let mut row = self.spectra[at(self.fft_index, 1)];
        for p in 0..=1022 {
            row[p] = row[p].max(row[p + 1].max(row[p + 2])); // in pitch
        }
        self.spread[self.spread_index] = row;
        for former in [1, 3, 6] {
            // in time
            let earlier = &mut self.spread[at(self.spread_index, former)];
            for (e, r) in earlier.iter_mut().zip(&row) {
                *e = e.max(*r);
            }
        }
        self.spread_index = (self.spread_index + 1) % 256;
    }

    fn do_peak_recognition(&mut self) {
        let m46 = &self.spectra[at(self.fft_index, 46)];
        let s49 = &self.spread[at(self.spread_index, 49)];
        let mag = |v: f32| (v.ln().max(1.0 / 64.0)) * 1477.3 + 6144.0;
        for bin in 10..=1014usize {
            let v = m46[bin];
            if v < 1.0 / 64.0 || v < s49[bin - 1] {
                continue;
            }
            let max_near = NEAR.iter().map(|&o| s49[(bin as i32 + o) as usize]).fold(0.0f32, f32::max);
            if v <= max_near {
                continue;
            }
            let max_other = OTHER.iter().map(|&o| self.spread[at(self.spread_index, -o)][bin - 1]).fold(max_near, f32::max);
            if v <= max_other {
                continue;
            }
            let (m, before, after) = (mag(v), mag(m46[bin - 1]), mag(m46[bin + 1]));
            let shift = (after - before) * 32.0 / (m * 2.0 - before - after);
            let corrected = ((bin as i32 * 64).wrapping_add(shift as i32) & 0xFFFF) as u16;
            let hz = (corrected as f32 * (16000.0 / 2.0 / 1024.0 / 64.0)) as i32; // whole Hz, as SongRec compares it
            let band = match hz {
                250..=519 => 0,
                520..=1449 => 1,
                1450..=3499 => 2,
                3500..=5500 => 3,
                _ => continue,
            };
            self.bands[band].push(Peak { pass: self.spread_done - 46, magnitude: m as i32 as u16, bin: corrected });
        }
    }

    /// Shazam's binary format: a 48-byte header, then each band's peaks, then a CRC32 of it all.
    fn encode(&self, samples: usize) -> Vec<u8> {
        let mut out: Vec<u8> = vec![];
        let int = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
        for v in [0xcafe2580, 0, 0, 0x94119c00, 0, 0, 0, 3 << 27, 0, 0, samples as u32 + (RATE as f32 * 0.24) as u32, (15 << 19) + 0x40000, 0x40000000, 0] {
            int(&mut out, v);
        }
        for (b, peaks) in self.bands.iter().enumerate().filter(|(_, p)| !p.is_empty()) {
            let mut raw = vec![];
            let mut pass = 0;
            for p in peaks {
                if p.pass - pass >= 255 {
                    raw.push(0xff);
                    int(&mut raw, p.pass);
                    pass = p.pass;
                }
                raw.push((p.pass - pass) as u8);
                raw.extend_from_slice(&p.magnitude.to_le_bytes());
                raw.extend_from_slice(&p.bin.to_le_bytes());
                pass = p.pass;
            }
            int(&mut out, 0x60030040 + b as u32);
            int(&mut out, raw.len() as u32);
            let pad = (4 - raw.len() % 4) % 4;
            out.extend(raw);
            out.extend(std::iter::repeat_n(0, pad));
        }
        let size = out.len() as u32 - 48;
        out[8..12].copy_from_slice(&size.to_le_bytes());
        out[52..56].copy_from_slice(&size.to_le_bytes());
        let crc = crc32(&out[8..]);
        out[4..8].copy_from_slice(&crc.to_le_bytes());
        out
    }
}

/// The CRC32 checksum (the zip/PNG one), bit by bit: the signature is a few kilobytes, so speed doesn't matter.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB88320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_standard() {
        assert_eq!(crc32(b"123456789"), 0xCBF43926);
    }

    #[test]
    fn signature_of_a_tone_has_a_valid_header_and_peaks() {
        let pcm: Vec<i16> = (0..RATE * 3).map(|i| ((i as f64 * 0.2).sin() * 8000.0 + (i as f64 * 0.05).sin() * 6000.0) as i16).collect();
        let uri = signature(&pcm);
        let b64 = uri.strip_prefix("data:audio/vnd.shazam.sig;base64,").unwrap();
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        assert_eq!(&bytes[..4], &0xcafe2580u32.to_le_bytes());
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), crc32(&bytes[8..]));
        assert!(bytes.len() > 56, "a steady tone still leaves peaks"); // 0.2 rad/sample = 509 Hz, 0.05 = 127 Hz
    }

    /// The real thing, over the network: LC_SONG = a raw 16 kHz mono 16-bit file of a known song.
    /// cargo test --release -- --ignored shazam
    #[test]
    #[ignore]
    fn shazam_names_a_real_song() {
        let raw = std::fs::read(std::env::var("LC_SONG").expect("set LC_SONG")).unwrap();
        let pcm: Vec<i16> = raw.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        let answer = ask(&signature(&pcm[..pcm.len().min(RATE * 8)]), 8000).unwrap();
        println!("{} - {} at {}", answer["track"]["subtitle"], answer["track"]["title"], answer["matches"][0]["offset"]);
        assert!(answer["track"]["title"].is_string());
    }

    /// The app's own path: 48 kHz stereo float (what WASAPI loopback gives) -> mono -> audio::Downsample -> 16 kHz.
    /// LC_SONG48 = a raw 48 kHz stereo f32 file of a known song.
    #[test]
    #[ignore]
    fn shazam_names_a_song_through_the_downsampler() {
        let raw = std::fs::read(std::env::var("LC_SONG48").expect("set LC_SONG48")).unwrap();
        let mut down = crate::audio::Downsample::new(48000);
        let pcm: Vec<i16> = raw
            .chunks_exact(8)
            .filter_map(|b| {
                let (l, r) = (f32::from_le_bytes(b[..4].try_into().unwrap()), f32::from_le_bytes(b[4..].try_into().unwrap()));
                down.push((l + r) / 2.0)
            })
            .map(|x| (x.clamp(-1.0, 1.0) * 32767.0) as i16)
            .collect();
        let answer = ask(&signature(&pcm[..RATE * 6]), 6000).unwrap();
        println!("{} - {} at {}", answer["track"]["subtitle"], answer["track"]["title"], answer["matches"][0]["offset"]);
        assert!(answer["track"]["title"].is_string());
    }
}
