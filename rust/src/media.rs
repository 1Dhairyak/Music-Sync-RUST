//! Finds out what Windows is playing, and keeps it in the `Player` that the screen reads.
//! Python twin: lyric_constellation/media.py (winrt there; Microsoft's `windows` crate here).
//!
//! Windows' "media controls" (the box with the song title that pops up when you change the volume) are told the song
//! by Spotify, YouTube Music and browsers: title, artist, position, cover. No login to any music service.
//!
//! The main loop is watch(): 4 times a second it asks Windows what's playing. When the song changes it starts
//! load_track() for the new song on its own thread; otherwise it keeps the clock in step with the player's position.
//! Python cancels the old song's task; here each thread carries its song's track_id and stops writing once it changes.
//!
//! If no player reports anything (some browsers don't), shazam.rs listens to the speakers and asks Shazam.
//!
//! Sections: 1. Player (the shared state) · 2. the main loop · 3. a new song · 4. asking Windows.
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::Serialize;
use serde_json::Value;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionMediaProperties as Props, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamReference};

use crate::beat::Beat;
use crate::lock;
use crate::lyrics::{clean, cover_url, fetch_lyrics, words_for, Lyrics, Word, JUNK};
use crate::mood::SongMood;
use crate::shazam::recognize;

const BROWSERS: [&str; 6] = ["chrome", "msedge", "firefox", "brave", "opera", "vivaldi"];
pub const IDLE: &str = "Play something on Spotify, YouTube or YouTube Music";
const NO_LYRICS: &str = "No synced lyrics found for this song";
const LISTENING: &str = "Listening to identify the song…";

// ---------- 1. Player: the current song and its clock (everything else writes here; the page reads it) ----------

/// What the page draws.
#[derive(Serialize, Clone, Default)]
pub struct Track {
    pub id: u64,
    pub title: String,
    pub artist: String,
    pub art: Option<String>,
    pub words: Vec<Word>,
}

/// The current song and where we are in it. The clock: a position and the moment it was stored.
/// Song time "now" = that position plus the time since (when playing), so the words move smoothly.
pub struct Player {
    pub track_id: u64, // goes up by one for every new song
    pub rev: u64,      // goes up whenever `track` changes, so the page knows to fetch it again
    pub track: Track,
    pub status: String, // a message for the screen ("Finding lyrics…"), or "" when all is well

    pub pos: f64,
    pub clock_set_at: Instant,
    pub playing: bool,
    pub timed: bool, // the position comes from the player itself (exact)

    pub lyrics: Option<Lyrics>,
    pub last_heard: Option<Instant>, // when we last tried to identify the song by sound
    pub mood: Option<SongMood>,
    pub beat: Option<Beat>,
    pub levels: Option<Value>,

    // The player we follow, so the seek bar can ask it to jump.
    pub session: Option<Session>,
    pub dur: Option<f64>,
    pub can_seek: bool,
    pub seeking_until: Instant, // ignore the player's own position until then (it lags after a seek)
}

pub type Shared = Arc<Mutex<Player>>;

impl Default for Player {
    fn default() -> Self {
        let now = Instant::now();
        Player {
            track_id: 0,
            rev: 0,
            track: Track::default(),
            status: IDLE.into(),
            pos: 0.0,
            clock_set_at: now,
            playing: false,
            timed: false,
            lyrics: None,
            last_heard: None,
            mood: None,
            beat: None,
            levels: None,
            session: None,
            dur: None,
            can_seek: false,
            seeking_until: now,
        }
    }
}

impl Player {
    pub fn shared() -> Shared {
        Arc::new(Mutex::new(Player::default()))
    }

    /// Where a seek to `sec` lands (kept inside the song), or None if the player can't seek.
    fn seek_target(&self, sec: f64) -> Option<f64> {
        let dur = self.dur.filter(|_| self.session.is_some() && self.can_seek)?;
        Some(sec.clamp(0.0, dur))
    }

    /// Ask the player to jump to `sec` seconds. Its reported position lags, so watch() ignores it for 1.5 s.
    pub fn seek(&mut self, sec: f64) {
        let Some(sec) = self.seek_target(sec) else { return };
        if let Some(s) = &self.session {
            let _ = s.TryChangePlaybackPositionAsync((sec * 10_000_000.0) as i64); // Windows counts in 100 ns units
        }
        self.set_clock(sec, self.playing);
        self.seeking_until = Instant::now() + Duration::from_millis(1500);
    }

    pub fn set_clock(&mut self, pos: f64, playing: bool) {
        self.pos = pos;
        self.clock_set_at = Instant::now();
        self.playing = playing;
    }

    /// The song position right now, in seconds.
    pub fn now(&self) -> f64 {
        if self.playing {
            self.pos + self.clock_set_at.elapsed().as_secs_f64()
        } else {
            self.pos
        }
    }

    fn since_heard(&self) -> f64 {
        self.last_heard.map_or(f64::INFINITY, |t| t.elapsed().as_secs_f64())
    }

    /// Same words, better times (the learner heard them). The page moves them without laying the screen out again.
    pub fn retime(&mut self, words: Vec<Word>) {
        self.track.words = words;
        self.rev += 1;
    }

    /// Put a song (or a new version of it: better cover, lyrics found) on screen.
    pub fn publish(&mut self, title: &str, artist: &str, art: Option<String>, words: Vec<Word>, status: &str, lyrics: Option<Lyrics>) {
        self.rev += 1;
        self.track = Track { id: self.track_id, title: title.into(), artist: artist.into(), art, words };
        self.status = status.into();

        // A new song gets a fresh mood; publishing the same song again keeps what was heard of it.
        if self.mood.as_ref().is_none_or(|m| m.track_id != self.track_id) {
            self.mood = Some(SongMood::new(self.track_id));
        }
        let mood = self.mood.as_mut().unwrap();
        mood.name = format!("{artist} - {title}");
        if let Some(l) = &lyrics {
            if mood.lyrics_score.is_none() {
                mood.set_lyrics(&l.lrc);
            }
        }
        self.lyrics = lyrics;
    }
}

/// Run f on the player only if song `id` is still the current one. False = a newer song took over: stop.
fn still(player: &Shared, id: u64, f: impl FnOnce(&mut Player)) -> bool {
    let mut p = lock(player);
    if p.track_id != id {
        return false;
    }
    f(&mut p);
    true
}

// ---------- 2. the main loop: watch what Windows is playing ----------

/// Run watch() until the app closes. If it fails, say so on screen (details in the log).
pub fn run_watch(player: Shared) {
    if let Err(e) = watch(&player) {
        log::error!("media watcher: {e}");
        lock(&player).status = "Media watcher crashed, see the log".into();
    }
}

/// The song on screen: from a player (app, title, artist), or identified by sound (artist, title).
#[derive(Clone, PartialEq)]
enum Key {
    App(String, String, String),
    Sound(String, String),
}

fn watch(player: &Shared) -> windows::core::Result<()> {
    let manager = Manager::RequestAsync()?.get()?;
    let mut key: Option<Key> = None;
    let mut listener: Option<thread::JoinHandle<Option<Key>>> = None; // identifying by listening

    loop {
        thread::sleep(Duration::from_millis(250));
        let infos: Vec<Info> = match manager.GetSessions().and_then(|ss| ss.into_iter().map(|s| read_session(&s)).collect()) {
            Ok(infos) => infos,
            Err(_) => continue, // a player closed while we were reading it
        };

        // Follow the player that is playing; if none is, the first one.
        let cur = infos.iter().find(|i| i.playing).or(infos.first());
        let mut p = lock(player);
        p.timed = cur.is_some_and(|c| c.pos.is_some());
        (p.session, p.dur, p.can_seek) = match cur {
            Some(c) => (Some(c.session.clone()), c.dur, c.can_seek),
            None => (None, None, false),
        };

        let Some(cur) = cur.filter(|c| !c.title.is_empty() || c.playing) else {
            // No player reports anything (e.g. Chrome with media-key handling off): identify by sound instead.
            if matches!(key, Some(Key::App(..))) {
                key = None; // a player's song was on screen: clear it
                p.track_id += 1;
                p.publish("", "", None, vec![], IDLE, None);
                p.set_clock(0.0, false);
            }
            if listener.as_ref().is_some_and(|h| h.is_finished()) {
                key = listener.take().unwrap().join().unwrap_or(None);
            }
            // Trade-off: listens again every 20 s to catch song changes and pauses; a pause shows up to 20 s late
            if listener.is_none() && p.since_heard() >= 20.0 {
                let (pl, k) = (player.clone(), key.clone());
                listener = Some(thread::spawn(move || from_sound(&pl, k)));
            }
            continue;
        };

        listener = None; // a player reports a song: stop listening (its thread sees the new track_id and stays quiet)
        let new_key = Key::App(cur.app.clone(), cur.title.clone(), cur.artist.clone());
        if key.as_ref() != Some(&new_key) {
            // A new song: start loading it (the old song's loader stops writing once track_id moves on).
            key = Some(new_key);
            p.track_id += 1;
            p.set_clock(cur.pos.unwrap_or(0.0), cur.playing);
            let (pl, id, c) = (player.clone(), p.track_id, cur.clone());
            thread::spawn(move || load_track(&pl, id, c));
        } else if Instant::now() < p.seeking_until {
            // we just jumped: the player hasn't caught up yet, so don't trust its position
        } else if let Some(pos) = cur.pos {
            p.set_clock(pos, cur.playing); // same song: follow the player's position
        } else {
            let now = p.now(); // this player gives no position: keep counting
            p.set_clock(now, cur.playing);
        }
    }
}

// ---------- 3. a new song: find its lyrics, cover and position ----------

/// A new song started: show its title at once, then find its lyrics and a sharp cover, and if Windows gives no
/// position (some browsers), ask Shazam where in the song we are.
fn load_track(player: &Shared, id: u64, cur: Info) {
    let from_browser = BROWSERS.iter().any(|b| cur.app.to_lowercase().contains(b));
    let (artist, title) = clean(&cur.title, &cur.artist, from_browser);

    // 1. Show the title and the player's own thumbnail straight away.
    let mut art = cur.props.Thumbnail().and_then(|t| read_thumb(&t)).ok();
    if !still(player, id, |p| p.publish(&title, &artist, art.clone(), vec![], "Finding lyrics…", None)) {
        return;
    }

    // 2. Lyrics and a sharp cover (the full, uncleaned title finds the right version of the cover).
    let mut lyrics = None;
    if !title.is_empty() {
        lyrics = fetch_lyrics(&artist, &title, cur.dur);
        art = cover_url(&artist, &JUNK.replace_all(&cur.title, "")).or(art);
        if lyrics.is_none() && !still(player, id, |p| p.publish(&title, &artist, art.clone(), vec![], &p.status.clone(), None)) {
            return;
        }
    }
    if let Some(ly) = &lyrics {
        let words = words_for(ly);
        if !still(player, id, |p| p.publish(&ly.title, &ly.artist, art.clone(), words, "", Some(ly.clone()))) {
            return;
        }
        if cur.pos.is_some() {
            return; // we know the song and the position: nothing left to find out
        }
    }

    // 3. Ask Shazam: for the song (no lyrics found under this title) or for the position (no timeline).
    // Trade-off: one Shazam try per song, at most every 30 s; add retries if songs get missed
    if lock(player).since_heard() < 30.0 {
        still(player, id, |p| {
            if p.status.is_empty() && lyrics.is_none() {
                p.status = NO_LYRICS.into();
            }
        });
        return;
    }
    loop {
        // wait until it's actually playing, or Shazam would hear silence
        let (current, playing) = {
            let p = lock(player);
            (p.track_id == id, p.playing)
        };
        if !current {
            return;
        }
        if playing {
            break;
        }
        thread::sleep(Duration::from_millis(500));
    }
    still(player, id, |p| {
        if lyrics.is_none() {
            p.status = LISTENING.into();
        }
        p.last_heard = Some(Instant::now());
    });
    let Some(heard) = recognize() else {
        if lyrics.is_none() {
            still(player, id, |p| p.status = NO_LYRICS.into());
        }
        return;
    };

    still(player, id, |p| p.set_clock(heard.pos, true)); // only used when Windows gives no position
    if lyrics.is_none() {
        let lyrics = fetch_lyrics(&heard.artist, &heard.title, None);
        let words = lyrics.as_ref().map(words_for).unwrap_or_default();
        let status = if lyrics.is_some() { "" } else { NO_LYRICS };
        still(player, id, |p| p.publish(&heard.title, &heard.artist, art.or(heard.cover), words, status, lyrics));
    }
}

/// No player reports anything: identify the song by listening.
/// `key` is what's on screen now; returns the key of what's on screen afterwards.
fn from_sound(player: &Shared, key: Option<Key>) -> Option<Key> {
    let id = {
        let mut p = lock(player);
        p.last_heard = Some(Instant::now());
        if key.is_none() {
            p.status = LISTENING.into();
        }
        p.track_id
    };

    let Some(heard) = recognize() else {
        // silence or an unknown song: freeze the words until we hear something again
        still(player, id, |p| {
            let now = p.now();
            p.set_clock(now, false);
            if key.is_none() {
                p.status = IDLE.into();
            }
        });
        return key;
    };

    still(player, id, |p| p.set_clock(heard.pos, true));
    let new_key = Key::Sound(heard.artist.clone(), heard.title.clone());
    if key.as_ref() != Some(&new_key) {
        // a different song from last time
        let mut new_id = 0;
        let ok = still(player, id, |p| {
            p.track_id += 1;
            new_id = p.track_id;
            p.publish(&heard.title, &heard.artist, heard.cover.clone(), vec![], "Finding lyrics…", None);
        });
        if !ok {
            return key;
        }
        let cover = cover_url(&heard.artist, &heard.title).or(heard.cover);
        let (artist, title) = clean(&heard.title, &heard.artist, false);
        let lyrics = fetch_lyrics(&artist, &title, None);
        let words = lyrics.as_ref().map(words_for).unwrap_or_default();
        let status = if lyrics.is_some() { "" } else { NO_LYRICS };
        still(player, new_id, |p| p.publish(&heard.title, &heard.artist, cover, words, status, lyrics));
    }
    Some(new_key)
}

// ---------- 4. asking Windows (Shazam is in shazam.rs) ----------

/// One media player ("session"): what it's playing.
#[derive(Clone)]
struct Info {
    app: String,
    title: String,
    artist: String,
    playing: bool,
    pos: Option<f64>,
    dur: Option<f64>,
    props: Props, // has the cover thumbnail, read once the song is new
    session: Session,
    can_seek: bool,
}

/// Windows' clock (100 ns units since 1601) right now.
fn windows_now() -> i64 {
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (unix.as_nanos() / 100) as i64 + 11_644_473_600 * 10_000_000
}

fn read_session(s: &Session) -> windows::core::Result<Info> {
    let props = s.TryGetMediaPropertiesAsync()?.get()?;
    let timeline = s.GetTimelineProperties()?;
    let info = s.GetPlaybackInfo()?;
    let playing = info.PlaybackStatus()? == Status::Playing;

    let duration = timeline.EndTime()?.Duration as f64 / 1e7;
    let mut pos = None;
    if duration > 0.0 {
        // some browsers report no timeline at all
        let mut p = timeline.Position()?.Duration as f64 / 1e7;
        if playing {
            // The player only updates its position every few seconds. Add the time since its last update.
            p += (windows_now() - timeline.LastUpdatedTime()?.UniversalTime) as f64 / 1e7;
        }
        pos = Some(p.min(duration));
    }

    Ok(Info {
        app: s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default(),
        title: props.Title()?.to_string(),
        artist: props.Artist()?.to_string(),
        playing,
        pos,
        dur: (duration > 0.0).then_some(duration),
        session: s.clone(),
        can_seek: info.Controls()?.IsPlaybackPositionEnabled()?,
        props,
    })
}

/// The player's small cover picture -> a "data:" URL the page can show directly.
fn read_thumb(r: &IRandomAccessStreamReference) -> windows::core::Result<String> {
    let stream = r.OpenReadAsync()?.get()?;
    let size = stream.Size()? as u32;
    let reader = DataReader::CreateDataReader(&stream)?;
    reader.LoadAsync(size)?.get()?;
    let mut buf = vec![0u8; size as usize];
    reader.ReadBytes(&mut buf)?;
    let kind = stream.ContentType()?.to_string();
    let kind = if kind.is_empty() { "image/png".into() } else { kind };
    Ok(format!("data:{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(buf)))
}

/// --probe: print every media player Windows knows about, once a second. Useful when a player isn't picked up.
pub fn probe() {
    let manager = Manager::RequestAsync().and_then(|a| a.get()).expect("Windows media controls");
    loop {
        for s in manager.GetSessions().into_iter().flatten() {
            let Ok(i) = read_session(&s) else { continue };
            let position = match (i.pos, i.dur) {
                (Some(p), Some(d)) => format!("{p:6.1}/{d:.0}s"),
                _ => "no timeline".into(),
            };
            let app: String = i.app.chars().take(38).collect();
            println!("{app:<38} {} {position:<14} {} | {}", if i.playing { "PLAY " } else { "pause" }, i.artist, i.title);
        }
        println!("{}", "-".repeat(72));
        thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_stays_in_range_and_needs_a_player() {
        let mut p = Player::default();
        assert_eq!(p.seek_target(30.0), None); // no player yet: nothing happens
        p.seek(30.0);
        assert!(p.now() < 1.0);
        let manager = Manager::RequestAsync().and_then(|a| a.get());
        // A real session only exists while something plays; the range logic is the same either way.
        p.dur = Some(200.0);
        p.can_seek = true;
        if let Some(s) = manager.ok().and_then(|m| m.GetCurrentSession().ok()) {
            p.session = Some(s);
            assert_eq!(p.seek_target(42.5), Some(42.5));
            assert_eq!(p.seek_target(9999.0), Some(200.0));
            assert_eq!(p.seek_target(-5.0), Some(0.0));
            p.can_seek = false;
            assert_eq!(p.seek_target(7.0), None);
        }
    }
}
