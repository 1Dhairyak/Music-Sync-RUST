// Runs invisibly in the background (no console window).
#![windows_subsystem = "windows"]
//! Ctrl+Alt+Z opens Lyric Constellation; pressing it again closes it. Python twin: hotkey.pyw.
//! Start it once (double-click hotkey.exe). To stop it, end "hotkey.exe" in Task Manager, or restart the PC.
//! RegisterHotKey asks Windows to tell us whenever Ctrl+Alt+Z is pressed, anywhere.
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetMessageW, MessageBoxW, PostMessageW, MB_ICONINFORMATION, MSG, WM_CLOSE, WM_HOTKEY};

fn main() {
    unsafe {
        if RegisterHotKey(None, 1, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, 'Z' as u32).is_err() {
            MessageBoxW(
                None,
                w!("Ctrl+Alt+Z is already in use, probably because the Music Sync helper is already running."),
                w!("Music Sync"),
                MB_ICONINFORMATION,
            );
            return;
        }
        // Wait for messages from Windows, forever. GetMessageW sleeps until one arrives, so this uses no CPU.
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message != WM_HOTKEY {
                continue;
            }
            match FindWindowW(PCWSTR::null(), w!("Music Sync")) {
                // the app's window is open: close it normally, so it closes its other screens too
                Ok(win) if !win.is_invalid() => drop(PostMessageW(Some(win), WM_CLOSE, WPARAM(0), LPARAM(0))),
                _ => {
                    let app = std::env::current_exe().unwrap().with_file_name("lyric-constellation.exe");
                    let _ = std::process::Command::new(app).spawn();
                }
            }
        }
    }
}
