Lyric Constellation, rewritten in Rust: full-screen, time-synced animated lyrics for whatever you play on Spotify, YouTube Music or YouTube (all 7 looks, Shazam recognition, Whisper word timing, calm/lively mood, beat pulse, multi-monitor, Ctrl+Alt+Z hotkey).

## Install (Windows 10 / 11)

1. Download **LyricConstellation-Rust-Windows.zip** below and unzip it anywhere.
2. Double-click **`lyric-constellation.exe`**. Windows may say *"Windows protected your PC"* because the app isn't signed: click **More info → Run anyway**.
3. Play a song. The lyrics appear within a second or two.

Optional: double-click `hotkey.exe` once, and Ctrl+Alt+Z opens or closes the app from anywhere.

Needs a CPU with AVX2 (Intel 2013+, AMD 2015+) and the Microsoft Edge WebView2 Runtime, which Windows 11 and up-to-date Windows 10 already have. The first English song it hears downloads the Whisper speech model (264 MB). Settings, lyrics cache and the model live in `%APPDATA%\LyricConstellation`, shared with the Python version. To uninstall, delete the folder and `%APPDATA%\LyricConstellation`.

How it compares with the Python version: [`rust/comparison.html`](https://github.com/1Dhairyak/Music-Sync-RUST/blob/main/rust/comparison.html).

## License

GPL-3.0-or-later (the Shazam fingerprint is a port of SongRec). Source: this repository's [`rust/`](https://github.com/1Dhairyak/Music-Sync-RUST/tree/main/rust) folder.
