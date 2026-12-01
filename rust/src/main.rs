// No console window in the release build (like pythonw / the PyInstaller exe). The CLI modes attach to the parent's.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Lyric Constellation in Rust: the starting point. Python twin: lyric_constellation/__init__.py + __main__.py.
//!
//!   lyric-constellation             live: follows Spotify / YouTube / YouTube Music through Windows' media controls
//!   lyric-constellation --demo [s]  plays the first song in songs.txt on a pretend clock, starting at s seconds
//!   lyric-constellation --preload   downloads lyrics for every song in songs.txt into the cache
//!   lyric-constellation --probe     prints what Windows reports for every media player, once a second
//!   lyric-constellation --version   prints the version
//!
//! The parts, one file each, same names as the Python files:
//!   media.rs   what Windows is playing, kept in the shared `Player`
//!   lyrics.rs  time-stamped lyrics and when each word is sung
//!   window.rs  the full-screen windows showing ../ui/index.html, and the calls the page makes
//!   audio.rs   records the speakers and hands the sound to learner.rs, mood.rs, beat.rs, shazam.rs and the level bars
mod audio;
mod beat;
mod learner;
mod lyrics;
mod media;
mod mood;
mod shazam;
mod window;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

use media::{Player, Shared};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The song list (built into the exe). The first line is what --demo plays.
const SONGS: &str = include_str!("../../songs.txt");
/// Each user's own files: %APPDATA%\LyricConstellation. The same folder the Python app uses, so both share the
/// lyrics cache, the learned word times and the settings.
pub static DATA: LazyLock<PathBuf> = LazyLock::new(|| {
    let base = std::env::var_os("APPDATA").or_else(|| std::env::var_os("USERPROFILE")).unwrap_or_default();
    PathBuf::from(base).join("LyricConstellation")
});

fn main() {
    attach_console();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = args.first().map(String::as_str).unwrap_or("");
    if arg == "--version" {
        println!("{VERSION}");
        return;
    }

    setup_logging();
    log::info!("Lyric Constellation {VERSION} (Rust), data in {}", DATA.display());

    match arg {
        "--probe" => media::probe(),
        "--preload" => preload(),
        "--demo" => {
            let player = Player::shared();
            demo(&player, args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0.0));
            window::show(player, None); // demo: nothing to watch, the pretend clock just runs
        }
        _ => {
            let player = Player::shared();
            let p = player.clone();
            window::show(player, Some(Box::new(move || listen_and_watch(p))));
        }
    }
}

/// Live mode: start everything that listens to the speakers, then watch what Windows is playing (runs forever).
fn listen_and_watch(player: Shared) {
    let mut speakers = audio::Speakers::default();
    let mut learner = learner::Learner::start(player.clone());
    speakers.listen(0.5, move |x| learner.hear(x)); // word timing, every ~30 s of singing
    let mut mood = mood::MoodListener::new(player.clone());
    speakers.listen(2.0, move |x| mood.hear(x)); // calm or lively, every 2 s
    let mut beat = beat::BeatListener::new(player.clone());
    speakers.listen(1.0, move |x| beat.hear(x)); // the beat, every 1 s
    let mut levels = audio::Levels::new(player.clone());
    speakers.listen(0.1, move |x| levels.hear(x)); // the bars around the cover, every 0.1 s
    speakers.listen(0.1, shazam::hear); // the last 6 s, in case we must ask Shazam
    std::thread::spawn(move || speakers.run()); // records on its own thread
    media::run_watch(player);
}

/// --demo: show the first song in songs.txt as if it were playing, starting `start` seconds in.
fn demo(player: &Shared, start: f64) {
    let (artist, title) = lyrics::clean(songs()[0], "", true);
    let Some(ly) = lyrics::fetch_lyrics(&artist, &title, None) else {
        eprintln!("No synced lyrics for {artist} - {title}");
        std::process::exit(1);
    };
    let art = lyrics::cover_url(&ly.artist, &ly.title); // no internet: no cover
    let mut p = lock(player);
    p.track_id += 1;
    let words = lyrics::words_for(&ly);
    p.publish(&ly.title.clone(), &ly.artist.clone(), art, words, "", Some(ly));
    p.set_clock(start, true);
}

/// --preload: download the lyrics of every song in songs.txt, so they work offline later.
fn preload() {
    for line in songs() {
        let (artist, title) = lyrics::clean(line, "", true);
        let ok = if lyrics::fetch_lyrics(&artist, &title, None).is_some() { "ok     " } else { "MISSING" };
        println!("{ok} {artist} - {title}");
    }
}

fn songs() -> Vec<&'static str> {
    SONGS.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect()
}

// ---------- small helpers every file uses ----------

/// Lock shared state. A thread that panicked while holding it doesn't take the others down with it.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Read a JSON file. Missing or broken -> None.
pub fn read_json<T: serde::de::DeserializeOwned>(f: &Path) -> Option<T> {
    serde_json::from_str(&fs::read_to_string(f).ok()?).ok()
}

/// Save JSON safely: write a temporary file, then swap it into place, so a crash never leaves half a file.
pub fn write_json<T: serde::Serialize>(f: &Path, data: &T) -> std::io::Result<()> {
    if let Some(dir) = f.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = f.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec(data)?)?;
    fs::rename(tmp, f)
}

// ---------- set-up ----------

/// The release exe has no console; when started from a terminal (--probe, --preload), print to that one.
fn attach_console() {
    #[cfg(not(debug_assertions))]
    unsafe {
        use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// The log goes to %APPDATA%\LyricConstellation\lyric-constellation-rust.log (and the console). It starts over at
/// 1 MB, keeping the 2 before it. Panics are logged too, so a crash can be read afterwards.
struct Logger(Mutex<Option<fs::File>>);

const LOG_MAX: u64 = 1 << 20;

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }

    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        let line = format!(
            "{}-{:02}-{:02} {:02}:{:02}:{:02},{:03} {} {}: {}\n",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds, r.level(), r.target(), r.args()
        );
        eprint!("{line}");
        let path = DATA.join("lyric-constellation-rust.log");
        let mut file = lock(&self.0);
        if file.as_ref().and_then(|f| f.metadata().ok()).is_some_and(|m| m.len() > LOG_MAX) {
            *file = None;
            let _ = fs::rename(path.with_extension("log.1"), path.with_extension("log.2"));
            let _ = fs::rename(&path, path.with_extension("log.1"));
        }
        if file.is_none() {
            *file = fs::OpenOptions::new().create(true).append(true).open(&path).ok();
        }
        if let Some(f) = file.as_mut() {
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn flush(&self) {}
}

fn setup_logging() {
    let _ = fs::create_dir_all(&*DATA);
    static LOGGER: Logger = Logger(Mutex::new(None));
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Info);
    std::panic::set_hook(Box::new(|info| log::error!("uncaught: {info}")));
}
