//! Lyrics: downloading them, reading their time stamps, and working out when each word is sung.
//! Python twin: lyric_constellation/lyrics.py (same sections, same order).
//!
//! Lyrics come from LRCLIB (lrclib.net, free, no account) in the "LRC" format, where each line starts with the
//! time it is sung:  [00:12.50] I've been reading books of old
//! Some LRC files also time each word:  <00:12.50> I've <00:12.90> been   ("enhanced LRC").
//!   1. clean()          tidy the title the music player reports ("Song (Official Video)" -> "Song")
//!   2. fetch_lyrics()   get the LRC text, from the cache folder or from LRCLIB
//!   3. words_for()      turn it into a list of words, each with the second it is sung
//!   4. match_heard()    line up the words Whisper heard with the lyrics (learner.rs uses it)
//!   5. cover_url()      find large album art on iTunes
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{read_json, write_json, DATA, VERSION};

/// One JSON file per song, so a song's lyrics are downloaded only once.
static CACHE: LazyLock<PathBuf> = LazyLock::new(|| DATA.join("cache"));
/// Seconds per "weight unit" of a word (its length + 2): how fast we assume a line is sung.
const WORD_PACE: f64 = 0.07;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

// ---------- 1. clean(): tidy the title the player reports ----------

/// "(Official Video)", "[Lyrics]", "(HD)" ... : never part of the song's name
pub static JUNK: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)[(\[][^)\]]*\b(official|lyrics?|video|audio|visuali[sz]er|hd|4k|mv|remaster(ed)?)\b[^)\]]*[)\]]")
});
/// "Song - Acoustic", "Song - Live": the part after " - " names a version, not the artist
static VERSION_WORD: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\b(acoustic|live|remix|remaster(ed)?|version|edit|mix|unplugged|lo-?fi|slowed|reverb|sped up|instrumental|reprise|cover)\b")
});
/// "feat. Someone", "(ft. Someone)"
static FEAT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\s*[(\[]?\s*\b(ft|feat|featuring)\b\.?[^)\]]*[)\]]?"));
static CHANNEL: LazyLock<Regex> = LazyLock::new(|| re(r"\s*-\s*Topic$|VEVO$"));
static MORE_ARTISTS: LazyLock<Regex> = LazyLock::new(|| re(r"(?i),|&|;| x | feat\.? | ft\.? "));

/// The title and artist a player reports -> (artist, title) clean enough to look up lyrics.
/// `browser`: it came from a web browser (YouTube), where the video title is usually "Artist - Song".
pub fn clean(title: &str, artist: &str, browser: bool) -> (String, String) {
    let title = title.replace(['–', '—'], "-"); // all kinds of dashes -> "-"
    let title = JUNK.replace_all(&title, "");
    let mut title = title.split('|').next().unwrap_or("").to_string();
    let mut artist = CHANNEL.replace_all(artist, "").trim().to_string(); // YouTube channel names: "Artist - Topic"

    if let Some((left, right)) = title.split_once(" - ") {
        let (left, right) = (left.to_string(), right.to_string());
        if browser && !VERSION_WORD.is_match(&right) {
            (artist, title) = (left, right); // "Artist - Song"
        } else {
            title = left; // "Jhol - Acoustic", "Song - Remastered 2011", "Song - Live"
        }
    }

    // Only the first artist: "A, B & C" -> "A"
    let artist = FEAT.replace_all(&artist, "");
    let artist = MORE_ARTISTS.split(&artist).next().unwrap_or("").trim().to_string();
    let title = FEAT.replace_all(&title, "").trim_matches([' ', '-']).to_string();
    (artist, title)
}

/// Artist + title -> a simple file name: lowercase letters, digits and spaces only.
pub fn cache_key(artist: &str, title: &str) -> String {
    static NOT_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"[\W_]+"));
    NOT_WORD.replace_all(&format!("{artist} {title}").to_lowercase(), " ").trim().to_string()
}

// ---------- 2. fetch_lyrics(): from the cache folder or LRCLIB ----------

/// A song's time-stamped lyrics, as stored in the cache file.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Lyrics {
    pub artist: String,
    pub title: String,
    pub lrc: String,
    #[serde(default)]
    pub duration: Option<f64>,
    /// {"word index": seconds}, saved by the word learner
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub learned: BTreeMap<String, f64>,
    /// the cache file it came from (the word learner saves what it hears into it)
    #[serde(skip)]
    pub file: Option<PathBuf>,
}

/// Time-stamped lyrics, from the cache or LRCLIB. None if no synced lyrics exist.
/// `duration` (seconds) helps pick the right version: a cached copy whose length is off by more than 3 s
/// (a music video with an intro, an extended mix) is looked up again.
pub fn fetch_lyrics(artist: &str, title: &str, duration: Option<f64>) -> Option<Lyrics> {
    fetch_lyrics_in(&CACHE, artist, title, duration)
}

fn fetch_lyrics_in(cache: &Path, artist: &str, title: &str, duration: Option<f64>) -> Option<Lyrics> {
    let f = cache.join(format!("{}.json", cache_key(artist, title)));
    let cached = read_json::<Lyrics>(&f).map(|l| Lyrics { file: Some(f.clone()), ..l });
    if let Some(c) = &cached {
        let wrong_version = duration.is_some_and(|d| d != 0.0 && (c.duration.unwrap_or(0.0) - d).abs() > 3.0);
        if !wrong_version {
            return cached;
        }
    }

    // Offline or not found: a copy of another version still beats no lyrics at all.
    let Ok(Some(hit)) = lrclib(artist, title, duration) else { return cached };
    let text = |k: &str| hit[k].as_str().unwrap_or("").to_string();
    let data = Lyrics {
        artist: text("artistName"),
        title: text("trackName"),
        lrc: text("syncedLyrics"),
        duration: hit["duration"].as_f64(),
        learned: BTreeMap::new(),
        file: Some(f.clone()),
    };
    let _ = write_json(&f, &data);
    Some(data)
}

/// Ask LRCLIB: an exact match first, then a search, taking the result whose length is closest to the song's.
fn lrclib(artist: &str, title: &str, duration: Option<f64>) -> Result<Option<Value>, ureq::Error> {
    let synced = |r: &Value| r["syncedLyrics"].as_str().is_some_and(|s| !s.is_empty());

    let mut req = AGENT.get("https://lrclib.net/api/get").query("artist_name", artist).query("track_name", title);
    if let Some(d) = duration {
        req = req.query("duration", (d.round() as i64).to_string());
    }
    let hit = match req.call() {
        Ok(mut r) => Some(r.body_mut().read_json::<Value>()?),
        Err(ureq::Error::StatusCode(404)) => None, // 404 just means "not found"
        Err(e) => return Err(e),
    };
    if hit.as_ref().is_some_and(synced) {
        return Ok(hit);
    }

    let found: Vec<Value> =
        AGENT.get("https://lrclib.net/api/search").query("q", format!("{artist} {title}")).call()?.body_mut().read_json()?;
    let mut found: Vec<Value> = found.into_iter().filter(synced).collect();
    if let Some(d) = duration {
        let off = |r: &Value| (r["duration"].as_f64().unwrap_or(0.0) - d).abs();
        found.sort_by(|a, b| off(a).total_cmp(&off(b)));
    }
    Ok(found.into_iter().next())
}

/// Polite APIs ask clients to say who they are. Waits at most 10 seconds.
static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .user_agent(format!(
            "LyricConstellation/{VERSION} (https://github.com/1Dhairyak/Spotify-YouTube-music-visualizer-software)"
        ))
        .http_status_as_error(true)
        .build()
        .into()
});

// ---------- 3. words_for(): when each word is sung ----------

/// One word on screen: when it is sung, the word, and whether it ends its line (the looks draw those bigger).
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Word {
    pub t: f64,
    pub w: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub end: bool,
}

/// [mm:ss.xx] at the start of a line
static LINE_TAG: LazyLock<Regex> = LazyLock::new(|| re(r"\[(\d+):(\d+(?:\.\d+)?)\]"));
/// <mm:ss.xx> word  (enhanced LRC only)
pub static WORD_TAG: LazyLock<Regex> = LazyLock::new(|| re(r"<(\d+):(\d+(?:\.\d+)?)>\s*([^<]*)"));

fn seconds(minutes: &str, secs: &str) -> f64 {
    minutes.parse::<f64>().unwrap_or(0.0) * 60.0 + secs.parse::<f64>().unwrap_or(0.0)
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Lyrics -> the word list for the screen, using the times the learner heard where it has them.
///
/// Line starts always stay as LRCLIB has them. A line that is sung again (a chorus) borrows the word times
/// heard for its twin, measured from the line's start. Words that were not heard keep the spacing of the
/// guess, stretched to fit between the nearest words that were heard.
pub fn words_for(lyrics: &Lyrics) -> Vec<Word> {
    let lines = parse_lrc(&lyrics.lrc);
    let mut words = word_times(&lines);
    if lyrics.learned.is_empty() || WORD_TAG.is_match(&lyrics.lrc) {
        return words;
    }
    let learned = |i: usize| lyrics.learned.get(&i.to_string()).copied();
    let spans: Vec<_> = line_spans(&lines).into_iter().zip(lines.iter().map(|(_, body)| body.to_lowercase())).collect();

    // 1. For every line text, collect the heard offsets (seconds after the line starts) of its words.
    let mut twin: HashMap<&str, BTreeMap<usize, f64>> = HashMap::new();
    for ((start, _, first, count), text) in &spans {
        for k in 1..*count {
            if let Some(t) = learned(first + k) {
                twin.entry(text).or_default().insert(k, t - start);
            }
        }
    }

    // 2. Re-time each line: what its twins heard, then its own heard words on top.
    for ((start, next_start, first, count), text) in &spans {
        let mut got: BTreeMap<usize, f64> =
            twin.get(text.as_str()).map(|m| m.iter().map(|(&k, &offset)| (k, start + offset)).collect()).unwrap_or_default();
        got.extend((1..*count).filter_map(|k| learned(first + k).map(|t| (k, t))));
        if got.is_empty() {
            continue;
        }

        let guess: Vec<f64> = (0..*count).map(|k| words[first + k].t).collect();
        // (word number, time) for every word we know for sure, in order
        let anchors: Vec<(usize, f64)> = std::iter::once((0, *start)).chain(got.iter().map(|(&k, &t)| (k, t))).collect();
        for k in 1..*count {
            let new = match got.get(&k) {
                Some(&t) => t,
                None => {
                    // Not heard: place it between the nearest known words before (a) and after (b),
                    // keeping the guess's spacing, stretched to fit.
                    let a = *anchors.iter().filter(|x| x.0 < k).last().unwrap();
                    let stretch = match anchors.iter().find(|x| x.0 > k) {
                        Some(b) => {
                            let gap = guess[b.0] - guess[a.0];
                            (b.1 - a.1) / if gap == 0.0 { 1.0 } else { gap }
                        }
                        None => 1.0,
                    };
                    a.1 + (guess[k] - guess[a.0]) * stretch
                }
            };
            // Never before the previous word, never after the next line starts.
            let earliest = words[first + k - 1].t + 0.05;
            let latest = next_start - 0.05;
            words[first + k].t = round3(new.max(earliest).min(latest));
        }
    }
    words
}

/// LRC text -> a sorted list of (seconds, line text).
/// One line can have several time tags (a chorus written once but sung 3 times): it is listed once per tag.
pub fn parse_lrc(text: &str) -> Vec<(f64, String)> {
    let mut out = vec![];
    for raw in text.lines() {
        let body = LINE_TAG.replace_all(raw, "").trim().to_string();
        for c in LINE_TAG.captures_iter(raw) {
            out.push((seconds(&c[1], &c[2]), body.clone()));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    out
}

/// [(seconds, line)] -> one Word per sung word. The last word of each line gets end = true.
pub fn word_times(lines: &[(f64, String)]) -> Vec<Word> {
    let mut words = vec![];
    for (i, (start, body)) in lines.iter().enumerate() {
        let mut line: Vec<Word> = if WORD_TAG.is_match(body) {
            // Enhanced LRC: every word already has its own time.
            WORD_TAG
                .captures_iter(body)
                .filter(|c| !c[3].trim().is_empty())
                .map(|c| Word { t: seconds(&c[1], &c[2]), w: c[3].trim().to_string(), end: false })
                .collect()
        } else {
            // Trade-off: plain LRC only times the line, so we spread its words out by their length
            // (long words take longer to sing). The learner later replaces these guesses with what it hears.
            let line_words: Vec<&str> = body.split_whitespace().collect();
            let gap = if i + 1 < lines.len() { lines[i + 1].0 - start } else { 4.0 };
            let weights: Vec<f64> = line_words.iter().map(|w| (w.chars().count() + 2) as f64).collect();
            let total: f64 = weights.iter().sum();
            // Sing at WORD_PACE, but always finish before the next line starts.
            let span = (gap * 0.9).min(total * WORD_PACE);
            let mut before = 0.0; // the weight of the words before this one
            line_words
                .iter()
                .zip(&weights)
                .map(|(w, weight)| {
                    let t = round3(start + span * before / total);
                    before += weight;
                    Word { t, w: w.to_string(), end: false }
                })
                .collect()
        };
        if let Some(last) = line.last_mut() {
            last.end = true;
        }
        words.append(&mut line);
    }
    words
}

/// [(seconds, line)] -> for each line: (its start, the next line's start, index of its first word, its word count).
/// The word indexes match the list word_times() returns.
pub fn line_spans(lines: &[(f64, String)]) -> Vec<(f64, f64, usize, usize)> {
    let mut first_word = 0;
    lines
        .iter()
        .enumerate()
        .map(|(k, (start, body))| {
            let n_words = body.split_whitespace().count();
            let next_start = lines.get(k + 1).map_or(start + 4.0, |l| l.0);
            let span = (*start, next_start, first_word, n_words);
            first_word += n_words;
            span
        })
        .collect()
}

// ---------- 4. match_heard(): line up what Whisper heard with the lyrics (learner.rs uses it) ----------

/// Whisper's words [(song seconds, word)] heard between start and end -> {word index: seconds} for the lyric words
/// it clearly heard. "Clearly" means: in a run of 2 or more words in the same order as the lyrics (a lone "you" or
/// "the" could match anywhere), and each heard inside its own line's time.
pub fn match_heard(lines: &[(f64, String)], heard: &[(f64, String)], start: f64, end: f64) -> BTreeMap<usize, f64> {
    // compare words without capitals or punctuation: "Don't," -> "dont"
    let norm = |w: &str| w.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect::<String>();

    // The lyric words near this stretch of the song: (word, word index, line start, next line start)
    let mut lyric = vec![];
    for ((t, t_next, first, _), (_, body)) in line_spans(lines).into_iter().zip(lines) {
        if t_next > start - 1.0 && t < end + 1.0 {
            lyric.extend(body.split_whitespace().enumerate().map(|(k, w)| (norm(w), first + k, t, t_next)));
        }
    }
    let heard: Vec<(f64, String)> = heard.iter().map(|(t, w)| (*t, norm(w))).filter(|(_, w)| !w.is_empty()).collect();

    let a: Vec<&str> = lyric.iter().map(|x| x.0.as_str()).collect();
    let b: Vec<&str> = heard.iter().map(|x| x.1.as_str()).collect();
    let mut out = BTreeMap::new();
    let mut last = -1.0;
    for (i, j, size) in matching_blocks(&a, &b) {
        if size < 2 {
            continue; // a lone word matches anywhere: ignore it
        }
        for ((_, index, t, t_next), (heard_at, _)) in lyric[i..i + size].iter().zip(&heard[j..j + size]) {
            if t - 0.3 <= *heard_at && heard_at < t_next && *heard_at > last {
                out.insert(*index, round3(*heard_at));
                last = *heard_at;
            }
        }
    }
    out
}

/// The longest runs of words two lists share, in order, like a "diff" of two texts: (start in a, start in b, length).
/// A port of Python's difflib.SequenceMatcher(None, a, b, autojunk=False).get_matching_blocks().
fn matching_blocks(a: &[&str], b: &[&str]) -> Vec<(usize, usize, usize)> {
    let mut b2j: HashMap<&str, Vec<usize>> = HashMap::new(); // word -> where it appears in b
    for (j, w) in b.iter().enumerate() {
        b2j.entry(w).or_default().push(j);
    }
    // The longest run inside a[alo..ahi] and b[blo..bhi] (the earliest one, on a tie).
    let longest = |alo: usize, ahi: usize, blo: usize, bhi: usize| {
        let (mut best_i, mut best_j, mut size) = (alo, blo, 0);
        let mut run_to: HashMap<usize, usize> = HashMap::new(); // j -> length of the run ending at (i - 1, j)
        for i in alo..ahi {
            let mut next = HashMap::new();
            for &j in b2j.get(a[i]).map(Vec::as_slice).unwrap_or(&[]) {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j.checked_sub(1).and_then(|p| run_to.get(&p)).copied().unwrap_or(0) + 1;
                next.insert(j, k);
                if k > size {
                    (best_i, best_j, size) = (i + 1 - k, j + 1 - k, k);
                }
            }
            run_to = next;
        }
        (best_i, best_j, size)
    };
    // Take the longest run, then look for more on each side of it.
    let mut todo = vec![(0, a.len(), 0, b.len())];
    let mut blocks = vec![];
    while let Some((alo, ahi, blo, bhi)) = todo.pop() {
        let (i, j, k) = longest(alo, ahi, blo, bhi);
        if k > 0 {
            blocks.push((i, j, k));
            if alo < i && blo < j {
                todo.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                todo.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    blocks.sort();
    // Runs that touch become one.
    let mut out: Vec<(usize, usize, usize)> = vec![];
    for (i, j, k) in blocks {
        match out.last_mut() {
            Some(last) if last.0 + last.2 == i && last.1 + last.2 == j => last.2 += k,
            _ => out.push((i, j, k)),
        }
    }
    out
}

// ---------- 5. cover_url(): large album art from iTunes ----------

/// Large (1200 px) album art from iTunes (players only give Windows a small blurry thumbnail).
/// Only trusts a result by the same artist, so an unknown song isn't mistaken for another song with its name.
pub fn cover_url(artist: &str, title: &str) -> Option<String> {
    let found: Value = AGENT
        .get("https://itunes.apple.com/search")
        .query("term", format!("{artist} {title}"))
        .query("entity", "song")
        .query("limit", "5")
        .query("country", "US")
        .call()
        .ok()?
        .body_mut()
        .read_json()
        .ok()?;
    let a = artist.to_lowercase();
    let hit = found["results"].as_array()?.iter().find(|r| {
        let b = r["artistName"].as_str().unwrap_or("").to_lowercase();
        !a.is_empty() && (a.contains(&b) || b.contains(&a))
    })?;
    Some(hit["artworkUrl100"].as_str()?.replace("100x100", "1200x1200"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_lrc_and_word_times() {
        let lines = parse_lrc("[00:12.00]We don't talk anymore\n[00:15.50][01:00.00]Like we used to do\n[00:20.00]");
        assert_eq!(lines[0], (12.0, "We don't talk anymore".into()));
        assert_eq!(lines.last().unwrap().0, 60.0);
        let w = word_times(&lines);
        assert_eq!(w[..4].iter().map(|x| x.w.as_str()).collect::<Vec<_>>(), ["We", "don't", "talk", "anymore"]);
        assert!(w[0].t == 12.0 && w[..4].windows(2).all(|p| p[0].t < p[1].t) && w[3].t < 15.5);
        assert_eq!(w[4], Word { t: 15.5, w: "Like".into(), end: false });
        assert_eq!(w.len(), 14); // repeated [01:00] line counted twice
        assert_eq!(w.iter().filter(|x| x.end).map(|x| x.w.as_str()).collect::<Vec<_>>(), ["anymore", "do", "do"]);
    }

    #[test]
    fn enhanced_lrc_keeps_its_word_times() {
        let w = word_times(&[(5.0, "<00:05.00>hey <00:05.80>there".into())]);
        assert_eq!(w, [Word { t: 5.0, w: "hey".into(), end: false }, Word { t: 5.8, w: "there".into(), end: true }]);
    }

    #[test]
    fn clean_titles() {
        for (title, artist, browser, want) in [
            ("Charlie Puth - We Don't Talk Anymore (feat. Selena Gomez) [Official Video]", "Charlie Puth", true, ("Charlie Puth", "We Don't Talk Anymore")),
            ("We Don't Talk Anymore (feat. Selena Gomez)", "Charlie Puth, Selena Gomez", false, ("Charlie Puth", "We Don't Talk Anymore")),
            ("Shape of You - Remastered 2017", "Ed Sheeran", false, ("Ed Sheeran", "Shape of You")),
            ("Believer", "Imagine Dragons - Topic", true, ("Imagine Dragons", "Believer")),
            ("Jhol - Acoustic", "Maanu", true, ("Maanu", "Jhol")), // a version, not "Artist - Song"
            ("The Weeknd - Blinding Lights (Official Audio)", "TheWeekndVEVO", true, ("The Weeknd", "Blinding Lights")),
            ("Maroon 5 – Maps (Lyric Video) | HD", "Maroon 5", true, ("Maroon 5", "Maps")),
            ("Closer ft. Halsey", "The Chainsmokers & Halsey", false, ("The Chainsmokers", "Closer")),
        ] {
            assert_eq!(clean(title, artist, browser), (want.0.to_string(), want.1.to_string()), "{title}");
        }
    }

    #[test]
    fn cache_key_is_plain() {
        assert_eq!(cache_key("Charlie Puth", "We Don't Talk Anymore"), "charlie puth we don t talk anymore");
    }

    #[test]
    fn matching_blocks_agree_with_difflib() {
        // Python: difflib.SequenceMatcher(None, a, b, autojunk=False).get_matching_blocks(), minus its (len, len, 0) end
        let split = |s: &'static str| s.split("").filter(|c| !c.is_empty()).collect::<Vec<_>>();
        assert_eq!(matching_blocks(&split("abxcd"), &split("abcd")), [(0, 0, 2), (3, 2, 2)]);
        assert_eq!(matching_blocks(&split("qabxcabcd"), &split("abycdf")), [(1, 0, 2), (7, 3, 2)]);
    }

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lc-test-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn cached_version_is_used_without_network() {
        let dir = tmp_dir("cache");
        write_json(&dir.join("a b.json"), &serde_json::json!({"artist": "A", "title": "B", "lrc": "x", "duration": 200})).unwrap();
        // within 3 s of the cached length (or no length): never reaches the network
        assert_eq!(fetch_lyrics_in(&dir, "A", "B", Some(202.0)).unwrap().lrc, "x");
        assert_eq!(fetch_lyrics_in(&dir, "A", "B", None).unwrap().lrc, "x");
    }

    #[test]
    fn damaged_json_reads_as_default() {
        let dir = tmp_dir("bad");
        std::fs::write(dir.join("bad.json"), r#"{"half": "#).unwrap();
        assert!(read_json::<Value>(&dir.join("bad.json")).is_none() && read_json::<Value>(&dir.join("missing.json")).is_none());
    }

    #[test]
    fn learned_word_times() {
        // Heard words move, unheard ones keep their spacing, the repeated line borrows them.
        let lrc = "[00:10.00]I miss the taste of a sweet life\n[00:14.00]Hello there\n[00:20.00]I miss the taste of a sweet life\n[00:24.00]";
        let heard: Vec<(f64, String)> = [(10.02, "I"), (11.1, "miss"), (11.4, "the"), (11.9, "taste"), (12.5, "of"), (13.0, "sweet"), (25.0, "noise")]
            .map(|(t, w)| (t, w.to_string()))
            .into();
        let got = match_heard(&parse_lrc(lrc), &heard, 9.5, 14.0);
        assert_eq!(got, BTreeMap::from([(0, 10.02), (1, 11.1), (2, 11.4), (3, 11.9), (4, 12.5)])); // "sweet" alone (no run of 2) is not trusted
        let learned = got.iter().map(|(i, t)| (i.to_string(), *t)).collect();
        let w = words_for(&Lyrics { lrc: lrc.into(), learned, ..Default::default() });
        assert_eq!(w[..5].iter().map(|x| x.t).collect::<Vec<_>>(), [10.0, 11.1, 11.4, 11.9, 12.5]);
        assert!(12.5 < w[5].t && w[5].t < w[6].t && w[6].t < 14.0);
        let chorus: Vec<f64> = w[10..15].iter().map(|x| ((x.t - 20.0) * 100.0).round() / 100.0).collect();
        assert_eq!(chorus, [0.0, 1.1, 1.4, 1.9, 2.5]); // the chorus repeat, from 20 s
        assert!(words_for(&Lyrics { lrc: lrc.into(), ..Default::default() })[1].t < 11.0); // nothing learned: the guess
    }
}
