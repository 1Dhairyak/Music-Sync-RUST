# Lyric Constellation, in Rust

**Turns whatever you play on Spotify, YouTube Music or YouTube into full-screen, time-synced animated lyrics.**
Every word lights up the moment it's sung, in one of 7 animated styles. No login, no API keys: it reads the song
from Windows itself.

This repository is the app rewritten in **Rust** ([`rust/`](rust/)). The original Python version
([`lyric_constellation/`](lyric_constellation/)) is kept beside it as the reference, file for file, so the two can be
compared. Both draw the same screen ([`ui/`](ui/), HTML canvas + JavaScript), unchanged.

![Lyric Constellation switching between the Pink Poster, Pop Colors and Ink Sketch looks](docs/demo.gif)

## Python vs Rust

Measured on the same PC (Windows 10, Intel i5-10500H), both as packaged builds, median of 3 runs:

| | Python | Rust |
|---|---|---|
| Start-up to window | 1.21 s | **0.16 s** |
| App memory (working set) | 120 MB | **28 MB** |
| Private memory | 469 MB | **8 MB** |
| CPU with nothing playing | 0.68 % | **under 0.1 %** |
| Download, zipped | 115 MB (a folder) | **5.4 MB (one exe)** |
| Test suite | 1.2 s | **0.07 s** |
| Whisper, 30 s of song | **6.1 s** | 9.9 s |
| Lines of code (no tests) | **1,156** | 2,173 |
| Clean build | **none needed** | about 5.5 min |

Both save the same word times when listening (33 of 34 words within 50 ms) and identify songs the same way.
Most of the memory left in both is the Edge WebView2 engine drawing the page. The full write-up, with the code
side by side: [`rust/comparison.html`](rust/comparison.html).

## Run it (Windows 10 / 11)

Needs [Rust](https://rustup.rs) and [Visual Studio 2022 Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/)
with the C++ workload (it also brings the CMake that builds whisper.cpp), plus `libclang.dll`
(see [rust/README.md](rust/README.md#building)).

```powershell
cd rust
cargo run --release              # live: follows what you play
cargo run --release -- --demo 15 # the first song in songs.txt, 15 seconds in (no music player needed)
cargo test --release             # 32 tests
```

Other options: `--preload` (download lyrics for every song in `songs.txt`), `--probe` (print what Windows reports
about each player), `--version`. The release exe is a single 15 MB file with everything inside; it uses the Microsoft
Edge WebView2 engine, which Windows 11 and up-to-date Windows 10 already have, and needs a CPU with AVX2
(Intel 2013+, AMD 2015+). Settings, the lyrics cache and the log live in `%APPDATA%\LyricConstellation`, shared with
the Python version. The first English song it hears downloads the Whisper model (264 MB) there.

`rust/.cargo/config.toml` holds paths for the PC this was built on (the build folder, CMake, libclang): change them
to match yours.

Ready-made downloads of the Python version and the Android app are on the
[original repository's releases page](https://github.com/1Dhairyak/Spotify-YouTube-music-visualizer-software/releases/latest).

## Features

- **Works with any player.** Reads the song from Windows' media controls (the title in the volume popup), so
  Spotify, YouTube Music and YouTube in any browser all work. If a player reports nothing, it **recognizes the song
  by sound** (Shazam).
- **Synced lyrics** from [LRCLIB](https://lrclib.net), cached so each song is downloaded once.
- **Learns word timing by listening.** Lyrics sites only time each *line*. While an English song plays, Whisper
  (speech recognition, runs offline on the CPU) hears which word is sung when and saves it, so replays follow the
  singing word for word. Across 32 songs (4,152 words) the first guess was off by a median of 205 ms; listening
  fixes that.
- **Knows an emotional song when it hears one.** A small model trained on 264 labelled songs reads the lyrics
  (English and romanized Hindi/Punjabi) and listens to the music (brightness, drums, beat, swells). Ballads get a
  calm mode: muted colors, slower motion. 93% accurate in cross-validation.
- **Moves with the music:** pulses on the beat, sound-level bars around the album cover, a countdown of the time left.
- **Interactive:** words near the mouse are pushed aside and magnified; click a word to burst it into sparks.
- **Multi-monitor:** lyrics on one screen and the cover on another, chosen with one click.
- **Smooth** at your screen's refresh rate (60, 144, 180 Hz).

### The 7 looks

Each song gets the next look in turn, or pick one (or **Mix**) in the notch at the top of the screen.

| Look | Style |
|---|---|
| Constellation | Glowing stars and lines that flare as each word is sung; 7 sub-styles, 15 colors, a light circling the screen edge |
| Pink Poster | Morphing pink gradients, wide outlined type that fills in, a lettered sphere, shattering glass |
| Pop Colors | Flat bold colors with wipes, mixed fonts, hatched 3D shadows, ring text, tumbling 3D words |
| Ink Sketch | Paper and blackboard, brush lettering, hand-drawn bubbles, a glass that fills as the line is sung |
| Deep Space | Indigo sky with stars, a ringed planet and comets; thin and bold caps that drop and slide in |
| Splash | Mint, indigo and magenta with brush swipes, boiling hand lettering and flying ink blobs |
| Motion | White type on black, 39 text effects (bounce, neon, mirror, slice, drip, handwriting...) |

## How to use it

**The notch:** move the mouse to the black pill at the top center. It holds: play/pause, previous/next, volume,
the seek bar, the looks (or **Mix**), Constellation's color (or **Cycle** or the **album cover's** color),
**Auto · Calm · Lively**, and one button per monitor. Your choices are remembered.

| Key | Does |
|---|---|
| Space | Play / pause the music |
| F11 / F12, Esc | Full screen on / off |
| N | Next look (in Mix: reshuffle) |
| T, 1–7 | Constellation: next sub-style / pick one |
| E, Shift+E | Motion: next / previous effect |
| D / S | All screens or one / swap what each screen shows |
| ← / →, 0 | Shift lyric timing earlier / later, reset |

**Ctrl+Alt+Z from anywhere:** run `hotkey.exe` (built next to the app) once; the shortcut then opens or closes the app.

## How it works

```mermaid
flowchart LR
    A["Spotify / YouTube"] --> B["Windows media controls"]
    B --> C["media.rs: what's playing"]
    C --> D["lyrics.rs: LRCLIB lyrics + word timing"]
    D --> E["Player (shared state)"]
    C --> E
    E --> F["ui/index.html: draws each word on time"]
    S["audio.rs: speaker sound"] --> G["learner.rs Whisper · mood.rs · beat.rs · shazam.rs · level bars"]
    G --> E
```

Rust finds the song and its timed lyrics; a web page in a full-screen window (Tauri + Edge WebView2) draws them on
an HTML canvas, asking Rust for the song position 4 times a second and keeping its own clock in between. The page was
written for the Python app's `pywebview.api`; [`rust/src/shim.js`](rust/src/shim.js) (8 lines) answers those same
calls from Rust, so the page runs unchanged.

Each Rust file has the same name and section order as its Python twin:

| Python | Rust | What it does |
|---|---|---|
| `__main__.py` | `main.rs` | starts everything; `--demo`, `--preload`, `--probe` |
| `media.py` | `media.rs` | follows what Windows is playing |
| (shazamio) | `shazam.rs` | recognizes a song by sound (a port of SongRec's fingerprint) |
| `lyrics.py` | `lyrics.rs` | LRCLIB lyrics, word timing, matching heard words to lyrics |
| `window.py` | `window.rs` | the windows on each monitor and every call the page makes |
| `audio.py` | `audio.rs` | records the speakers; the level bars |
| `beat.py` | `beat.rs` | tempo and beat |
| `mood.py` | `mood.rs` | calm or lively (the same trained weights) |
| `learner.py` | `learner.rs` | Whisper word timing (whisper.cpp in place of faster-whisper) |
| `hotkey.pyw` | `bin/hotkey.rs` | Ctrl+Alt+Z |

**Built with:** Rust, Tauri 2, the `windows` crate (Windows media API), cpal (speaker recording), rustfft,
whisper-rs (whisper.cpp), ureq, serde, regex, HTML canvas + JavaScript.

The Python version's own walkthrough and interview Q&A: [docs/HOW_IT_WORKS.md](docs/HOW_IT_WORKS.md).

## The Python version

Still runs as before: `pip install -r requirements.txt`, then `python app.py` (or `install.bat` and `run.bat`).
Tests: `pip install -r requirements-dev.txt`, then `pytest` (41 tests) and `ruff check .`.

- **Retrain the mood model:** `python tools/train_mood.py fetch`, then `python tools/train_mood.py train`
  (writes `lyric_constellation/mood_model.json`, which the Rust app builds in).
- **Add or drop a look:** each look is one file in `ui/looks/` plus one `<script>` line in `ui/index.html`.
  Both versions pick it up.
- **Android:** `android/gradlew assembleRelease` (the app is `ui/index.html` with the Constellation look, plus
  `android/web/android.js` in place of Python, and a Java port of SongRec's Shazam fingerprinting).

## License

The Rust app in `rust/` is GPL-3.0-or-later ([rust/LICENSE](rust/LICENSE)), because `shazam.rs` ports SongRec's
GPL code; so is the Android app in `android/`. The Python app is MIT; see [NOTICE.md](NOTICE.md). Fonts in
`ui/fonts/` are from Google Fonts under the SIL Open Font License (Permanent Marker: Apache 2.0).
