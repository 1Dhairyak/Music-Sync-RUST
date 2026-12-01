//! The app's windows, and the functions the page (ui/index.html) can call. Python twin: lyric_constellation/window.py.
//!
//! The screen is the same web page as the Python app, shown by Tauri (Microsoft Edge WebView2, like pywebview).
//! shim.js gives the page the `pywebview.api` it expects; each call arrives here as the `api` command.
//! The page asks for state() 4 times a second, and for track() whenever the song changes.
//!
//! More than one monitor: each monitor switched on (in the notch) gets its own full-screen window. With one monitor
//! it shows everything; with two, one shows the lyrics and the other the cover and title; with three, the third
//! shows the lyrics again. `Api::sync` decides, and returns what to do with the windows; `apply` does it.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tauri::{AppHandle, Manager, PhysicalPosition, State, WebviewUrl, WebviewWindowBuilder, WindowEvent};

use crate::beat::for_ui;
use crate::media::Shared;
use crate::{lock, read_json, write_json, DATA};

const SHIM: &str = include_str!("shim.js");

/// Settings, remembered between runs in settings.json (the same file and keys as the Python app):
///   screens_on: monitors chosen in the notch; stars_on: which screen shows the lyrics (the S key swaps)
///   style: Constellation's sub-style; look: songs played so far (the page shows look number `look % 7`)
///   lock: the look picked in the notch (-1 = Mix); color: Constellation's color (-1 = cycle)
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Cfg {
    screens_on: Option<Vec<String>>,
    stars_on: i64,
    style: i64,
    look: i64,
    lock: i64,
    color: i64,
    #[serde(flatten)]
    other: Map<String, Value>, // keys we don't use are kept as they were
}

impl Default for Cfg {
    fn default() -> Self {
        Cfg { screens_on: None, stars_on: 0, style: 0, look: 0, lock: -1, color: -1, other: Map::new() }
    }
}

/// A monitor: its position and size. Its id is "x,y,width,height".
#[derive(Clone, Debug, PartialEq)]
pub struct Mon {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Mon {
    fn id(&self) -> String {
        format!("{},{},{},{}", self.x, self.y, self.w, self.h)
    }
}

/// What to do with the windows. Window 0 is the main one ("main"); the others are "w1", "w2"...
#[derive(Debug, PartialEq)]
pub enum Action {
    Open { n: u32, mon: Mon, screen: usize },
    ShowMain,
    HideMain,
    Close(u32),
}

/// Everything the page can ask for. Window 0 stays on the monitor it opened on, hidden while that one is off.
pub struct Api {
    player: Shared,
    settings: PathBuf,
    cfg: Cfg,
    seen_track_id: u64,
    main_id: Option<String>,       // the monitor the main window is on
    main_shown: bool,
    extras: BTreeMap<String, u32>, // monitor -> window number, for the windows on other monitors
    next_win: u32,
    ids: Vec<String>,              // all monitors, left to right
    on: Vec<String>,               // the monitors switched on
    views: BTreeMap<u32, &'static str>, // window number -> "both", "stars" (lyrics) or "cover"
}

impl Api {
    pub fn new(player: Shared, settings: PathBuf) -> Self {
        Api {
            player,
            cfg: read_json(&settings).unwrap_or_default(),
            settings,
            seen_track_id: 0,
            main_id: None,
            main_shown: true,
            extras: BTreeMap::new(),
            next_win: 1,
            ids: vec![],
            on: vec![],
            views: BTreeMap::from([(0, "both")]),
        }
    }

    // ---------- what the page reads ----------

    /// Everything that changes all the time: position, play/pause, status, which look, mood, beat...
    pub fn state(&mut self) -> Value {
        let player = self.player.clone();
        let mut p = lock(&player);
        // two windows poll at once; move to the next look only once per song
        if p.track_id != self.seen_track_id && p.track.id == p.track_id && !p.track.title.is_empty() {
            self.seen_track_id = p.track_id;
            self.next_look();
        }
        let look = if self.cfg.lock >= 0 { self.cfg.lock } else { self.cfg.look };
        let views: Map<String, Value> = self.views.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
        let monitors: Vec<Value> = self.ids.iter().enumerate().map(|(k, i)| json!({"n": k + 1, "on": self.on.contains(i)})).collect();
        let calm = p.mood.as_mut().and_then(|m| m.value());
        json!({
            "rev": p.rev,
            "pos": p.now(),
            "playing": p.playing,
            "status": p.status,
            "views": views,
            "monitors": monitors,
            "style": self.cfg.style,
            "look": look,
            "lock": self.cfg.lock,
            "color": self.cfg.color,
            "songs": self.cfg.look,
            "calm": calm,
            "mood": p.mood.as_ref().map_or("auto", |m| m.choice.as_str()),
            "beat": for_ui(&p.beat),
            "dur": p.dur.or_else(|| p.lyrics.as_ref().and_then(|l| l.duration)),
            "can_seek": p.can_seek,
        })
    }

    // ---------- buttons and keys on the page ----------

    fn next_look(&mut self) {
        self.cfg.look += 1;
        self.save();
    }

    /// From the notch: -1 = Mix (looks take turns), otherwise stay on look number i.
    fn set_lock(&mut self, i: i64) {
        if i < 0 && self.cfg.lock >= 0 {
            self.cfg.look = self.cfg.lock; // going back to Mix carries on from the look on screen
        }
        self.cfg.lock = i;
        self.save();
    }

    /// From the notch, for the song playing: "auto" (the mood model decides), "calm" or "lively".
    fn set_mood(&self, m: &str) {
        if let (true, Some(mood)) = (["auto", "calm", "lively"].contains(&m), lock(&self.player).mood.as_mut()) {
            mood.choice = m.into();
        }
    }

    /// From the notch: switch monitor n (1 = leftmost) on or off. One always stays on.
    fn toggle_screen(&mut self, n: usize, mons: &[Mon]) -> (String, Vec<Action>) {
        let Some(i) = n.checked_sub(1).and_then(|k| self.ids.get(k)).cloned() else { return (String::new(), vec![]) };
        if self.on.contains(&i) && self.on.len() == 1 {
            return ("One screen has to stay on".into(), vec![]);
        }
        // The new list: the same monitors, with monitor i flipped.
        let on = self.ids.iter().filter(|x| self.on.contains(x) != (**x == i)).cloned().collect();
        let actions = self.choose(on, mons);
        (format!("Screen {n} {}", if self.on.contains(&i) { "on" } else { "off" }), actions)
    }

    /// The D key: every monitor, or back to one.
    fn toggle_dual(&mut self, mons: &[Mon]) -> (String, Vec<Action>) {
        if self.on.len() > 1 {
            let first = vec![self.on[0].clone()];
            return ("One screen".into(), self.choose(first, mons));
        }
        let all = self.ids.clone();
        let actions = self.choose(all, mons);
        let msg = if self.ids.len() > 1 { "All screens" } else { "Only one screen connected" };
        (msg.into(), actions)
    }

    /// The S key: move the lyrics to the next screen.
    fn swap(&mut self, mons: &[Mon]) -> (String, Vec<Action>) {
        self.cfg.stars_on += 1;
        self.save();
        ("Screens swapped".into(), self.sync(mons))
    }

    // ---------- private ----------

    fn choose(&mut self, on: Vec<String>, mons: &[Mon]) -> Vec<Action> {
        self.cfg.screens_on = Some(on);
        self.save();
        self.sync(mons)
    }

    fn save(&self) {
        if let Err(e) = write_json(&self.settings, &self.cfg) {
            log::error!("settings: {e}");
        }
    }

    /// Match the windows to the monitors plugged in and the ones switched on in the notch.
    /// Called every 2 seconds and after every change in the notch. Returns what to do with the windows.
    pub fn sync(&mut self, mons: &[Mon]) -> Vec<Action> {
        let mut mons = mons.to_vec();
        mons.sort_by_key(|m| (m.x, m.y)); // left to right
        let ids: Vec<String> = mons.iter().map(Mon::id).collect();
        if ids.is_empty() {
            return vec![]; // in the middle of a display change: try again next time
        }
        if !self.main_id.as_ref().is_some_and(|m| ids.contains(m)) {
            // At startup, or its monitor was unplugged (Windows moves the window to the main monitor).
            self.main_id = Some(mons.iter().find(|m| m.x == 0 && m.y == 0).unwrap_or(&mons[0]).id());
        }
        let main = self.main_id.clone().unwrap();
        let saved = self.cfg.screens_on.clone().unwrap_or_default();
        let mut on: Vec<String> = ids.iter().filter(|i| saved.contains(i)).cloned().collect();
        if on.is_empty() {
            on = vec![main.clone()];
        }

        // Open a window on each monitor that's on and doesn't have one yet.
        let mut actions = vec![];
        for (k, i) in ids.iter().enumerate() {
            if on.contains(i) && *i != main && !self.extras.contains_key(i) {
                let n = self.next_win;
                self.next_win += 1;
                self.extras.insert(i.clone(), n);
                actions.push(Action::Open { n, mon: mons[k].clone(), screen: k + 1 });
            }
        }
        if on.contains(&main) && !self.main_shown {
            actions.push(Action::ShowMain);
            self.main_shown = true;
        }

        // Decide what each window shows.
        let win = |i: &String| if *i == main { 0 } else { self.extras[i] };
        let views = if on.len() == 1 {
            BTreeMap::from([(win(&on[0]), "both")])
        } else {
            let lyrics_screen = self.cfg.stars_on.rem_euclid(on.len() as i64) as usize; // the S key moves this along
            let cover = (lyrics_screen + 1) % on.len(); // the screen after it shows the cover
            on.iter().enumerate().map(|(k, i)| (win(i), if k == cover { "cover" } else { "stars" })).collect()
        };
        self.views = views;

        // Close the windows on monitors that were switched off (and hide the main one if its monitor is off).
        let going: Vec<String> = self.extras.keys().filter(|i| !on.contains(i)).cloned().collect();
        for i in going {
            actions.push(Action::Close(self.extras.remove(&i).unwrap()));
        }
        if !on.contains(&main) && self.main_shown {
            actions.push(Action::HideMain);
            self.main_shown = false;
        }
        self.ids = ids;
        self.on = on;
        actions
    }

    /// Window n closed. True if the user closed it (Alt+F4): then the app quits. A window we close ourselves has
    /// already left `extras`, so that doesn't quit.
    fn user_closed(&self, n: u32) -> bool {
        self.extras.values().any(|&v| v == n)
    }
}

// ---------- the Tauri side: open the windows, answer the page ----------

type Handle = Arc<Mutex<Api>>;

/// Open the main window and run until it's closed. `worker` (the media watcher) runs in the background.
pub fn show(player: Shared, worker: Option<Box<dyn FnOnce() + Send>>) {
    let shared: Handle = Arc::new(Mutex::new(Api::new(player, DATA.join("settings.json"))));
    let result = tauri::Builder::default()
        .manage(shared.clone())
        .invoke_handler(tauri::generate_handler![api])
        .setup(move |app| {
            open(app.handle(), 0, None, "Music Sync")?;
            let handle = app.handle().clone();
            std::thread::spawn(move || watch_screens(&handle, &shared));
            if let Some(w) = worker {
                std::thread::spawn(w);
            }
            Ok(())
        })
        .on_window_event(|win, event| {
            if let WindowEvent::Destroyed = event {
                let label = win.label();
                let by_user = label == "main"
                    || label.strip_prefix('w').and_then(|n| n.parse().ok()).is_some_and(|n| lock(win.state::<Handle>().inner()).user_closed(n));
                if by_user {
                    std::process::exit(0); // make sure no background thread keeps a hidden process alive
                }
            }
        })
        .run(tauri::generate_context!());
    if let Err(e) = result {
        log::error!("window: {e}");
    }
    std::process::exit(0);
}

/// Every 2 seconds, check for monitors being plugged in or out.
// Trade-off: polling every 2 s; a Windows display-change hook would react instantly
fn watch_screens(app: &AppHandle, api: &Handle) {
    loop {
        let actions = lock(api).sync(&monitors(app));
        apply(app, actions);
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn monitors(app: &AppHandle) -> Vec<Mon> {
    let list = app.available_monitors().unwrap_or_default();
    list.iter().map(|m| Mon { x: m.position().x, y: m.position().y, w: m.size().width, h: m.size().height }).collect()
}

/// A full-screen window showing the page; n = 0 is the main window.
fn open(app: &AppHandle, n: u32, mon: Option<&Mon>, title: &str) -> tauri::Result<()> {
    let (label, url) = if n == 0 { ("main".into(), "index.html".into()) } else { (format!("w{n}"), format!("index.html?win={n}")) };
    let w = WebviewWindowBuilder::new(app, label, WebviewUrl::App(url.into()))
        .title(title)
        .inner_size(1200.0, 760.0)
        .background_color(tauri::window::Color(0, 0, 0, 255))
        .initialization_script(SHIM)
        .visible(false)
        .build()?;
    if let Some(m) = mon {
        w.set_position(PhysicalPosition::new(m.x, m.y))?; // full screen goes to the monitor the window is on
    }
    w.set_fullscreen(true)?;
    w.show()
}

fn apply(app: &AppHandle, actions: Vec<Action>) {
    let (later, now): (Vec<_>, Vec<_>) = actions.into_iter().partition(|a| matches!(a, Action::Close(_) | Action::HideMain));
    let main = || app.get_webview_window("main");
    for a in now {
        match a {
            Action::Open { n, mon, screen } => {
                if let Err(e) = open(app, n, Some(&mon), &format!("Music Sync (screen {screen})")) {
                    log::error!("screens: {e}");
                }
            }
            Action::ShowMain => drop(main().map(|w| w.show())),
            _ => {}
        }
    }
    if !later.is_empty() {
        std::thread::sleep(Duration::from_millis(800)); // let the page fade out first (a window with no view fades to black)
    }
    for a in later {
        match a {
            Action::Close(n) => drop(app.get_webview_window(&format!("w{n}")).map(|w| w.destroy())),
            Action::HideMain => drop(main().map(|w| w.hide())),
            _ => {}
        }
    }
}

/// The music buttons press the keyboard's media keys, so they work with any player Windows can control.
fn media_key(vk: u8) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP};
    unsafe {
        keybd_event(vk, 0, KEYBD_EVENT_FLAGS(0), 0); // key down
        keybd_event(vk, 0, KEYEVENTF_KEYUP, 0); // key up
    }
}

/// Every pywebview.api.x(...) the page makes (see shim.js). Async, so it runs off the main thread: opening a
/// window from the main thread inside a call would wait on itself.
#[tauri::command]
async fn api(name: String, args: Vec<Value>, app: AppHandle, handle: State<'_, Handle>) -> Result<Value, String> {
    let num = |i: usize| args.get(i).and_then(Value::as_f64).unwrap_or(0.0);
    let mut a = lock(handle.inner());
    let windows_change = match name.as_str() {
        "state" => return Ok(a.state()),
        "track" => return Ok(json!(lock(&a.player).track)),
        "levels" => return Ok(lock(&a.player).levels.clone().unwrap_or(Value::Null)),
        "toggle_screen" => a.toggle_screen(num(0) as usize, &monitors(&app)),
        "toggle_dual" => a.toggle_dual(&monitors(&app)),
        "swap" => a.swap(&monitors(&app)),
        _ => {
            match name.as_str() {
                "next_look" => a.next_look(),
                "set_lock" => a.set_lock(num(0) as i64),
                "set_mood" => a.set_mood(args.first().and_then(Value::as_str).unwrap_or("")),
                "set_color" => {
                    a.cfg.color = num(0) as i64; // Constellation's color, -1 = cycle through all 15
                    a.save();
                }
                "set_style" => {
                    a.cfg.style = num(0) as i64;
                    a.save();
                }
                "seek" => lock(&a.player).seek(num(0)),
                "fullscreen" => {
                    let label = if num(0) == 0.0 { "main".into() } else { format!("w{}", num(0)) };
                    if let Some(w) = app.get_webview_window(&label) {
                        let _ = w.set_fullscreen(!w.is_fullscreen().unwrap_or(false));
                    }
                }
                "play_pause" => media_key(0xB3),
                "next_track" => media_key(0xB0),
                "prev_track" => media_key(0xB1),
                "volume" => media_key(if num(0) > 0.0 { 0xAF } else { 0xAE }), // Windows shows its volume popup
                _ => return Err(format!("no such call: {name}")),
            }
            return Ok(Value::Null);
        }
    };
    drop(a); // windows open and close without holding up the other window's polling
    let (message, actions) = windows_change;
    apply(&app, actions);
    Ok(json!(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::Player;

    fn mon(x: i32) -> Mon {
        Mon { x, y: 0, w: 1920, h: 1080 }
    }

    fn setup(name: &str, mons: &[Mon]) -> Api {
        let dir = std::env::temp_dir().join(format!("lc-screens-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut api = Api::new(Player::shared(), dir.join("settings.json"));
        assert_eq!(api.sync(mons), []);
        api
    }

    fn on(api: &mut Api) -> Vec<bool> {
        api.state()["monitors"].as_array().unwrap().iter().map(|m| m["on"].as_bool().unwrap()).collect()
    }

    fn views(api: &mut Api) -> Value {
        api.state()["views"].clone()
    }

    #[test]
    fn one_monitor_is_one_only() {
        let m = [mon(0)];
        let mut api = setup("one", &m);
        assert_eq!(api.state()["monitors"], json!([{"n": 1, "on": true}]));
        assert_eq!(views(&mut api), json!({"0": "both"}));
        assert!(api.toggle_screen(1, &m).0.contains("stay on") && on(&mut api) == [true] && api.main_shown);
        assert_eq!(api.toggle_dual(&m).0, "Only one screen connected");
    }

    #[test]
    fn two_monitors_start_on_one_and_switch_with_a_tap() {
        let m = [mon(0), mon(1920)];
        let mut api = setup("two", &m);
        assert!(on(&mut api) == [true, false] && views(&mut api) == json!({"0": "both"})); // starts on Screen 1

        let (msg, acts) = api.toggle_screen(2, &m); // both
        assert_eq!((msg.as_str(), acts), ("Screen 2 on", vec![Action::Open { n: 1, mon: mon(1920), screen: 2 }]));
        assert!(on(&mut api) == [true, true] && views(&mut api) == json!({"0": "stars", "1": "cover"}));

        let (msg, acts) = api.toggle_screen(1, &m); // only the right monitor: the left one is free to turn off
        assert_eq!((msg.as_str(), acts), ("Screen 1 off", vec![Action::HideMain]));
        assert!(on(&mut api) == [false, true] && views(&mut api) == json!({"1": "both"}));

        assert!(api.toggle_screen(2, &m).0.contains("stay on")); // never none
        assert_eq!(on(&mut api), [false, true]);

        let (msg, acts) = api.toggle_screen(1, &m);
        assert_eq!((msg.as_str(), acts), ("Screen 1 on", vec![Action::ShowMain]));
        assert_eq!(views(&mut api), json!({"0": "stars", "1": "cover"}));

        let (msg, acts) = api.toggle_screen(2, &m); // back to one: the extra window is gone
        assert_eq!((msg.as_str(), acts), ("Screen 2 off", vec![Action::Close(1)]));
        assert_eq!(views(&mut api), json!({"0": "both"}));
        let saved: Value = read_json(&api.settings).unwrap();
        assert_eq!(saved["screens_on"], json!(["0,0,1920,1080"])); // remembered
    }

    #[test]
    fn three_monitors_any_mix() {
        let m = [mon(-1920), mon(0), mon(1920)];
        let mut api = setup("three", &m); // the primary is the middle one
        assert!(on(&mut api) == [false, true, false] && views(&mut api) == json!({"0": "both"}));
        let opened = api.toggle_screen(1, &m).1.len() + api.toggle_screen(3, &m).1.len();
        assert!(on(&mut api) == [true, true, true] && opened == 2);
        let mut v: Vec<String> = views(&mut api).as_object().unwrap().values().map(|v| v.as_str().unwrap().into()).collect();
        v.sort();
        assert_eq!(v, ["cover", "stars", "stars"]);
        assert_eq!(api.toggle_screen(2, &m).1, [Action::HideMain]); // the outer two only
        assert_eq!(on(&mut api), [true, false, true]);
        assert_eq!(api.toggle_dual(&m).0, "One screen");
        assert_eq!(on(&mut api), [true, false, false]);
        assert_eq!(api.toggle_dual(&m).0, "All screens");
        assert_eq!(on(&mut api), [true, true, true]);
    }

    #[test]
    fn swap_changes_which_screen_has_the_lyrics() {
        let m = [mon(0), mon(1920)];
        let mut api = setup("swap", &m);
        api.toggle_screen(2, &m);
        assert_eq!(views(&mut api), json!({"0": "stars", "1": "cover"}));
        api.swap(&m);
        assert_eq!(views(&mut api), json!({"0": "cover", "1": "stars"}));
    }

    #[test]
    fn unplugging_a_monitor_falls_back() {
        let m = [mon(0), mon(1920)];
        let mut api = setup("unplug", &m);
        api.toggle_screen(2, &m);
        api.toggle_screen(1, &m); // only the right monitor, then it's unplugged
        assert_eq!(api.sync(&[mon(0)]), [Action::ShowMain, Action::Close(1)]);
        assert!(on(&mut api) == [true] && views(&mut api) == json!({"0": "both"}));
        let acts = api.sync(&m); // plugged back in: the choice returns
        assert!(matches!(acts[..], [Action::Open { n: 2, .. }, Action::HideMain]));
        assert_eq!(on(&mut api), [false, true]);
    }

    #[test]
    fn a_saved_choice_opens_again() {
        let m = [mon(0), mon(1920)];
        let mut api = setup("saved", &m);
        api.toggle_screen(2, &m);
        let mut second = Api::new(Player::shared(), api.settings.clone());
        assert_eq!(second.sync(&m).len(), 1);
        assert_eq!(on(&mut second), [true, true]);
    }

    #[test]
    fn closing_a_window_quits_but_our_own_closing_does_not() {
        let m = [mon(0), mon(1920)];
        let mut api = setup("close", &m);
        api.toggle_screen(2, &m);
        api.toggle_screen(2, &m); // we closed it: the app carries on
        assert!(!api.user_closed(1));
        api.toggle_screen(2, &m);
        assert!(api.user_closed(2)); // the user pressed Alt+F4 on it
    }

    #[test]
    fn the_countdown_knows_the_length_from_the_player_or_the_lyrics() {
        let mut api = setup("countdown", &[mon(0)]);
        assert!(api.state()["dur"].is_null()); // unknown: the UI hides the countdown
        {
            let mut p = lock(&api.player);
            p.track_id = 1;
            let ly = crate::lyrics::Lyrics { lrc: "[00:01.00]hi".into(), duration: Some(200.0), ..Default::default() };
            p.publish("Song", "Artist", None, vec![], "", Some(ly));
        }
        assert_eq!(api.state()["dur"], 200.0); // identified by sound: LRCLIB knows the length
        lock(&api.player).dur = Some(215.5);
        assert_eq!(api.state()["dur"], 215.5); // the player itself wins
    }

    #[test]
    fn calm_or_lively_lasts_for_one_song() {
        let mut api = setup("mood", &[mon(0)]);
        assert_eq!(api.state()["mood"], "auto");
        api.set_mood("calm"); // no song yet: nothing to apply it to
        assert_eq!(api.state()["mood"], "auto");
        let publish = |api: &Api, id: u64, lyrics: Option<crate::lyrics::Lyrics>| {
            let mut p = lock(&api.player);
            p.track_id = id;
            p.publish("Song", "Artist", None, vec![], "", lyrics);
        };
        publish(&api, 1, None);
        api.set_mood("calm");
        assert_eq!(api.state()["mood"], "calm");
        publish(&api, 1, Some(crate::lyrics::Lyrics { lrc: crate::mood::tests::sad(), ..Default::default() })); // same song: stays
        assert_eq!(api.state()["mood"], "calm");
        api.set_mood("nonsense");
        assert_eq!(api.state()["mood"], "calm");
        publish(&api, 2, None);
        assert_eq!(api.state()["mood"], "auto");
    }
}
