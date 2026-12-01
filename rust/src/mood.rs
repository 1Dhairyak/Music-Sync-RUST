//! Decides how emotional (calm) a song is, from its lyrics and from how it sounds, so the screen can calm down
//! for ballads. Python twin: lyric_constellation/mood.py. Same trained weights (mood_model.json, built into the exe).
//!   - lyrics model: which words the song uses, and how densely they are sung;
//!   - sound model:  brightness, drums, how regular the beat is, how much the loudness swells (none change with volume).
//! A third step joins the two scores; the more of the song has been heard, the more the sound counts.
//! Every score is a "logit" (log-odds): 0 = 50/50, positive = emotional, negative = lively.
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

use crate::audio::{hanning, rfft_mag, rfftfreq, RATE};
use crate::beat::autocorrelate;
use crate::lock;
use crate::lyrics::parse_lrc;
use crate::media::Shared;

const FRAME: usize = 1024; // samples per analysis frame
const HOP: usize = 512; // samples between frame starts
const WINDOW: usize = 10; // seconds of sound per measurement
const TRUST: f64 = 20.0; // seconds of sound after which the sound counts fully
pub const N_FEATURES: usize = 8; // centroid, flatness, bass, treble, onsets, flux, beat, dynamics
pub type Features = [f64; N_FEATURES];

#[derive(Deserialize)]
struct Linear {
    b: f64,
    w: Vec<f64>,
    mean: Vec<f64>,
    std: Vec<f64>,
}

impl Linear {
    /// b + the weighted sum of the inputs, each scaled like the training data was.
    fn score(&self, x: &[f64]) -> f64 {
        self.b + self.w.iter().zip(x).zip(self.mean.iter().zip(&self.std)).map(|((w, x), (m, s))| w * (x - m) / s).sum::<f64>()
    }
}

#[derive(Deserialize)]
struct LyricsModel {
    vocab: HashMap<String, f64>,
    #[serde(flatten)]
    density: Linear,
}

#[derive(Deserialize)]
struct Fuse {
    wl: f64,
    wa: f64,
    b: f64,
}

#[derive(Deserialize)]
struct Model {
    lyrics: LyricsModel,
    audio: Linear,
    fuse: Fuse,
}

static MODEL: LazyLock<Model> =
    LazyLock::new(|| serde_json::from_str(include_str!("../../lyric_constellation/mood_model.json")).expect("mood_model.json"));

/// A word: letters (Hindi/Punjabi vowel signs stay inside their word).
static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:[^\W\d_]|[ऀ-෿])+").unwrap());

// ---------- lyrics ----------

/// The different words of a song, lowercase, apostrophes dropped ("don't" -> "dont").
fn tokens(lrc: &str) -> HashSet<String> {
    static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[^\]]*\]|<[^>]*>|'").unwrap());
    let text = TAGS.replace_all(lrc, "").to_lowercase();
    TOKEN.find_iter(&text).map(|m| m.as_str().to_string()).collect()
}

/// [words per second while singing, words per line, share of lines that repeat an earlier line].
/// Ballads are sparse; party songs are dense and built on a repeated hook. None if there are too few lines.
fn density(lrc: &str) -> Option<[f64; 3]> {
    let lines: Vec<(f64, String)> = parse_lrc(lrc).into_iter().filter(|(_, body)| !body.trim().is_empty()).collect();
    if lines.len() < 4 {
        return None;
    }
    // Time spent singing: the gaps between lines, but a gap over 8 s is an instrumental part, so it counts as 8.
    let sung: f64 = lines.windows(2).map(|w| (w[1].0 - w[0].0).min(8.0)).sum();
    let words = lines[..lines.len() - 1].iter().map(|(_, b)| b.split_whitespace().count()).sum::<usize>() as f64;
    let simple: Vec<String> =
        lines.iter().map(|(_, b)| TOKEN.find_iter(&b.to_lowercase()).map(|m| m.as_str()).collect::<Vec<_>>().join(" ")).collect();
    let repeats = simple.iter().enumerate().filter(|(i, l)| !l.is_empty() && simple[..*i].contains(l)).count() as f64;
    let n = lines.len() as f64;
    Some([words / sung.max(1.0), words / (n - 1.0), repeats / n])
}

/// The lyrics model's score (log-odds that the song is emotional), or None without enough lyrics.
pub fn lyric_logit(lrc: &str) -> Option<f64> {
    let d = density(lrc)?;
    let m = &MODEL.lyrics;
    // Each known word adds its weight ("heart" pushes up, "party" down), then the density numbers add theirs.
    Some(tokens(lrc).iter().map(|w| m.vocab.get(w).unwrap_or(&0.0)).sum::<f64>() + m.density.score(&d))
}

// ---------- sound ----------

fn mean(x: impl IntoIterator<Item = f64>) -> f64 {
    let (sum, n) = x.into_iter().fold((0.0, 0), |(s, n), v| (s + v, n + 1));
    sum / n.max(1) as f64
}

/// A stretch of mono music -> its features, or None if it is (almost) silent.
/// Every feature is a ratio or a shape, so the playback volume doesn't change it.
pub fn audio_features(x: &[f32]) -> Option<Features> {
    if x.len() < FRAME || (x.len() - FRAME) / HOP + 1 < 16 {
        return None;
    }
    let n_frames = (x.len() - FRAME) / HOP + 1;
    let window = hanning(FRAME);

    // Loudness of each windowed frame; skip the near-silent ones.
    let rms: Vec<f64> = (0..n_frames)
        .map(|i| (x[i * HOP..i * HOP + FRAME].iter().zip(&window).map(|(&s, w)| (s as f64 * w).powi(2)).sum::<f64>() / FRAME as f64).sqrt())
        .collect();
    let max_rms = rms.iter().cloned().fold(0.0, f64::max);
    let loud: Vec<usize> = (0..n_frames).filter(|&i| rms[i] > (max_rms * 0.03).max(1e-5)).collect();
    if loud.len() < 16 {
        return None;
    }

    // How much of each pitch is in each loud frame.
    let mag: Vec<Vec<f64>> =
        loud.iter().map(|&i| rfft_mag(&x[i * HOP..i * HOP + FRAME], &window, FRAME).into_iter().map(|m| m + 1e-9).collect()).collect();
    let freqs = rfftfreq(FRAME);
    let power: Vec<Vec<f64>> = mag.iter().map(|r| r.iter().map(|m| m * m).collect()).collect();
    let total: Vec<f64> = power.iter().map(|r| r.iter().sum()).collect();
    let mag_mean = mean(mag.iter().flatten().cloned());
    let log_mag: Vec<Vec<f64>> = mag.iter().map(|r| r.iter().map(|m| (m / mag_mean).ln_1p()).collect()).collect();
    // How much new sound starts each frame, relative to how much is playing.
    let flux: Vec<f64> = log_mag.windows(2).map(|w| w[1].iter().zip(&w[0]).map(|(a, b)| (a - b).max(0.0)).sum()).collect();
    let level = mean(log_mag.iter().map(|r| r.iter().sum::<f64>())) + 1e-9;
    let flux_rel: Vec<f64> = flux.iter().map(|f| f / level).collect();
    let flux_mean = mean(flux.iter().cloned());
    let flux_norm: Vec<f64> = flux.iter().map(|f| f / (flux_mean + 1e-9)).collect();
    // Real hits only: a local peak in flux that is well above average.
    let peaks = (1..flux_norm.len().saturating_sub(1))
        .filter(|&j| {
            let m = flux_norm[j];
            m > 1.6 && flux_rel[j] > 0.06 && m >= flux_norm[j - 1] && m > flux_norm[j + 1]
        })
        .count();
    let flux_rel_mean = mean(flux_rel.iter().cloned());
    let percussive = (flux_rel_mean / 0.1).min(1.0); // a soft pad has no beat to be regular about

    // Beat regularity: how well the flux matches itself shifted by one beat (60-200 beats a minute).
    let centered: Vec<f64> = flux.iter().map(|f| f - flux_mean).collect();
    let ac = autocorrelate(&centered);
    let (lo, hi) = ((0.3 * RATE as f64 / HOP as f64) as usize, (RATE as f64 / HOP as f64) as usize);
    let seconds = loud.len() as f64 * HOP as f64 / RATE as f64;

    let share = |keep: &dyn Fn(f64) -> bool| {
        mean(power.iter().zip(&total).map(|(r, t)| r.iter().zip(&freqs).filter(|(_, &f)| keep(f)).map(|(p, _)| p).sum::<f64>() / t))
    };
    let mut centroids: Vec<f64> = power.iter().zip(&total).map(|(r, t)| r.iter().zip(&freqs).map(|(p, f)| p * f).sum::<f64>() / t).collect();
    centroids.sort_by(f64::total_cmp);
    let mid = centroids.len() / 2;
    let median = if centroids.len() % 2 == 1 { centroids[mid] } else { (centroids[mid - 1] + centroids[mid]) / 2.0 };
    let loud_rms: Vec<f64> = loud.iter().map(|&i| rms[i]).collect();
    let rms_mean = mean(loud_rms.iter().cloned());
    let rms_std = mean(loud_rms.iter().map(|r| (r - rms_mean).powi(2))).sqrt();

    Some([
        median / (RATE as f64 / 2.0),                                                                       // brightness
        mean(mag.iter().map(|r| mean(r.iter().map(|m| m.ln())).exp() / mean(r.iter().cloned()))),          // noisy vs tonal
        share(&|f| f < 250.0),                                                                              // bass
        share(&|f| f > 4000.0),                                                                             // treble
        peaks as f64 / seconds,                                                                             // hits per second
        flux_rel_mean,                                                                                      // percussive overall
        if ac.len() > hi { percussive * ac[lo..hi].iter().cloned().fold(f64::MIN, f64::max) / (ac[0] + 1e-9) } else { 0.0 }, // beat
        rms_std / (rms_mean + 1e-9),                                                                        // swells and drops
    ])
}

/// A long recording -> the features of each WINDOW-second stretch of it (silent stretches left out).
#[cfg(test)]
fn windows(x: &[f32]) -> Vec<Features> {
    let step = WINDOW * RATE;
    let end = (x.len() as isize - step as isize / 2).max(1) as usize;
    (0..end).step_by(step).filter_map(|i| audio_features(&x[i..(i + step).min(x.len())])).collect()
}

/// Several feature sets -> the average of each feature (None if empty).
pub fn mean_features(ws: &[Features]) -> Option<Features> {
    (!ws.is_empty()).then(|| std::array::from_fn(|k| mean(ws.iter().map(|w| w[k]))))
}

/// The sound model's score (log-odds that the song is emotional), or None.
pub fn audio_logit(feats: Option<Features>) -> Option<f64> {
    feats.map(|f| MODEL.audio.score(&f))
}

/// Score -> probability between 0 and 1.
pub fn sigmoid(z: f64) -> f64 {
    1.0 / (1.0 + (-z.clamp(-30.0, 30.0)).exp())
}

/// Probability the song is emotional. At first only the lyrics decide; as `heard` seconds of sound come in,
/// the joined (lyrics + sound) model takes over, fully after TRUST seconds.
pub fn fuse(lyrics_score: Option<f64>, sound_score: Option<f64>, heard: f64) -> Option<f64> {
    match (lyrics_score, sound_score) {
        (None, None) => None,
        (Some(l), None) => Some(sigmoid(l)),
        (None, Some(s)) => Some(sigmoid(s)),
        (Some(l), Some(s)) => {
            let f = &MODEL.fuse;
            let joined = f.wl * l + f.wa * s + f.b;
            let trust = (heard / TRUST).min(1.0);
            Some(sigmoid((1.0 - trust) * l + trust * joined))
        }
    }
}

/// The mood of the song on screen: its lyrics' score and the sound heard of it so far.
pub struct SongMood {
    pub track_id: u64,
    pub name: String, // "Artist - Title", for the log
    pub lyrics_score: Option<f64>,
    pub sound_windows: Vec<Features>,
    pub heard: f64, // seconds of sound heard
    logged: i32,    // the last stage written to the log
    pub choice: String, // the notch's auto / calm / lively; every new song starts on auto
}

impl SongMood {
    pub fn new(track_id: u64) -> Self {
        SongMood { track_id, name: String::new(), lyrics_score: None, sound_windows: vec![], heard: 0.0, logged: -1, choice: "auto".into() }
    }

    pub fn set_lyrics(&mut self, lrc: &str) {
        self.lyrics_score = lyric_logit(lrc);
    }

    pub fn add(&mut self, feats: Features, secs: f64) {
        self.sound_windows.push(feats);
        self.heard += secs;
    }

    /// How calm the song is, 0..1 (None when there's nothing to go on yet).
    pub fn value(&mut self) -> Option<f64> {
        let sound_score = audio_logit(mean_features(&self.sound_windows));
        let p = fuse(self.lyrics_score, sound_score, self.heard)?;
        // Write to the log once when the lyrics are scored, and again once the sound is trusted.
        let stage = (self.heard >= TRUST) as i32 + self.lyrics_score.is_some() as i32;
        if stage != self.logged {
            self.logged = stage;
            let show = |s: Option<f64>| s.map_or("-".into(), |z| format!("{:.2}", sigmoid(z)));
            log::info!("mood: {} lyrics {} sound {} ({:.0} s) -> calm {p:.2}", self.name, show(self.lyrics_score), show(sound_score), self.heard);
        }
        Some(p)
    }
}

/// Measures every WINDOW seconds of what the speakers play and adds it to player.mood while a song plays.
pub struct MoodListener {
    player: Shared,
    buf: Vec<f32>,     // 2-second blocks collected so far
    blocks: usize,
    mood: Option<u64>, // the song (SongMood.track_id) they belong to
}

impl MoodListener {
    pub fn new(player: Shared) -> Self {
        MoodListener { player, buf: vec![], blocks: 0, mood: None }
    }

    pub fn hear(&mut self, block: &[f32]) {
        {
            let p = lock(&self.player);
            let current = p.mood.as_ref().map(|m| m.track_id);
            if current != self.mood || !p.playing {
                // new song or paused: start a fresh window
                (self.buf, self.blocks, self.mood) = (vec![], 0, current);
                return;
            }
        }
        self.buf.extend_from_slice(block);
        self.blocks += 1;
        if self.blocks * 2 >= WINDOW {
            if let Some(feats) = audio_features(&self.buf) {
                let mut p = lock(&self.player);
                if let Some(m) = p.mood.as_mut().filter(|m| Some(m.track_id) == self.mood) {
                    m.add(feats, (self.blocks * 2) as f64);
                }
            }
            (self.buf, self.blocks) = (vec![], 0);
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::audio::noise;
    use crate::media::Player;
    use std::f64::consts::TAU;
    use std::sync::{Arc, Mutex};

    const R: usize = RATE;

    fn pad_and_beat() -> (Vec<f32>, Vec<f32>) {
        let t = |i: usize| i as f64 / R as f64;
        let pad: Vec<f32> = (0..R * 12)
            .map(|i| ((0.3 * (TAU * 220.0 * t(i)).sin() + 0.2 * (TAU * 330.0 * t(i)).sin()) * (0.8 + 0.2 * (TAU * 0.2 * t(i)).sin())) as f32)
            .collect();
        let mut beat: Vec<f32> = (0..R * 12).map(|i| (0.1 * (TAU * 440.0 * t(i)).sin()) as f32).collect();
        let hat = noise(0, 0.3, 600 * 24);
        for (n, k) in (0..24).map(|n| (n, n as f64 * 0.5)) {
            // kick and hi-hat at 120 bpm
            let (i, j) = ((k * R as f64) as usize, ((k + 0.25) * R as f64) as usize);
            for d in 0..2000.min(beat.len() - i) {
                beat[i + d] += ((TAU * 60.0 * d as f64 / R as f64).sin() * (-(d as f64) / 400.0).exp()) as f32;
            }
            for d in 0..600.min(beat.len().saturating_sub(j)) {
                beat[j + d] += hat[n * 600 + d] * (-(d as f64) / 100.0).exp() as f32;
            }
        }
        (pad, beat)
    }

    fn close(a: &Features, b: &Features) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() <= 1e-5 + 1e-3 * y.abs())
    }

    #[test]
    fn sound_features_ignore_volume_and_tell_pads_from_beats() {
        let (pad, beat) = pad_and_beat();
        let scaled = |x: &[f32], k: f32| x.iter().map(|v| v * k).collect::<Vec<_>>();
        let fp = mean_features(&windows(&pad)).unwrap();
        let fb = mean_features(&windows(&beat)).unwrap();
        assert!(close(&fp, &mean_features(&windows(&scaled(&pad, 0.1))).unwrap()));
        assert!(close(&fb, &mean_features(&windows(&scaled(&beat, 0.05))).unwrap()));
        let (onsets, flux, regular) = (4, 5, 6);
        assert!(fp[onsets] < 0.5 && 2.0 < fb[onsets], "{} {}", fp[onsets], fb[onsets]); // a pad has no hits; the beat ~4 a second
        assert!(fp[flux] < fb[flux] && fp[regular] < fb[regular]);
        assert!(audio_features(&vec![0.0; R * 3]).is_none()); // silence
    }

    pub fn sad() -> String {
        ["I cry alone tonight", "tears fall since you left me", "my heart is broken I miss you", "the empty room still holds your goodbye",
         "I wait for you in the rain", "lonely nights remember your love"]
            .iter().enumerate().map(|(i, l)| format!("[00:{:02}.00]{l}", 10 + 6 * i)).collect::<Vec<_>>().join("\n")
    }

    fn party() -> String {
        ["put your hands up everybody dance with me tonight", "turn the music up the party just started baby",
         "shake it on the floor we gonna do it all night long", "the DJ play my song come on let me see you move",
         "shots up let's go we celebrate tonight", "jump jump everybody in the club put your hands up"]
            .iter().enumerate().map(|(i, l)| format!("[00:{:02}.00]{l}", 10 + 2 * i)).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn shipped_model_reads_lyrics_the_right_way() {
        let (zs, zp) = (lyric_logit(&sad()).unwrap(), lyric_logit(&party()).unwrap());
        assert!(zs > 0.0 && 0.0 > zp && sigmoid(zs) > 0.6 && sigmoid(zp) < 0.4);
        assert!(lyric_logit("").is_none() && lyric_logit("[00:01.00]hi").is_none()); // too little to judge
    }

    #[test]
    fn fusion_starts_on_lyrics_and_trusts_the_sound_once_heard() {
        assert_eq!(fuse(None, None, 0.0), None);
        assert_eq!(fuse(Some(2.0), None, 0.0), Some(sigmoid(2.0)));
        assert_eq!(fuse(None, Some(-1.0), 5.0), Some(sigmoid(-1.0)));
        assert_eq!(fuse(Some(2.0), Some(-3.0), 0.0), Some(sigmoid(2.0))); // nothing heard yet: lyrics only
        let (early, late) = (fuse(Some(2.0), Some(-3.0), 6.0).unwrap(), fuse(Some(2.0), Some(-3.0), 60.0).unwrap());
        assert!(0.0 < late && late < early && early < sigmoid(2.0));
    }

    #[test]
    fn player_keeps_one_mood_per_song() {
        let mut p = Player::default();
        p.track_id = 1;
        p.publish("Song", "Artist", None, vec![], "Finding lyrics…", None);
        p.mood.as_mut().unwrap().add([0.1; N_FEATURES], 10.0);
        let lyrics = crate::lyrics::Lyrics { lrc: sad(), ..Default::default() };
        p.publish("Song", "Artist", None, vec![], "", Some(lyrics)); // lyrics arrive later: same song, sound kept
        let m = p.mood.as_ref().unwrap();
        assert!(m.track_id == 1 && m.heard == 10.0 && m.lyrics_score.is_some());
        p.track_id = 2;
        p.publish("Other", "Artist", None, vec![], "", None);
        let m = p.mood.as_mut().unwrap();
        assert!(m.track_id == 2 && m.heard == 0.0 && m.value().is_none());
    }

    #[test]
    fn mood_listener_measures_ten_second_windows() {
        let p = Arc::new(Mutex::new(Player::default()));
        {
            let mut q = p.lock().unwrap();
            (q.track_id, q.playing) = (1, true);
            q.publish("Song", "Artist", None, vec![], "", None);
        }
        let mut l = MoodListener::new(p.clone());
        let tone: Vec<f32> = (0..R * 2).map(|i| (0.3 * (TAU * 220.0 * i as f64 / R as f64).sin()) as f32).collect();
        for _ in 0..6 {
            l.hear(&tone); // the first block only notices the new song
        }
        let q = p.lock().unwrap();
        let m = q.mood.as_ref().unwrap();
        assert!(m.heard == 10.0 && m.sound_windows.len() == 1);
    }
}
