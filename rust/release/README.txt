Lyric Constellation (Rust)
==========================

Full-screen, time-synced animated lyrics for whatever you play on Spotify, YouTube Music or YouTube.

Start:    double-click lyric-constellation.exe, then play a song.
          Windows may say "Windows protected your PC" (the app isn't signed): More info > Run anyway.
Hotkey:   double-click hotkey.exe once; Ctrl+Alt+Z then opens or closes the app from anywhere.
Keys:     Space play/pause, F11 or Esc full screen, N next look, D/S screens, Left/Right shift the timing.
          Move the mouse to the top center for the notch (looks, colors, calm/lively, screens).

Needs Windows 10 or 11, a CPU with AVX2 (Intel 2013+, AMD 2015+) and the Microsoft Edge WebView2 Runtime
(built into Windows 11 and up-to-date Windows 10).

The first English song it hears downloads the Whisper speech model (264 MB) to learn word timing.
Settings, lyrics cache, model and log: %APPDATA%\LyricConstellation (shared with the Python version).
Uninstall: delete this folder and %APPDATA%\LyricConstellation.

License: GPL-3.0-or-later (LICENSE.txt). Source: https://github.com/1Dhairyak/Music-Sync-RUST
