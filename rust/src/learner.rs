//! Learns the real moment each word is sung, by listening. Python twin: lyric_constellation/learner.py.
//!
//! The lyrics site (LRCLIB) only tells us when each LINE starts, not each word, so at first the app guesses the
//! word times. While an English song plays, this file:
//!  1. collects ~30 seconds of what the speakers play,
//!  2. gives it to Whisper (speech recognition, whisper.cpp on the CPU; faster-whisper in Python), which writes
//!     down the words it hears and when,
//!  3. matches those words against the lyrics (lyrics::match_heard),
//!  4. saves the matched times in the lyrics cache file (the same file and format as the Python app).
//! The next time the song plays (or the chorus comes round again), the words follow the singing exactly.
use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::thread;

use serde_json::{json, Value};
use whisper_rs::{DtwMode, DtwModelPreset, DtwParameters, FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState};

use crate::audio::RATE;
use crate::lyrics::{match_heard, parse_lrc, words_for, Lyrics, WORD_TAG};
use crate::media::{Player, Shared};
use crate::{lock, read_json, write_json, DATA};

const BLOCK: f64 = 0.5; // seconds of sound per piece we get from Speakers
const CHUNK: f64 = 30.0; // seconds of sound per Whisper job
/// Whisper small.en, 8-bit: the model the Python app uses (there int8 in CTranslate2's format, here whisper.cpp's).
const MODEL: &str = "ggml-small.en-q8_0.bin";
const MODEL_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.en-q8_0.bin";

/// A recording waiting for Whisper: the song it belongs to, and where in the song it starts.
struct Job {
    track_id: u64,
    lyrics: Lyrics,
    start: f64,
    audio: Vec<f32>,
}

/// Records stretches of a song and has Whisper find its word times.
pub struct Learner {
    player: Shared,
    jobs: SyncSender<Job>,   // recordings waiting for Whisper (at most 3, so memory stays small)
    buf: Vec<Vec<f32>>,      // the pieces of the recording in progress
    buffer_start: f64,       // the song time (seconds) where that recording starts
    track: Option<u64>,      // the song being recorded
    lyrics: Option<Lyrics>,  // its lyrics
}

impl Learner {
    /// Start learning. Whisper is slow, so it gets a thread of its own.
    pub fn start(player: Shared) -> Learner {
        let (jobs, inbox) = sync_channel(3);
        let p = player.clone();
        thread::spawn(move || work(&p, inbox));
        Learner { player, jobs, buf: vec![], buffer_start: 0.0, track: None, lyrics: None }
    }

    /// The song worth listening to right now, or None. Only when: the music plays, we know the exact position,
    /// the lyrics are cached, they are English (plain ASCII), and they don't already come with word times.
    fn wanted(p: &Player) -> Option<u64> {
        let l = p.lyrics.as_ref()?;
        (p.playing && p.timed && l.file.is_some() && l.lrc.is_ascii() && !WORD_TAG.is_match(&l.lrc)).then_some(p.track_id)
    }

    /// Called with every half second of sound. Adds it to the recording, and sends the recording to Whisper when
    /// it is full, or when it must stop (pause, jump in the song, or a new song).
    pub fn hear(&mut self, block: &[f32]) {
        let (now, current) = {
            let p = lock(&self.player);
            (p.now(), Self::wanted(&p)) // song time at the end of this block
        };
        let n = self.buf.len();

        // Does this block carry straight on from the recording we have? (same song, and no jump in time)
        let expected_now = self.buffer_start + (n + 1) as f64 * BLOCK;
        let continues = n > 0 && current == self.track && (now - expected_now).abs() < 0.3;
        let full = n as f64 * BLOCK >= CHUNK;

        if n > 0 && (!continues || full) {
            if n as f64 * BLOCK >= 8.0 {
                // under 8 s is too short for Whisper to be useful
                if let (Some(track_id), Some(lyrics)) = (self.track, self.lyrics.clone()) {
                    // Whisper is behind: skip this stretch, a later play will fill it in
                    let _ = self.jobs.try_send(Job { track_id, lyrics, start: self.buffer_start, audio: self.buf.concat() });
                }
            }
            // Keep the last 2 s when carrying on, so a word cut in half at the edge is heard whole next time.
            let keep = if continues { self.buf.split_off(n.saturating_sub(4)) } else { vec![] };
            self.buffer_start += (n - keep.len()) as f64 * BLOCK;
            self.buf = keep;
        }

        if let Some(id) = current {
            if self.buf.is_empty() {
                // a new recording starts with this block
                self.buffer_start = now - BLOCK;
                self.track = Some(id);
                self.lyrics = lock(&self.player).lyrics.clone();
            }
            self.buf.push(block.to_vec());
        }
    }
}

/// The Whisper thread: takes recordings one at a time, forever. The model is loaded on first use.
fn work(player: &Shared, inbox: Receiver<Job>) {
    let mut whisper: Option<(WhisperState, i32)> = None; // the model, and its end-of-text token
    for job in inbox {
        if whisper.is_none() {
            match load() {
                Ok(w) => whisper = Some(w),
                Err(e) => {
                    log::error!("learner: {e}");
                    continue;
                }
            }
        }
        let (state, eot) = whisper.as_mut().unwrap();
        match transcribe(state, *eot, &job.audio) {
            Ok(words) => {
                // Each heard word with its time in the song (Whisper's times count from the recording's start).
                let heard: Vec<(f64, String)> = words.into_iter().map(|(t, w)| (job.start + t, w)).collect();
                let end = job.start + job.audio.len() as f64 / RATE as f64;
                let got = match_heard(&parse_lrc(&job.lyrics.lrc), &heard, job.start, end);
                if !got.is_empty() {
                    save(player, &job, &got);
                }
            }
            Err(e) => log::error!("learner: {e}"),
        }
    }
}

/// Load Whisper (downloading the model the first time) with DTW word timing, the method faster-whisper uses too.
fn load() -> Result<(WhisperState, i32), Box<dyn Error>> {
    let path = DATA.join("models").join(MODEL);
    if !path.exists() {
        download(&path)?;
    }
    whisper_rs::install_logging_hooks(); // keep whisper.cpp's own chatter out of the console
    let mut params = WhisperContextParameters::default();
    params.dtw_parameters(DtwParameters { mode: DtwMode::ModelPreset { model_preset: DtwModelPreset::SmallEn }, ..Default::default() });
    let ctx = WhisperContext::new_with_params(&path, params)?;
    let eot = ctx.token_eot();
    Ok((ctx.create_state()?, eot))
}

/// Download the model to a .part file, then move it into place, so a broken download is never used.
fn download(path: &Path) -> Result<(), Box<dyn Error>> {
    log::info!("learner: downloading the Whisper model (264 MB) to {}", path.display());
    fs::create_dir_all(path.parent().unwrap())?;
    let part = PathBuf::from(format!("{}.part", path.display()));
    let mut body = ureq::get(MODEL_URL).call()?.into_body().into_reader();
    std::io::copy(&mut body, &mut fs::File::create(&part)?)?;
    fs::rename(part, path)?;
    Ok(())
}

/// 16 kHz mono sound -> the words Whisper heard, each with the second (from the sound's start) it begins.
pub fn transcribe(state: &mut WhisperState, eot: i32, audio: &[f32]) -> Result<Vec<(f64, String)>, Box<dyn Error>> {
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_language(Some("en"));
    params.set_n_threads(4);
    params.set_no_context(true); // each recording on its own, like condition_on_previous_text=False
    params.set_token_timestamps(true);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_print_special(false);
    state.full(params, audio)?;

    // Whisper hears pieces of words ("tokens"); a piece starting with a space begins a new word.
    // A token's DTW time (t_dtw) is where it ENDS, so a word starts where the token before it ended
    // (measured: this matches faster-whisper's word starts to within 10 ms).
    let mut words: Vec<(f64, String)> = vec![];
    let mut prev_end: Option<i64> = None;
    for segment in state.as_iter() {
        for k in 0..segment.n_tokens() {
            let Some(token) = segment.get_token(k) else { continue };
            let data = token.token_data();
            if data.id >= eot {
                continue; // markers such as [_BEG_] and <|endoftext|>, not words
            }
            let text = token.to_str_lossy()?;
            let start = match prev_end {
                Some(end) if data.t_dtw >= 0 => end,
                _ => data.t0, // the first word, or no DTW: whisper.cpp's own token start
            };
            prev_end = (data.t_dtw >= 0).then_some(data.t_dtw);
            let t = start as f64 / 100.0; // Whisper counts in 10 ms
            match words.last_mut() {
                Some(word) if !text.starts_with(' ') => word.1.push_str(&text),
                _ => words.push((t, text.trim().to_string())),
            }
        }
    }
    Ok(words)
}

/// Add the newly learned word times to the song's cache file, and update the screen if it's still playing.
fn save(player: &Shared, job: &Job, got: &BTreeMap<usize, f64>) {
    let Some(file) = &job.lyrics.file else { return };
    let mut data: Value = read_json(file).unwrap_or_else(|| json!({}));
    for (index, seconds) in got {
        data["learned"][index.to_string()] = json!(seconds); // JSON keys must be text
    }
    if let Err(e) = write_json(file, &data) {
        log::error!("learner: {e}");
    }
    let total = data["learned"].as_object().map_or(0, |m| m.len());
    log::info!("learned {} word times for {} - {} ({total} so far)", got.len(), job.lyrics.artist, job.lyrics.title);

    let mut p = lock(player);
    if p.track_id != job.track_id {
        return;
    }
    let Some(lyrics) = p.lyrics.as_mut() else { return };
    lyrics.learned.extend(got.iter().map(|(i, t)| (i.to_string(), *t)));
    let words = words_for(lyrics);
    p.retime(words);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn learner_sends_whisper_chunks_of_what_it_hears() {
        let player = Player::shared();
        {
            let mut p = lock(&player);
            (p.playing, p.timed) = (true, true);
            let lrc = "[00:01.00]hello there".to_string();
            p.lyrics = Some(Lyrics { file: Some("x.json".into()), lrc, artist: "A".into(), title: "T".into(), ..Default::default() });
        }
        let (jobs, inbox) = sync_channel(3);
        let mut l = Learner { player: player.clone(), jobs, buf: vec![], buffer_start: 0.0, track: None, lyrics: None };
        for i in 1..=62 {
            // 31 s of half-second blocks
            {
                let mut p = lock(&player);
                (p.pos, p.clock_set_at) = (i as f64 * BLOCK, Instant::now());
            }
            l.hear(&[0.0; RATE / 2]);
        }
        let job = inbox.try_recv().unwrap();
        assert!(job.start.abs() < 0.01 && job.audio.len() == 30 * RATE && job.lyrics.title == "T");
        assert!(l.buf.len() < 10); // the chunk left the buffer, a 2 s overlap stayed
    }

    /// The real thing: LC_SONG = raw 16 kHz mono 16-bit audio, LC_AT = the song second it starts at.
    /// Needs the model in %APPDATA%\LyricConstellation\models. cargo test --release -- --ignored whisper --nocapture
    #[test]
    #[ignore]
    fn whisper_hears_the_words_of_a_real_song() {
        let raw = fs::read(std::env::var("LC_SONG").expect("set LC_SONG")).unwrap();
        let audio: Vec<f32> = raw.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect();
        let at: f64 = std::env::var("LC_AT").unwrap().parse().unwrap();
        let lyrics = crate::lyrics::fetch_lyrics("Charlie Puth", "How Long", None).unwrap();
        let (mut state, eot) = load().unwrap();
        let t = Instant::now();
        let words = transcribe(&mut state, eot, &audio).unwrap();
        let secs = t.elapsed().as_secs_f64();
        let heard: Vec<(f64, String)> = words.into_iter().map(|(t, w)| (at + t, w)).collect();
        let end = at + audio.len() as f64 / RATE as f64;
        let got = match_heard(&parse_lrc(&lyrics.lrc), &heard, at, end);
        println!("whisper: {:.1} s for {:.0} s of sound; heard {} words, matched {}", secs, end - at, heard.len(), got.len());
        println!("MATCHED {}", serde_json::to_string(&got).unwrap());
        assert!(got.len() >= 10);
    }
}
