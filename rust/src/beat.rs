//! Finds the beat of what the speakers play (its tempo, and when the last beat was) so the screen can pulse with it.
//! Python twin: lyric_constellation/beat.py.
//!  1. Cut the last 8 seconds into short overlapping frames and find how much NEW sound starts in each one
//!     (a drum hit = a sudden jump in loudness, especially in the bass): the "onset strength".
//!  2. A beat repeats, so that signal looks like itself shifted by one beat. Try every shift between 60 and 180
//!     beats per minute and keep the best match ("autocorrelation"). That gives the tempo.
//!  3. Slide a comb with that spacing over the signal; where its teeth hit the most sound is where the beats are.
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::audio::{hanning, rfft_mag, rfftfreq, rms, RATE};
use crate::lock;
use crate::media::Shared;

const FRAME: usize = 1024; // samples per analysis frame (64 ms)
const HOP: usize = 512; // samples between the starts of two frames (they overlap by half)
const SECONDS: usize = 8; // how much recent sound each estimate uses
/// Seconds the sound takes to reach your ears after being captured; raise it if the pulse lands early.
pub const LAG: f64 = 0.03;

pub struct Analysis {
    pub bpm: f64,
    pub ago: f64,  // seconds from the end of the sound back to the last beat
    pub conf: f64, // 0..1
}

/// Autocorrelation: how well x matches itself shifted by each lag (numpy's correlate(x, x, "full")[len-1:]).
pub fn autocorrelate(x: &[f64]) -> Vec<f64> {
    (0..x.len()).map(|lag| x.iter().zip(&x[lag..]).map(|(a, b)| a * b).sum()).collect()
}

/// Mono samples -> tempo, phase and confidence. None if the sound is (almost) silent or too short.
pub fn analyze(x: &[f32]) -> Option<Analysis> {
    if x.len() < FRAME {
        return None;
    }
    let n_frames = (x.len() - FRAME) / HOP + 1;
    if n_frames < 64 || rms(x) < 1e-4 {
        return None;
    }

    // Step 1: onset strength.
    let window = hanning(FRAME);
    let mags: Vec<Vec<f64>> =
        (0..n_frames).map(|i| rfft_mag(&x[i * HOP..i * HOP + FRAME], &window, FRAME).into_iter().map(|m| m + 1e-9).collect()).collect();
    let mean = mags.iter().flatten().sum::<f64>() / (mags.len() * mags[0].len()) as f64;
    let log_mag: Vec<Vec<f64>> = mags.iter().map(|row| row.iter().map(|m| (m / mean).ln_1p()).collect()).collect();
    // kicks and bass carry the beat: count them 3x
    let gain: Vec<f64> = rfftfreq(FRAME).iter().map(|&f| if f < 200.0 { 3.0 } else { 1.0 }).collect();
    let mut onset: Vec<f64> = log_mag
        .windows(2)
        .map(|w| w[1].iter().zip(&w[0]).zip(&gain).map(|((now, before), g)| (now - before).max(0.0) * g).sum())
        .collect(); // only sound getting louder counts
    let onset_mean = onset.iter().sum::<f64>() / onset.len() as f64;
    onset.iter_mut().for_each(|v| *v -= onset_mean);

    // Step 2: tempo, by autocorrelation.
    let ac = autocorrelate(&onset);
    if ac[0] <= 0.0 {
        return None;
    }
    let ac: Vec<f64> = ac.iter().map(|v| v / ac[0]).collect();
    let fps = RATE as f64 / HOP as f64; // frames per second
    let lags = (fps / 3.0) as usize..((fps as usize + 1).min(ac.len() - 1)); // 60-180 beats a minute
    // A tempo and its double fit almost equally well; gently prefer the one nearer 120 BPM.
    let prefer = |lag: usize| (-0.5 * (lag as f64 / fps / 0.5).log2().powi(2)).exp();
    let k = lags.fold(None, |best: Option<usize>, l| match best {
        Some(b) if ac[b] * prefer(b) >= ac[l] * prefer(l) => Some(b),
        _ => Some(l),
    })?;
    // The true beat length is usually between two whole frames: fit a parabola through the 3 points around the best.
    let (a, b, c) = (ac[k - 1], ac[k], ac[k + 1]);
    let curve = a - 2.0 * b + c;
    let period = k as f64 + if curve < 0.0 { 0.5 * (a - c) / curve } else { 0.0 };

    // Step 3: phase. For each offset from the end, add up the onset strength where a comb of beats lands.
    let last = onset.len() - 1;
    let beats: Vec<f64> = (0..(last as f64 / period).ceil() as usize).map(|i| i as f64 * period).collect();
    let score: Vec<f64> = (0..=period as usize)
        .map(|offset| {
            let end = last as f64 - offset as f64;
            beats.iter().filter(|&&t| t <= end).map(|t| onset[(end - t).round_ties_even() as usize]).sum()
        })
        .collect();
    let best_offset = score.iter().enumerate().fold(0, |best, (i, &s)| if s > score[best] { i } else { best });
    let best = last - best_offset; // the frame of the most recent beat
    let at = (best + 1) * HOP + FRAME / 2; // the sample where that frame's sound starts

    Some(Analysis {
        bpm: 60.0 * fps / period,
        ago: ((x.len() as f64 - at as f64) / RATE as f64).max(0.0),
        conf: b.clamp(0.0, 1.0),
    })
}

/// The latest beat estimate, kept in player.beat.
pub struct Beat {
    pub bpm: f64,
    pub conf: f64,
    pub energy: f64,
    pub n: u64,
    pub at: Instant, // the moment of the last beat
}

/// Re-estimates the beat once a second while a song plays and keeps the latest result in player.beat.
pub struct BeatListener {
    player: Shared,
    buf: Vec<f32>,         // the last SECONDS of sound
    track_id: Option<u64>, // the song the sound in buf belongs to
    peak: f64,             // this song's loudest moment so far, to measure energy against
    count: u64,            // estimates so far (the page uses it to spot a new one)
    logged: Option<u64>,   // the song whose tempo we already wrote to the log
}

impl BeatListener {
    pub fn new(player: Shared) -> Self {
        BeatListener { player, buf: vec![], track_id: None, peak: 0.0, count: 0, logged: None }
    }

    pub fn hear(&mut self, block: &[f32]) {
        let (track_id, playing) = {
            let p = lock(&self.player);
            (p.track_id, p.playing)
        };
        // A new song or a pause: the old beat means nothing now, start over.
        if Some(track_id) != self.track_id || !playing {
            self.buf.clear();
            self.track_id = Some(track_id);
            self.peak = 0.0;
            lock(&self.player).beat = None;
            if !playing {
                return;
            }
        }

        self.buf.extend_from_slice(block);
        let too_old = self.buf.len().saturating_sub(SECONDS * RATE);
        self.buf.drain(..too_old); // keep only the last 8 s
        if self.buf.len() < 4 * RATE {
            return; // wait for at least 4 s of sound
        }

        let Some(got) = analyze(&self.buf) else {
            lock(&self.player).beat = None;
            return;
        };

        // Energy: how loud the last 2 s are compared with this song's loudest, so the volume knob doesn't matter.
        let level = rms(&self.buf[self.buf.len() - 2 * RATE..]);
        self.peak = level.max(self.peak * 0.995);
        self.count += 1;

        if self.buf.len() == SECONDS * RATE && self.logged != Some(track_id) {
            self.logged = Some(track_id); // log once per song, from a full 8 s
            log::info!("beat: {:.0} BPM, confidence {:.2} (no pulse below 0.3)", got.bpm, got.conf);
        }

        let r = |x: f64, digits: i32| (x * 10f64.powi(digits)).round() / 10f64.powi(digits);
        lock(&self.player).beat = Some(Beat {
            bpm: r(got.bpm, 2),
            conf: r(got.conf, 3),
            energy: if self.peak > 0.0 { r(level / self.peak, 3) } else { 0.0 },
            n: self.count,
            at: Instant::now() - Duration::from_secs_f64(got.ago) + Duration::from_secs_f64(LAG),
        });
    }
}

/// Seconds since `at` (negative if it's still to come).
fn secs_since(at: Instant) -> f64 {
    let now = Instant::now();
    match now.checked_duration_since(at) {
        Some(d) => d.as_secs_f64(),
        None => -(at - now).as_secs_f64(),
    }
}

/// player.beat -> what the page gets. The page and Rust don't share a clock, so instead of the moment of the
/// last beat the page gets how long ago it was ("ago").
pub fn for_ui(beat: &Option<Beat>) -> Value {
    match beat {
        None => Value::Null,
        Some(b) => json!({"bpm": b.bpm, "conf": b.conf, "energy": b.energy, "n": b.n, "ago": secs_since(b.at)}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::noise;
    use crate::media::Player;
    use std::sync::{Arc, Mutex};

    /// Kick-drum clicks at `bpm` over faint noise, and the click times.
    fn clicks(bpm: f64, secs: usize) -> (Vec<f32>, Vec<f64>) {
        let mut x = noise(1, 0.002, RATE * secs);
        let at: Vec<f64> = (0..).map(|i| 0.2 + i as f64 * 60.0 / bpm).take_while(|&t| t < secs as f64).collect();
        for &t in &at {
            let i = (t * RATE as f64) as usize;
            for j in 0..800.min(x.len() - i) {
                let k = j as f64;
                x[i + j] += ((std::f64::consts::TAU * 80.0 * k / RATE as f64).sin() * (-k / 150.0).exp()) as f32;
            }
        }
        (x, at)
    }

    #[test]
    fn beat_finds_tempo_and_phase() {
        for bpm in [75.0, 90.0, 120.0, 140.0, 170.0] {
            let (x, at) = clicks(bpm, 8);
            let got = analyze(&x).unwrap();
            assert!((got.bpm - bpm).abs() < 3.0 && got.conf > 0.3, "{bpm}: {} {}", got.bpm, got.conf);
            let last = x.len() as f64 / RATE as f64 - got.ago;
            assert!(at.iter().any(|t| (t - last).abs() < 0.05), "{bpm}: the last beat should land on a click");
        }
    }

    #[test]
    fn beat_stays_quiet_without_a_beat() {
        assert!(analyze(&vec![0.0; RATE * 8]).is_none());
        assert!(analyze(&vec![0.0; RATE]).is_none()); // too short
        assert!(analyze(&noise(2, 0.2, RATE * 8)).unwrap().conf < 0.3);
        let (x, _) = clicks(120.0, 8);
        let quiet: Vec<f32> = x.iter().map(|v| v * 0.05).collect();
        let (a, b) = (analyze(&x).unwrap(), analyze(&quiet).unwrap()); // the volume changes nothing
        assert!((a.bpm - b.bpm).abs() < 0.5 && (a.ago - b.ago).abs() < 0.04);
    }

    #[test]
    fn beat_listener_follows_the_song_and_pauses() {
        let p = Arc::new(Mutex::new(Player::default()));
        (p.lock().unwrap().track_id, p.lock().unwrap().playing) = (1, true);
        let mut l = BeatListener::new(p.clone());
        let (x, _) = clicks(120.0, 6);
        for i in 0..6 {
            l.hear(&x[i * RATE..(i + 1) * RATE]);
        }
        let ui = for_ui(&p.lock().unwrap().beat);
        let (bpm, energy) = (ui["bpm"].as_f64().unwrap(), ui["energy"].as_f64().unwrap());
        assert!((bpm - 120.0).abs() < 3.0 && 0.0 < energy && energy <= 1.0);
        assert!(ui.get("at").is_none() && ui["ago"].as_f64().unwrap() >= -LAG);
        p.lock().unwrap().track_id = 2; // a new song: the old beat is forgotten at once
        l.hear(&x[..RATE]);
        assert!(p.lock().unwrap().beat.is_none() && l.buf.len() == RATE);
        p.lock().unwrap().playing = false;
        l.hear(&x[..RATE]);
        assert!(p.lock().unwrap().beat.is_none() && l.buf.is_empty() && l.count >= 1);
        assert!(for_ui(&None).is_null());
    }
}
