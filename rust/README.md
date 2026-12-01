# Lyric Constellation, in Rust

The same app as the Python version (`../lyric_constellation`), rewritten in Rust, every feature included. The screen
is the very same `../ui` (HTML + JS, all 7 looks): `src/shim.js` gives the page the `pywebview.api` it expects,
answered by Tauri. Each Rust file has the same name and section order as its Python twin.

```powershell
cargo run --release              # live: follows what you play
cargo run --release -- --demo 15 # demo with the first song in songs.txt
cargo test --release             # 32 tests (the Python suite, ported, plus difflib and the Shazam fingerprint)
```

The release exe (15 MB, nothing else to install) is built to `C:\Users\Aman\.cargo-target\lyric-constellation\release`
(set in `.cargo/config.toml`, so 4 GB of build files stay out of OneDrive). It shares `%APPDATA%\LyricConstellation`
with the Python app: the same lyrics cache, learned word times and settings. Its log is `lyric-constellation-rust.log`.
The first English song it hears downloads the Whisper model (264 MB) to `%APPDATA%\LyricConstellation\models`.
It needs a CPU with AVX2 (Intel 2013+, AMD 2015+).

| Python | Rust | Notes |
|---|---|---|
| `__init__.py`, `__main__.py` | `main.rs` | `--demo`, `--preload`, `--probe`, `--version` |
| `media.py` | `media.rs` + `shazam.rs` | the Shazam fingerprint is our own port (Python used the shazamio package) |
| `lyrics.py` | `lyrics.rs` | includes a port of `difflib`'s matching for `match_heard` |
| `window.py` | `window.rs` + `shim.js` | |
| `audio.py`, `beat.py`, `mood.py` | `audio.rs`, `beat.rs`, `mood.rs` | |
| `learner.py` | `learner.rs` | whisper.cpp (`whisper-rs`) in place of faster-whisper, same small.en model |
| `hotkey.pyw` | `src/bin/hotkey.rs` | |

## Building

Needs Rust and Visual Studio 2022 Build Tools (C++), which also provides the CMake that builds whisper.cpp.
`.cargo/config.toml` points at that CMake and at `libclang.dll` in `C:\Users\Aman\.cargo-target\tools\libclang`
(unpacked from the PyPI `libclang` wheel; `whisper-rs` needs it to read whisper.cpp's headers). It also passes `/O2`:
the `cmake` crate drops CMake's own Release flags on MSVC, and without them Whisper runs 7x slower.

## Releasing

`.github/workflows/release.yml` builds the exe on GitHub's Windows machines, runs the tests and publishes the zip.
Set the new version in `Cargo.toml` and `tauri.conf.json`, commit, then push a tag:

```powershell
git tag rust-v1.0.2
git push rust rust-v1.0.2
```

To try a build without releasing: Actions > Release > Run workflow (the zip is attached to the run).
The zip's `README.txt` and the release text come from `release/`.

## License

GPL-3.0-or-later (see `LICENSE`), because `src/shazam.rs` is a port of SongRec's fingerprinting, the same code the
Android app ports. The Python Windows app stays MIT.

## Checks against real songs

Not run by `cargo test`, because they need the network or the Whisper model:

```powershell
$env:LC_SONG = "clip.raw"   # 16 kHz mono 16-bit raw audio of a known song
cargo test --release -- --ignored shazam_names_a_real_song --nocapture
$env:LC_AT = "31.33"        # the song second the clip starts at (the Whisper check uses "How Long" by Charlie Puth)
cargo test --release -- --ignored whisper_hears --nocapture
```
