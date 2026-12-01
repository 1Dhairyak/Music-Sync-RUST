//! Records what the speakers play, and measures it for the bars around the album cover.
//! Python twin: lyric_constellation/audio.py (soundcard + numpy there; cpal + rustfft here).
//!
//! Several parts of the app want to hear the music (mood, beat, the bars). Instead of each one opening the sound
//! device, one `Speakers` records it and passes the sound on to each of them.
//! "Loopback" recording captures what goes OUT of the speakers, not what comes in through a microphone.
//! The sound arrives as numbers between -1 and 1 ("samples"), RATE of them per second, one channel.
use std::cell::RefCell;
use std::error::Error;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Arc, LazyLock};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rustfft::{num_complex::Complex, Fft, FftPlanner};
use serde_json::json;

use crate::lock;
use crate::media::Shared;

/// Samples per second we analyse at (enough for music analysis, and cheap).
pub const RATE: usize = 16000;
/// Samples handed out at a time (0.1 s); listeners get whole multiples of this.
const STEP: usize = RATE / 10;

type Listener = Box<dyn FnMut(&[f32]) + Send>;

/// Records the speakers on one thread and gives each listener the sound in the block size it asked for.
/// A listener runs on this recording thread, so it must be quick.
#[derive(Default)]
pub struct Speakers {
    listeners: Vec<(usize, Listener, Vec<f32>)>, // (samples wanted, the listener, its pile so far)
}

impl Speakers {
    /// Register a listener: f(samples) is called with every `seconds` of sound, right after it was played.
    pub fn listen(&mut self, seconds: f64, f: impl FnMut(&[f32]) + Send + 'static) {
        let size = (seconds * 10.0).round() as usize * STEP;
        self.listeners.push((size, Box::new(f), Vec::with_capacity(size)));
    }

    /// One new STEP of sound: add it to each listener's pile, and call the listener when its pile is full.
    pub fn feed(&mut self, block: &[f32]) {
        for (size, f, buf) in &mut self.listeners {
            buf.extend_from_slice(block);
            if buf.len() >= *size {
                // a bug in one listener must never stop the others (the panic is logged by main's hook)
                let _ = catch_unwind(AssertUnwindSafe(|| f(buf)));
                buf.clear();
            }
        }
    }

    /// Record forever (runs on its own thread). If the output device changes or disappears, recording fails:
    /// wait 5 seconds and open whatever the default speaker is now.
    pub fn run(mut self) {
        loop {
            if let Err(e) = self.record() {
                log::error!("speakers: {e}");
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    }

    fn record(&mut self) -> Result<(), Box<dyn Error>> {
        let device = cpal::default_host().default_output_device().ok_or("no speaker")?;
        let config = device.default_output_config()?;
        if config.sample_format() != cpal::SampleFormat::F32 {
            return Err(format!("speaker format {} (only float is supported)", config.sample_format()).into());
        }
        let channels = config.channels() as usize;
        let mut down = Downsample::new(config.sample_rate().0 as usize);

        // cpal calls us on its own thread; pass the sound over a channel to this one.
        let (tx, rx) = mpsc::channel::<Result<Vec<f32>, String>>();
        let tx_err = tx.clone();
        // An input stream on an output device = loopback (WASAPI).
        let stream = device.build_input_stream(
            &config.into(),
            move |data: &[f32], _: &_| drop(tx.send(Ok(data.to_vec()))),
            move |e| drop(tx_err.send(Err(e.to_string()))),
            None,
        )?;
        stream.play()?;

        let mut block = Vec::with_capacity(STEP);
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(data)) => {
                    for frame in data.chunks(channels) {
                        let mono = frame.iter().sum::<f32>() / channels as f32; // left and right averaged
                        if let Some(x) = down.push(mono) {
                            block.push(x);
                            if block.len() == STEP {
                                self.feed(&block);
                                block.clear();
                            }
                        }
                    }
                }
                Ok(Err(e)) => return Err(e.into()),
                // Windows sends nothing while nothing plays: that's 0.1 s of silence.
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    block.clear();
                    self.feed(&[0.0; STEP]);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("recording stopped".into()),
            }
        }
    }
}

/// The device's rate (usually 48000) -> RATE: each output sample is the average of the input samples in its slot.
// Trade-off: box-filter resampling; fine for levels/beat/mood. A sinc resampler (rubato) if Whisper needs cleaner sound.
pub(crate) struct Downsample {
    in_rate: usize,
    phase: usize,
    sum: f32,
    n: u32,
}

impl Downsample {
    pub(crate) fn new(in_rate: usize) -> Self {
        Downsample { in_rate, phase: 0, sum: 0.0, n: 0 }
    }

    pub(crate) fn push(&mut self, x: f32) -> Option<f32> {
        self.sum += x;
        self.n += 1;
        self.phase += RATE;
        if self.phase < self.in_rate {
            return None;
        }
        self.phase -= self.in_rate;
        let y = self.sum / self.n as f32;
        (self.sum, self.n) = (0.0, 0);
        Some(y)
    }
}

// ---------- FFT helpers (numpy's hanning / rfft / rfftfreq), shared with beat.rs and mood.rs ----------

pub fn hanning(n: usize) -> Vec<f64> {
    (0..n).map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64).cos()).collect()
}

/// |rfft(x * window, n)|: how much of each of the n/2+1 pitches is in x (zero-padded to n samples).
pub fn rfft_mag(x: &[f32], window: &[f64], n: usize) -> Vec<f64> {
    thread_local!(static PLANNER: RefCell<FftPlanner<f64>> = RefCell::new(FftPlanner::new()));
    let fft: Arc<dyn Fft<f64>> = PLANNER.with(|p| p.borrow_mut().plan_fft_forward(n));
    let mut buf = vec![Complex::new(0.0, 0.0); n];
    for (b, (&s, &w)) in buf.iter_mut().zip(x.iter().zip(window)) {
        b.re = s as f64 * w;
    }
    fft.process(&mut buf);
    buf[..n / 2 + 1].iter().map(|c| c.norm()).collect()
}

/// The pitch (Hz) of each rfft bin.
pub fn rfftfreq(n: usize) -> Vec<f64> {
    (0..=n / 2).map(|i| i as f64 * RATE as f64 / n as f64).collect()
}

pub fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|&v| v as f64 * v as f64).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

// ---------- levels: how loud each part of the sound is right now, for the bars around the cover ----------
//
// The sound is split into BANDS frequency ranges, from deep bass (45 Hz) to high treble (7500 Hz), spaced evenly to
// the ear (each one a fixed musical interval wider than the last), using an FFT.

pub const BANDS: usize = 24;
/// FFT size: each 50 ms is padded with silence to this, so even the narrow bass bands get an FFT bin of their own.
const FRAME: usize = 2048;
/// Decibels between "silent" and "full bar".
const RANGE: f64 = 30.0;

/// The first FFT bin of each band, and one past its last (at least 1 bin).
static EDGES: LazyLock<Vec<(usize, usize)>> = LazyLock::new(|| {
    let freqs = rfftfreq(FRAME);
    let edge = |i: usize| {
        let hz = 45.0 * (7500.0f64 / 45.0).powf(i as f64 / BANDS as f64);
        freqs.partition_point(|&f| f < hz) // numpy's searchsorted
    };
    (0..BANDS).map(|i| (edge(i), edge(i + 1).max(edge(i) + 1))).collect()
});

/// Mono samples -> the loudness of each of the BANDS frequency ranges, in decibels.
pub fn bands(x: &[f32]) -> [f64; BANDS] {
    let mag = rfft_mag(x, &hanning(x.len()), FRAME);
    let mut out = [0.0; BANDS];
    for (o, &(lo, hi)) in out.iter_mut().zip(EDGES.iter()) {
        let power: f64 = mag[lo..hi].iter().map(|m| m * m).sum::<f64>() / (hi - lo) as f64;
        *o = 10.0 * (power + 1e-12).log10(); // to decibels; the tiny number avoids log(0)
    }
    out
}

/// Turns each 0.1 s of sound into two frames of 24 bar heights (0 to 1), stored in player.levels.
/// Each band is compared with its own recent loudest moment, so the treble bars move as much as the bass bars,
/// and the bars look the same at any volume.
pub struct Levels {
    player: Shared,
    peak: Option<[f64; BANDS]>, // the recent loudest level of each band (slowly forgotten)
    count: u64,                 // blocks so far; the page uses it to tell new levels from ones it already has
}

impl Levels {
    pub fn new(player: Shared) -> Self {
        Levels { player, peak: None, count: 0 }
    }

    pub fn hear(&mut self, block: &[f32]) {
        let playing = lock(&self.player).playing;
        let mut frames = vec![];
        for half in block.chunks(block.len().div_ceil(2)) {
            // two 50 ms halves, so the bars update 20 times a second
            if !playing || rms(half) < 1e-4 {
                frames.push(vec![0.0; BANDS]);
                continue;
            }
            let db = bands(half);
            // Keep the louder of "now" and "the old peak minus a little" (forgets 2 dB a second).
            let peak = match self.peak {
                None => db,
                Some(old) => std::array::from_fn(|i| db[i].max(old[i] - 0.1)),
            };
            self.peak = Some(peak);
            // An almost silent band isn't stretched to full height: no reference is more than 18 dB under the loudest.
            let top = peak.iter().cloned().fold(f64::MIN, f64::max);
            let heights = (0..BANDS).map(|i| {
                let reference = peak[i].max(top - 18.0);
                (((db[i] - reference + RANGE) / RANGE).clamp(0.0, 1.0) * 100.0).round() / 100.0
            });
            frames.push(heights.collect());
        }
        self.count += 1;
        lock(&self.player).levels = Some(json!({"n": self.count, "bands": frames}));
    }
}

/// Seeded Gaussian noise for tests (numpy's rng.normal stand-in).
#[cfg(test)]
pub fn noise(seed: u64, sigma: f64, n: usize) -> Vec<f32> {
    let mut s = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s >> 11) as f64 / (1u64 << 53) as f64
    };
    (0..n).map(|_| (sigma * (-2.0 * (next() + 1e-12).ln()).sqrt() * (std::f64::consts::TAU * next()).cos()) as f32).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::Player;
    use std::sync::Mutex;

    fn sine(hz: f64, amp: f64, n: usize) -> Vec<f32> {
        (0..n).map(|i| (amp * (std::f64::consts::TAU * hz * i as f64 / RATE as f64).sin()) as f32).collect()
    }

    #[test]
    fn speakers_gives_each_listener_its_block_size_and_survives_a_bad_one() {
        let (a, b) = (Arc::new(Mutex::new(vec![])), Arc::new(Mutex::new(vec![])));
        let mut s = Speakers::default();
        let a2 = a.clone();
        s.listen(0.5, move |x| a2.lock().unwrap().push(x.len()));
        let b2 = b.clone();
        s.listen(1.0, move |x| b2.lock().unwrap().push(x.len()));
        s.listen(0.1, |_| panic!("a broken listener"));
        for _ in 0..10 {
            s.feed(&[0.0; 1600]);
        }
        assert_eq!(*a.lock().unwrap(), [8000, 8000]);
        assert_eq!(*b.lock().unwrap(), [16000]);
    }

    #[test]
    fn downsample_48k_keeps_a_tone() {
        let mut d = Downsample::new(48000);
        let input: Vec<f32> = (0..48000).map(|i| (std::f64::consts::TAU * 440.0 * i as f64 / 48000.0).sin() as f32).collect();
        let out: Vec<f32> = input.into_iter().filter_map(|x| d.push(x)).collect();
        assert_eq!(out.len(), RATE);
        assert!((rms(&out) - 0.707).abs() < 0.02);
    }

    #[test]
    fn levels_follow_the_sound_not_the_volume() {
        let p = Arc::new(Mutex::new(Player::default()));
        p.lock().unwrap().playing = true;
        let mut lv = Levels::new(p.clone());
        let bands = |p: &Shared| -> Vec<Vec<f64>> { serde_json::from_value(lock(p).levels.as_ref().unwrap()["bands"].clone()).unwrap() };
        let max = |v: &[f64]| v.iter().cloned().fold(0.0, f64::max);
        for _ in 0..20 {
            lv.hear(&sine(80.0, 0.3, 1600)); // a bass note: the low bands fill up, the treble stays down
        }
        let b = bands(&p);
        assert!(b.len() == 2 && b[0].len() == BANDS);
        assert!(max(&b[1][..4]) > 0.8 && max(&b[1][BANDS - 6..]) < 0.2);
        let quiet = sine(80.0, 0.03, 1600); // 20 dB quieter: the bars dip...
        lv.hear(&quiet);
        let m = max(&bands(&p)[1]);
        assert!(0.2 < m && m < 0.5, "{m}");
        for _ in 0..110 {
            lv.hear(&quiet); // ...and fill again within about 10 s
        }
        assert!(max(&bands(&p)[1]) > 0.9);
        p.lock().unwrap().playing = false;
        lv.hear(&sine(80.0, 0.3, 1600)); // paused: flat
        assert_eq!(bands(&p), vec![vec![0.0; BANDS]; 2]);
    }
}
