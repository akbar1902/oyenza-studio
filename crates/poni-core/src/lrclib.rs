//! LRCLIB (https://lrclib.net) request building and response parsing.
//!
//! LRCLIB is a free, open lyrics database with an open API (no key; a
//! descriptive User-Agent is requested). HTTP itself lives in the Windows
//! crate; this module only builds URLs, cleans up messy media metadata and
//! picks the best record.

use crate::lrc::parse_lrc;
use crate::urlenc::with_query;
use serde::{Deserialize, Serialize};

pub const API_BASE: &str = "https://lrclib.net/api";

/// Lyrics with fewer lines of text than this are stubs (a title, a lone
/// "♪"), not lyrics to show.
pub const MIN_LINES: usize = 4;

/// Synced lyrics stay in sync only when the record is about as long as what
/// plays; a music video with an intro or a radio edit would otherwise light
/// up the wrong lines. 12 s tolerates typical YouTube end-screens / outros
/// while still catching videos with long cinematic intros or radio edits.
pub const MAX_SYNC_DRIFT_S: f64 = 12.0;

/// Lowest [`match_score`] that counts as the same song.
pub const MIN_SCORE: i32 = 40;

/// Separators between artist and song in video titles: hyphen, en dash, em dash.
const SEPARATORS: [&str; 3] = [" - ", " \u{2013} ", " \u{2014} "];

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TrackQuery {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Whole seconds; 0 when unknown.
    pub duration_s: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LrclibRecord {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub track_name: String,
    #[serde(default)]
    pub artist_name: String,
    #[serde(default)]
    pub album_name: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub instrumental: bool,
    #[serde(default)]
    pub plain_lyrics: Option<String>,
    #[serde(default)]
    pub synced_lyrics: Option<String>,
}

impl LrclibRecord {
    pub fn has_synced(&self) -> bool {
        self.synced_lyrics.as_deref().is_some_and(|s| !s.trim().is_empty())
    }
    pub fn has_plain(&self) -> bool {
        self.plain_lyrics.as_deref().is_some_and(|s| !s.trim().is_empty())
    }
    /// Synced lyrics with at least [`MIN_LINES`] timed lines of text.
    pub fn has_full_synced(&self) -> bool {
        self.synced_lyrics.as_deref().is_some_and(|s| {
            let l = parse_lrc(s);
            l.synced && l.text_lines() >= MIN_LINES
        })
    }
    /// Plain lyrics with at least [`MIN_LINES`] lines of text.
    pub fn has_full_plain(&self) -> bool {
        self.plain_lyrics.as_deref().is_some_and(|s| s.lines().filter(|l| !l.trim().is_empty()).count() >= MIN_LINES)
    }
}

/// Whether lyrics timed for a `record_s`-second recording line up with a
/// `playing_s`-second track. Unknown lengths pass.
pub fn timing_fits(record_s: Option<f64>, playing_s: u32) -> bool {
    match record_s {
        Some(d) if d > 0.0 && playing_s > 0 => (d - playing_s as f64).abs() <= MAX_SYNC_DRIFT_S,
        _ => true,
    }
}

/// `/api/get` — exact signature match (title, artist, album, duration ±2 s).
pub fn get_url(q: &TrackQuery) -> String {
    let dur = if q.duration_s > 0 { q.duration_s.to_string() } else { String::new() };
    with_query(
        &format!("{API_BASE}/get"),
        &[("track_name", &q.title), ("artist_name", &q.artist), ("album_name", &q.album), ("duration", &dur)],
    )
}

/// `/api/search` — fuzzy fallback by title + artist.
pub fn search_url(q: &TrackQuery) -> String {
    with_query(&format!("{API_BASE}/search"), &[("track_name", &q.title), ("artist_name", &q.artist)])
}

/// `/api/search?q=...` — free-text search across title, artist and album (the
/// same endpoint lrclib.net's website search bar uses).
pub fn query_search_url(query: &str) -> String {
    with_query(&format!("{API_BASE}/search"), &[("q", query)])
}

pub fn parse_get(json: &str) -> Result<LrclibRecord, String> {
    serde_json::from_str(json).map_err(|e| e.to_string())
}

pub fn parse_search(json: &str) -> Result<Vec<LrclibRecord>, String> {
    serde_json::from_str(json).map_err(|e| e.to_string())
}

/// Pick the best search hit: prefer synced lyrics, close duration and a
/// matching normalised title/artist. Stubs (see [`MIN_LINES`]) never win.
pub fn best_match<'a>(records: &'a [LrclibRecord], q: &TrackQuery) -> Option<&'a LrclibRecord> {
    records
        .iter()
        .filter_map(|r| {
            let synced = r.has_full_synced();
            if !(synced || r.has_full_plain() || r.instrumental) {
                return None;
            }
            match_score(q, &r.track_name, &r.artist_name, r.duration, synced).map(|s| (s, r))
        })
        .max_by_key(|(s, _)| *s)
        .filter(|(s, _)| *s >= MIN_SCORE)
        .map(|(_, r)| r)
}

/// Pick the best hit from a title-only search (used only as a fallback when
/// the reported artist is a YouTube channel or a different script). Stricter
/// than [`best_match`]: requires an exact title (or core-title) match and,
/// when duration is known, a close duration (`<= max_drift_s`).
pub fn best_match_title_only<'a>(records: &'a [LrclibRecord], q: &TrackQuery, max_drift_s: f64) -> Option<&'a LrclibRecord> {
    let want_title = fold(&q.title);
    let want_core = fold(&bare_title(&q.title));
    if want_title.is_empty() && want_core.is_empty() {
        return None;
    }
    records
        .iter()
        .filter_map(|r| {
            let synced = r.has_full_synced();
            if !(synced || r.has_full_plain() || r.instrumental) {
                return None;
            }
            let t = fold(&r.track_name);
            let t_core = fold(&bare_title(&r.track_name));
            let title_pts = if !want_title.is_empty() && t == want_title {
                40
            } else if !want_core.is_empty() && t_core == want_core {
                35
            } else {
                return None;
            };
            let dur_pts = if q.duration_s > 0 {
                let d = r.duration.filter(|d| *d > 0.0)?;
                let diff = (d - q.duration_s as f64).abs();
                if diff > max_drift_s {
                    return None;
                }
                if diff <= 2.0 {
                    30
                } else if diff <= 6.0 {
                    20
                } else {
                    10
                }
            } else {
                0
            };
            let sync_pts = if synced && timing_fits(r.duration, q.duration_s) {
                30
            } else if synced {
                10
            } else {
                0
            };
            Some((title_pts + dur_pts + sync_pts, r))
        })
        .max_by_key(|(s, _)| *s)
        .map(|(_, r)| r)
}

/// How well a candidate fits the query; `None` when the title doesn't match
/// at all. Title, artist, duration and synced lyrics add up; compare with
/// [`MIN_SCORE`].
pub fn match_score(q: &TrackQuery, title: &str, artist: &str, duration_s: Option<f64>, synced: bool) -> Option<i32> {
    let want_title = fold(&q.title);
    let want_artist = fold(&q.artist);
    let t = fold(title);
    let a = fold(artist);
    if t.is_empty() || want_title.is_empty() {
        return None;
    }

    let want_core = fold(&bare_title(&q.title));
    let t_core = fold(&bare_title(title));
    let mut score = if t == want_title {
        40
    } else if !t_core.is_empty() && !want_core.is_empty() && t_core == want_core {
        35
    } else if title_contains_word_bounded(&t, &want_title) || (!t_core.is_empty() && !want_core.is_empty() && title_contains_word_bounded(&t_core, &want_core)) {
        25
    } else if safe_contains(&t, &want_title) || (!t_core.is_empty() && !want_core.is_empty() && safe_contains(&t_core, &want_core)) {
        20
    } else if token_overlap(&want_core, &t_core) >= 0.75 {
        20
    } else {
        return None;
    };

    if !want_artist.is_empty() {
        let want_sq = want_artist.replace(' ', "");
        let a_sq = a.replace(' ', "");
        let want_primary = fold(&primary_artist(&q.artist));
        let a_primary = fold(&primary_artist(artist));
        if a == want_artist || (!a_sq.is_empty() && a_sq == want_sq) {
            score += 30;
        } else if !want_primary.is_empty() && want_primary == a_primary {
            score += 26;
        } else if artists_share_member(&q.artist, artist) {
            score += 22;
        } else if !a.is_empty() && (safe_contains(&a, &want_artist) || safe_contains(&a_sq, &want_sq)) {
            score += 18;
        } else if !a.is_empty() && token_overlap(&want_artist, &a) >= 0.5 {
            score += 12;
        } else if !a.is_empty() {
            score -= 15;
        }
    }

    if q.duration_s > 0 {
        if let Some(d) = duration_s.filter(|d| *d > 0.0) {
            let diff = (d - q.duration_s as f64).abs();
            if diff <= 2.0 {
                score += 25;
            } else if diff <= 6.0 {
                score += 15;
            } else if diff <= 12.0 {
                score += 5;
            } else if diff > 30.0 {
                score -= 15;
            }
        }
    }

    if synced {
        score += if timing_fits(duration_s, q.duration_s) { 30 } else { 10 };
    }
    Some(score)
}

/// Whether the shorter string appears in the longer one on whole word
/// boundaries (e.g. "shallow" inside "shallow radio edit", not "go" inside
/// "indigo").
fn title_contains_word_bounded(a: &str, b: &str) -> bool {
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    if short.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(pos) = long[from..].find(short) {
        let start = from + pos;
        let end = start + short.len();
        let left_ok = start == 0 || long.as_bytes()[start - 1] == b' ';
        let right_ok = end == long.len() || long.as_bytes()[end] == b' ';
        if left_ok && right_ok {
            return true;
        }
        from = start + 1;
        while from < long.len() && !long.is_char_boundary(from) {
            from += 1;
        }
    }
    false
}

/// Substring containment guarded against tiny 1–2 char false positives.
fn safe_contains(a: &str, b: &str) -> bool {
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    short.chars().count() >= 3 && long.contains(short)
}

/// Fraction of words shared by `a` and `b` relative to the larger word set.
fn token_overlap(a: &str, b: &str) -> f64 {
    let wa: Vec<&str> = a.split_whitespace().collect();
    let wb: Vec<&str> = b.split_whitespace().collect();
    if wa.is_empty() || wb.is_empty() {
        return 0.0;
    }
    let common = wa.iter().filter(|w| wb.contains(w)).count();
    let denom = wa.len().max(wb.len());
    common as f64 / denom as f64
}

/// Whether two artist strings share at least one credited artist name.
fn artists_share_member(a: &str, b: &str) -> bool {
    let pa = artist_parts(a);
    let pb = artist_parts(b);
    pa.iter().any(|x| {
        let fx = fold(x);
        let sx = fx.replace(' ', "");
        !fx.is_empty()
            && pb.iter().any(|y| {
                let fy = fold(y);
                !fy.is_empty() && (fx == fy || sx == fy.replace(' ', ""))
            })
    })
}

/// Lowercase, fold common Latin diacritics, strip apostrophes, replace other
/// punctuation with spaces, and collapse whitespace for comparisons.
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = true;
    for c in s.chars() {
        // Apostrophes inside contractions ("Don't" vs "Dont", "I'm" vs "Im")
        // vanish instead of splitting words.
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '`') {
            continue;
        }
        for lc in c.to_lowercase() {
            if let Some(ascii) = fold_latin(lc) {
                out.push_str(ascii);
                last_space = false;
            } else if lc.is_alphanumeric() {
                out.push(lc);
                last_space = false;
            } else if !last_space {
                out.push(' ');
                last_space = true;
            }
        }
    }
    out.trim_end().to_string()
}

/// Map common accented Latin letters and ligatures to plain ASCII so
/// "Beyoncé" / "Déjà Vu" / "Måneskin" match "Beyonce" / "Deja Vu" / "Maneskin".
fn fold_latin(c: char) -> Option<&'static str> {
    Some(match c {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'í' | 'ì' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'ú' | 'ù' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'ž' | 'ź' | 'ż' => "z",
        'š' | 'ś' | 'ŝ' | 'ş' => "s",
        'ł' | 'ĺ' | 'ļ' | 'ľ' => "l",
        'đ' | 'ð' | 'ď' => "d",
        'ğ' | 'ĝ' | 'ġ' | 'ģ' => "g",
        'ř' | 'ŕ' | 'ŗ' => "r",
        'ť' | 'ţ' | 'ŧ' => "t",
        'ß' => "ss",
        'æ' => "ae",
        'œ' => "oe",
        _ => return None,
    })
}

/// Clean media metadata coming from players and browsers so it matches the
/// database: strips "(Official Video)", "[4K UPGRADE]", "M/V", "[Lyrics]",
/// "[Sub Thai]", "(Lirik dan Terjemahan)", "- Remastered 2011",
/// "VEVO"/" - Topic" channel suffixes, and splits
/// "Artist - Title" (or "Title – Artist") titles that browsers report with
/// the channel as artist.
pub fn normalize_query(q: &TrackQuery) -> TrackQuery {
    let mut artist = q.artist.trim().to_string();
    let mut title = q.title.trim().to_string();

    for suffix in [" - topic", "vevo", " official channel", " official music", " - official", " official"] {
        if let Some(stripped) = strip_suffix_ascii_ci(&artist, suffix) {
            let trimmed = stripped.trim();
            if !trimmed.is_empty() {
                artist = trimmed.to_string();
            }
        }
    }

    // "Artist - Title" or "Title – Artist" in the title (YouTube/browser sessions).
    if let Some((left, right)) = split_title(&title) {
        if artist.is_empty() || names_artist(left, &artist) {
            (artist, title) = (strip_decorations(left), right.to_string());
        } else if is_artist(right, &artist) {
            (artist, title) = (strip_decorations(right), left.to_string());
        }
    }

    let title = clean_title(&title);
    let album = strip_decorations(&q.album);
    TrackQuery { title, artist, album, duration_s: q.duration_s }
}

/// A song name without upload noise, "feat." parts or wrapping quotes.
fn clean_title(s: &str) -> String {
    let mut title = strip_decorations(s);
    // Remove "feat." parts from the title; LRCLIB keys usually omit them.
    // ASCII-only matching keeps byte offsets valid for the original string
    // (`to_lowercase` changes the length of e.g. "İ" and the Kelvin sign).
    for marker in ["(feat.", "(ft.", "[feat.", "[ft.", "feat.", "ft.", "(feat ", "(ft ", "[feat ", "[ft ", "(with "] {
        if let Some(i) = find_marker(&title, marker) {
            title = title[..i].trim().to_string();
        }
    }
    unquote(&title)
}

/// Strip non-essential trailing metadata ("(From ...)", "(OST ...)", "(Live)",
/// "(Acoustic)", "#hashtags", " | Label", " - Radio Edit") to get a bare core
/// title for fallback matching. Never empties a non-empty title.
pub fn bare_title(s: &str) -> String {
    let mut out = clean_title(s);
    if out.is_empty() {
        return out;
    }
    // Trailing " | ..." or " // ..." (e.g. "Kangen | Aquarius Musikindo").
    for sep in [" | ", " // "] {
        if let Some(i) = out.find(sep) {
            let head = out[..i].trim();
            if !head.is_empty() {
                out = head.to_string();
            }
        }
    }
    // Trailing hashtags ("Pendampingmu #TahtaHatiku", "Song #shorts #lyrics").
    loop {
        let trimmed = out.trim_end();
        if let Some(last_space) = trimmed.rfind(' ') {
            if trimmed[last_space + 1..].starts_with('#') {
                let head = trimmed[..last_space].trim_end();
                if !head.is_empty() {
                    out = head.to_string();
                    continue;
                }
            }
        }
        break;
    }
    // Trailing bracketed groups ("(From ...)", "(Live)", "(OST ...)", "[Deluxe]").
    loop {
        let mut stripped = false;
        for (open, close) in [('(', ')'), ('[', ']'), ('\u{3010}', '\u{3011}'), ('\u{FF08}', '\u{FF09}'), ('\u{FF3B}', '\u{FF3D}')] {
            if out.ends_with(close) {
                let before_close = out.len() - close.len_utf8();
                if let Some(a) = out[..before_close].rfind(open) {
                    let head = out[..a].trim();
                    if !head.is_empty() {
                        out = head.to_string();
                        stripped = true;
                        break;
                    }
                }
            }
        }
        if !stripped {
            break;
        }
    }
    // Trailing version/edition after " - " ("Song - Live", "Song - Acoustic", "Song - Radio Edit").
    if let Some(i) = out.rfind(" - ") {
        let tail = out[i + 3..].to_lowercase();
        let is_edition = [
            "live", "acoustic", "radio", "single", "album", "remix", "version", "ver.", "ver",
            "edit", "remaster", "deluxe", "bonus", "demo", "slowed", "sped up", "instrumental",
            "karaoke", "ost", "soundtrack", "from ",
        ]
        .iter()
        .any(|k| tail.contains(k));
        if is_edition {
            let head = out[..i].trim();
            if !head.is_empty() {
                out = head.to_string();
            }
        }
    }
    unquote(&out)
}

/// Split a collaboration string ("A, B & C", "A feat. B", "A X B") into
/// individual credited artists.
pub fn artist_parts(artist: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for chunk in artist.split([',', '&', ';', '/']) {
        for sub in chunk.split(" \u{00D7} ") {
            split_artist_keywords(sub, &mut parts);
        }
    }
    parts
}

fn split_artist_keywords(mut s: &str, out: &mut Vec<String>) {
    const KW: [&str; 7] = [" feat.", " feat ", " ft.", " ft ", " featuring ", " with ", " x "];
    loop {
        let next = KW.iter().filter_map(|kw| find_ascii_ci(s, kw).map(|i| (i, kw.len()))).min_by_key(|(i, _)| *i);
        match next {
            Some((i, len)) => {
                let head = s[..i].trim();
                if !head.is_empty() {
                    out.push(head.to_string());
                }
                s = s[i + len..].trim();
            }
            None => {
                let tail = s.trim();
                if !tail.is_empty() {
                    out.push(tail.to_string());
                }
                break;
            }
        }
    }
}

/// The first credited artist ("A, B & C" → "A", "A feat. B" → "A").
pub fn primary_artist(artist: &str) -> String {
    artist_parts(artist).into_iter().next().unwrap_or_else(|| artist.trim().to_string())
}

/// For a browser / YouTube session whose channel names neither side of "A - B"
/// (a lyric channel, a record label): the title read as "Artist - Song", the
/// usual order, then as "Song - Artist", plus CJK "Artist「Song」" and "A | B"
/// forms, to try in turn. Only for video sources: player titles like
/// "Song - Live" have no artist in them.
pub fn title_guesses(q: &TrackQuery) -> Vec<TrackQuery> {
    let mut guesses: Vec<TrackQuery> = Vec::new();
    let mut push = |artist_raw: &str, song_raw: &str| {
        let artist = strip_decorations(artist_raw);
        let title = clean_title(song_raw);
        if !artist.is_empty() && !title.is_empty() {
            let g = TrackQuery { title, artist, album: String::new(), duration_s: q.duration_s };
            if !guesses.contains(&g) {
                guesses.push(g);
            }
        }
    };

    // Strip trailing " | Label" / " // Extra" when there's a dash on the left
    // ("Dewa 19 - Kangen | Aquarius Musikindo" -> "Dewa 19 - Kangen").
    let candidate = strip_trailing_pipe_for_dash(&q.title);

    if let Some((left, right)) = split_title(&candidate) {
        push(left, right);
        // Handle "Artist - Song - Extra" (e.g. "Artist - Song - Official Video"
        // or "Artist - Song - Label") where `right` still has a dash.
        if let Some((r_left, _)) = split_title(right) {
            push(left, r_left);
        }
        push(right, left);
        return guesses;
    }

    // Japanese / East Asian format: "Artist「Song」" or "Artist『Song』".
    for (open, close) in [('\u{300C}', '\u{300D}'), ('\u{300E}', '\u{300F}')] {
        if let Some(a) = q.title.find(open) {
            let inner_start = a + open.len_utf8();
            if let Some(len) = q.title[inner_start..].find(close) {
                let before = q.title[..a].trim();
                let inside = q.title[inner_start..inner_start + len].trim();
                if !before.is_empty() && !inside.is_empty() {
                    push(before, inside);
                    return guesses;
                }
            }
        }
    }

    // Pipe-separated video titles ("Artist | Song") when neither side is noise.
    if let Some((left, right)) = q.title.split_once(" | ") {
        let (left, right) = (left.trim(), right.trim());
        if !left.is_empty() && !right.is_empty() && !is_noise(left) && !is_noise(right) {
            push(left, right);
            push(right, left);
        }
    }

    guesses
}

/// If `s` has `" - "` before `" | "` or `" // "`, drop the trailing pipe/slash
/// segment (typically a record label or channel name).
fn strip_trailing_pipe_for_dash(s: &str) -> String {
    for sep in [" | ", " // "] {
        if let Some(i) = s.find(sep) {
            let head = s[..i].trim();
            if split_title(head).is_some() {
                return head.to_string();
            }
        }
    }
    s.to_string()
}

/// The title split at its first artist/song separator.
fn split_title(title: &str) -> Option<(&str, &str)> {
    SEPARATORS
        .iter()
        .filter_map(|sep| title.find(sep).map(|i| (i, sep.len())))
        .min_by_key(|(i, _)| *i)
        .map(|(i, n)| (title[..i].trim(), title[i + n..].trim()))
        .filter(|(l, r)| !l.is_empty() && !r.is_empty())
}

/// Folded and without spaces: channel names are often "TheLanterns".
fn squash(s: &str) -> String {
    fold(s).replace(' ', "")
}

/// Whether the left side of "A - B" names `artist` (often the channel:
/// "TheLanternsVEVO", "The Lanterns Music").
fn names_artist(side: &str, artist: &str) -> bool {
    let (side, artist) = (squash(&strip_decorations(side)), squash(artist));
    !side.is_empty() && !artist.is_empty() && (artist.contains(&side) || side.contains(&artist))
}

/// Whether the right side of "A - B" is the artist itself, so the title is
/// "Song – Artist". Stricter than [`names_artist`]: "Song - Band Remix" by
/// "Band" stays one title.
fn is_artist(side: &str, artist: &str) -> bool {
    let (side, artist) = (squash(&strip_decorations(side)), squash(artist));
    !side.is_empty() && (side == artist || artist.starts_with(&side))
}

/// Words that mark a bracketed part ("(Official Video)", "[4K UPGRADE]") as
/// upload noise rather than part of the song's name. Stored folded (ASCII, no
/// accents) to match [`fold`].
const NOISE_WORDS: &[&str] = &[
    "official", "oficial", "officiel", "video", "videoclip", "lyric", "lyrics", "lirik", "liriklagu", "lyrical",
    "videolyric", "videolirik", "visualizer", "visualiser", "audio", "hd", "hq", "uhd", "4k", "8k", "1080p", "720p",
    "60fps", "mv", "pv", "explicit", "karaoke",
    // Lyrics, subtitles and translations on fan and label uploads: "[Sub Thai]",
    // "(Lirik dan Terjemahan)", "[Vietsub]", "(Legendado)", "(Letra)".
    "letra", "paroles", "testo", "romanized", "romaji", "sub", "subs", "subbed", "subtitle", "subtitles", "subtitled",
    "subtitulos", "engsub", "subeng", "thaisub", "indosub", "subindo", "vietsub", "subesp", "terjemahan", "terjemah",
    "translation", "translated", "legendado", "legendada", "subtitulado", "subtitulada", "traducida", "traducido",
    "traduccion", "traducao", "traduction", "traduzione", "ubersetzung",
];

/// Multi-word folded phrases that mark a bracketed or trailing tag as noise
/// without stripping generic single words from real titles.
const NOISE_PHRASES: &[&str] = &[
    "color coded",
    "music video",
    "lyric video",
    "lirik video",
    "video lirik",
    "video musik",
    "musik video",
    "video klip",
    "klip resmi",
    "performance video",
    "live performance",
    "easy lyrics",
    "with lyrics",
    "on screen",
    "lirik lagu",
    "radio edit",
    "single version",
    "album version",
    "original soundtrack",
    "official soundtrack",
    "kan rom eng",
    "han rom eng",
    "han rom indo",
    "kan rom indo",
];

/// The same tags where words aren't split by spaces, found anywhere in the
/// bracket: Thai "ซับไทย" (Thai subs), "แปลไทย" / "คำแปล" (translation),
/// "เนื้อเพลง" (lyrics); Korean "자막" (subtitles), "가사" (lyrics), "해석" /
/// "번역" (translation); Chinese and Japanese "字幕" / "中字" (subtitles),
/// "歌詞" / "歌词" (lyrics), "和訳" / "翻譯" / "翻译" (translation). Vietnamese
/// "lời bài hát" (lyrics) is a phrase.
const NOISE_PARTS: &[&str] = &[
    "ซับไทย", "แปลไทย", "คำแปล", "เนื้อเพลง", "자막", "가사", "해석", "번역", "字幕", "中字", "歌詞", "歌词", "和訳", "翻譯", "翻译",
    "lời bài hát",
];

/// Unbracketed tags at the end of a title ("GANGNAM STYLE M/V"). Single words
/// like "Video" are left alone: "Home Video" is a song. Longer tags come
/// before the tags they end with.
const NOISE_TAILS: &[&str] = &[
    " official music video",
    " official lyric video",
    " official lirik video",
    " official visualizer",
    " official video",
    " official audio",
    " official mv",
    " color coded lyrics",
    " music video",
    " lyric video",
    " lirik video",
    " video lirik",
    " video musik",
    " video klip",
    " full lyrics",
    " lirik lagu",
    " m/v",
    " mv",
    " lirik dan terjemahan",
    " lirik terjemahan",
    " lyrics + vietsub",
    " sub thai",
    " thai sub",
    " sub indo",
    " indo sub",
    " eng sub",
    " engsub",
    " thaisub",
    " indosub",
    " vietsub",
];

fn is_noise(inner: &str) -> bool {
    let f = fold(inner);
    // Thai tone marks aren't alphanumeric, so `fold` would split "เนื้อเพลง":
    // match the parts against the bracket as written.
    let lower = inner.to_lowercase();
    f.contains("remaster")
        || f == "m v"
        || f.split(' ').any(|w| NOISE_WORDS.contains(&w))
        || NOISE_PHRASES.iter().any(|p| f.contains(p))
        || NOISE_PARTS.iter().any(|p| lower.contains(p))
}

fn strip_decorations(s: &str) -> String {
    let mut out = s.trim().to_string();
    // Bracketed noise anywhere: (Official Video), [Lyrics], (4K Remaster), …
    'groups: loop {
        for (open, close) in [('(', ')'), ('[', ']'), ('\u{3010}', '\u{3011}'), ('\u{FF08}', '\u{FF09}'), ('\u{FF3B}', '\u{FF3D}')] {
            let mut end = out.len();
            while let Some(a) = out[..end].rfind(open) {
                let inner_start = a + open.len_utf8();
                if let Some(len) = out[inner_start..].find(close) {
                    if is_noise(&out[inner_start..inner_start + len]) {
                        let rest = &out[inner_start + len + close.len_utf8()..];
                        out = format!("{} {}", out[..a].trim_end(), rest.trim_start()).trim().to_string();
                        continue 'groups;
                    }
                }
                end = a;
            }
        }
        break;
    }
    // "Song | Official Video" or "Song // Lirik Terjemahan".
    for sep in [" | ", " // "] {
        if let Some(i) = out.rfind(sep) {
            if is_noise(&out[i + sep.len()..]) {
                out = out[..i].trim().to_string();
            }
        }
    }
    // Unbracketed tags at the end; never down to nothing.
    while let Some(rest) = NOISE_TAILS.iter().find_map(|t| strip_suffix_ascii_ci(&out, t)) {
        let trimmed = trim_dangling_sep(rest);
        if trimmed.is_empty() {
            break;
        }
        out = trimmed.to_string();
    }
    // " - Remastered 2011" or " - Official Video" or " - Lyrics" style suffixes.
    // The separator is searched in `out` itself so the index is valid for slicing.
    for sep in SEPARATORS {
        if let Some(i) = out.rfind(sep) {
            let tail_raw = &out[i + sep.len()..];
            let tail = tail_raw.to_lowercase();
            let strip = is_noise(tail_raw)
                || tail.contains("remaster")
                || (tail.contains("live") && tail.contains("version"))
                || tail.starts_with("mono");
            if strip {
                let head = out[..i].trim();
                if !head.is_empty() {
                    out = head.to_string();
                }
            }
        }
    }
    out
}

/// Remove a dangling trailing separator left behind after stripping a noise
/// tail (e.g. "Paper Boats - Official Video" -> "Paper Boats -" -> "Paper Boats").
fn trim_dangling_sep(s: &str) -> &str {
    let mut s = s.trim_end();
    loop {
        let next = s
            .strip_suffix(" -")
            .or_else(|| s.strip_suffix(" \u{2013}"))
            .or_else(|| s.strip_suffix(" \u{2014}"))
            .or_else(|| s.strip_suffix(" |"))
            .or_else(|| s.strip_suffix(" //"))
            .or_else(|| s.strip_suffix(" :"));
        match next {
            Some(trimmed) => s = trimmed.trim_end(),
            None => return s,
        }
    }
}

/// `s` without a trailing ASCII `suffix`, compared case-insensitively.
fn strip_suffix_ascii_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let at = s.len().checked_sub(suffix.len())?;
    (s.is_char_boundary(at) && s.as_bytes()[at..].eq_ignore_ascii_case(suffix.as_bytes())).then(|| &s[..at])
}

/// A song name wrapped in quotes ("'Paper Boats'", K-pop uploads) without them.
fn unquote(s: &str) -> String {
    for (open, close) in [
        ('\'', '\''),
        ('"', '"'),
        ('\u{2018}', '\u{2019}'),
        ('\u{201C}', '\u{201D}'),
        ('\u{300C}', '\u{300D}'),
        ('\u{300E}', '\u{300F}'),
    ] {
        if let Some(inner) = s.strip_prefix(open).and_then(|r| r.strip_suffix(close)) {
            if !inner.trim().is_empty() && !inner.contains(close) {
                return inner.trim().to_string();
            }
        }
    }
    s.to_string()
}

/// Byte index of the first ASCII-case-insensitive occurrence of `needle` in
/// `hay`. Only ASCII letters are folded, so the index always lies on a char
/// boundary of `hay` and can be used to slice it.
pub fn find_ascii_ci(hay: &str, needle: &str) -> Option<usize> {
    find_ascii_ci_from(hay, needle, 0)
}

fn find_ascii_ci_from(hay: &str, needle: &str, from: usize) -> Option<usize> {
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    if n.is_empty() {
        return (from <= h.len()).then_some(from);
    }
    if n.len() > h.len() {
        return None;
    }
    (from..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

/// Where a "feat." style `marker` starts in `title`, if it does so after some
/// text and at a word start ("Defeat." and "Left." are not markers).
fn find_marker(title: &str, marker: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = find_ascii_ci_from(title, marker, from) {
        let at_word_start = marker.starts_with(['(', '['])
            || title[..i].chars().next_back().is_some_and(|c| !c.is_alphanumeric());
        if i > 0 && at_word_start {
            return Some(i);
        }
        from = i + 1;
        // Step to the next char boundary (the match start is ASCII, so i + 1 is one).
        while from < title.len() && !title.is_char_boundary(from) {
            from += 1;
        }
    }
    None
}

/// Stable file-name-safe cache key for a query.
pub fn cache_key(q: &TrackQuery) -> String {
    // FNV-1a 64-bit over the folded fields.
    let mut h: u64 = 0xcbf29ce484222325;
    for part in [fold(&q.artist), fold(&q.title), q.duration_s.to_string()] {
        for b in part.bytes().chain(std::iter::once(0u8)) {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(title: &str, artist: &str, album: &str, d: u32) -> TrackQuery {
        TrackQuery { title: title.into(), artist: artist.into(), album: album.into(), duration_s: d }
    }

    #[test]
    fn builds_urls() {
        let u = get_url(&q("Paper Boats", "The Lanterns", "Harbor", 201));
        assert_eq!(
            u,
            "https://lrclib.net/api/get?track_name=Paper%20Boats&artist_name=The%20Lanterns&album_name=Harbor&duration=201"
        );
        let s = search_url(&q("Paper Boats", "", "", 0));
        assert_eq!(s, "https://lrclib.net/api/search?track_name=Paper%20Boats");
    }

    #[test]
    fn normalizes_browser_metadata() {
        let n = normalize_query(&q("The Lanterns - Paper Boats (Official Video)", "TheLanternsVEVO", "", 0));
        assert_eq!(n.artist, "The Lanterns");
        assert_eq!(n.title, "Paper Boats");
        let n = normalize_query(&q("Paper Boats - Remastered 2011", "The Lanterns", "", 0));
        assert_eq!(n.title, "Paper Boats");
        let n = normalize_query(&q("Paper Boats (feat. Someone)", "The Lanterns - Topic", "", 0));
        assert_eq!(n.title, "Paper Boats");
        assert_eq!(n.artist, "The Lanterns");
        // A hyphen in a real title with a non-matching artist stays put.
        let n = normalize_query(&q("Up - Down", "Other Band", "", 0));
        assert_eq!(n.title, "Up - Down");
    }

    #[test]
    fn normalizes_video_titles() {
        let n = |title: &str, channel: &str| {
            let n = normalize_query(&q(title, channel, "", 0));
            (n.artist, n.title)
        };
        let pair = |a: &str, t: &str| (a.to_string(), t.to_string());
        // Song first, en dash, extra tags.
        assert_eq!(n("Paper Boats (Official Music Video) [4K UPGRADE] \u{2013} The Lanterns", "The Lanterns"), pair("The Lanterns", "Paper Boats"));
        assert_eq!(n("The Lanterns \u{2013} Paper Boats (Official Video Remastered)", "The Lanterns Official"), pair("The Lanterns", "Paper Boats"));
        assert_eq!(n("The Lanterns \u{2014} Paper Boats", "TheLanternsVEVO"), pair("The Lanterns", "Paper Boats"));
        assert_eq!(n("The Lanterns - Paper Boats (Official Video) (4K Remaster)", "The Lanterns"), pair("The Lanterns", "Paper Boats"));
        assert_eq!(
            n("The Lanterns - Paper Boats ft. Someone [Official Video] Harbor Soundtrack", "The Lanterns Music"),
            pair("The Lanterns", "Paper Boats")
        );
        assert_eq!(n("LANTERNS - PAPER BOATS(\u{c885}\u{c774}\u{bc30}) M/V", "officiallanterns"), pair("LANTERNS", "PAPER BOATS(\u{c885}\u{c774}\u{bc30})"));
        assert_eq!(n("The Lanterns - 'Paper Boats' M/V", "The Lanterns"), pair("The Lanterns", "Paper Boats"));
        assert_eq!(n("Paper Boats | Official Video", "The Lanterns"), pair("The Lanterns", "Paper Boats"));
        // Noise anywhere, not only in the last bracket; real parts stay.
        assert_eq!(n("Paper Boats (Official Video) (Live)", "The Lanterns").1, "Paper Boats (Live)");
        assert_eq!(
            n("Paper Boats (This Time for the Harbor) (The Official 2010 Harbor Song)", "The Lanterns").1,
            "Paper Boats (This Time for the Harbor)"
        );
        // Titles that only look like tags or "Song - Artist" stay whole.
        assert_eq!(n("Home Video", "Someone").1, "Home Video");
        assert_eq!(n("Official", "Someone").1, "Official");
        assert_eq!(n("Official Video", "Someone").1, "Official Video");
        assert_eq!(n("Paper Boats - Lanterns Remix", "Lanterns"), pair("Lanterns", "Paper Boats - Lanterns Remix"));
        assert_eq!(n("Paper Boats - Live", "The Lanterns"), pair("The Lanterns", "Paper Boats - Live"));
    }

    #[test]
    fn strips_subtitle_and_translation_tags() {
        let n = |title: &str, channel: &str| {
            let n = normalize_query(&q(title, channel, "", 0));
            (n.artist, n.title)
        };
        let pair = |a: &str, t: &str| (a.to_string(), t.to_string());
        assert_eq!(n("[Sub Thai] The Lanterns - Paper Boats", "The Lanterns"), pair("The Lanterns", "Paper Boats"));
        assert_eq!(n("[THAISUB] Paper Boats - The Lanterns", "TheLanternsVEVO"), pair("The Lanterns", "Paper Boats"));
        assert_eq!(n("Paper Boats - The Lanterns (ซับไทย)", "The Lanterns"), pair("The Lanterns", "Paper Boats"));
        assert_eq!(n("The Lanterns - Paper Boats (Lirik dan Terjemahan)", "The Lanterns"), pair("The Lanterns", "Paper Boats"));
        assert_eq!(n("The Lanterns - Paper Boats | Lirik Terjemahan Indonesia", "The Lanterns"), pair("The Lanterns", "Paper Boats"));
        // A record label's channel names neither side: the tag goes, the
        // title stays whole for `title_guesses`.
        assert_eq!(
            n("[Sub Thai] Paper Boats - The Lanterns", "Harbor Music Thailand"),
            pair("Harbor Music Thailand", "Paper Boats - The Lanterns")
        );
        for title in [
            "Paper Boats (Lyrics + Vietsub)",
            "Paper Boats [Eng Sub]",
            "Paper Boats (Sub Español)",
            "Paper Boats (Legendado)",
            "Paper Boats (Letra)",
            "Paper Boats (แปลไทย)",
            "Paper Boats [เนื้อเพลง]",
            "Paper Boats [가사/해석]",
            "Paper Boats [한글자막]",
            "Paper Boats\u{3010}中字\u{3011}",
            "Paper Boats\u{3010}和訳\u{3011}",
            "Paper Boats (Lời bài hát)",
            // Unbracketed at the end.
            "Paper Boats Sub Indo",
            "Paper Boats Lyrics + Vietsub",
            "Paper Boats Lirik dan Terjemahan",
        ] {
            assert_eq!(n(title, "The Lanterns").1, "Paper Boats", "{title}");
        }
        // Words that only start like a tag, and tags outside brackets that
        // could be a song's name, stay.
        assert_eq!(n("Paper Boats (Submarine Mix)", "The Lanterns").1, "Paper Boats (Submarine Mix)");
        assert_eq!(n("Sub Rosa", "Someone").1, "Sub Rosa");
        assert_eq!(n("Vietsub", "Someone").1, "Vietsub");
    }

    #[test]
    fn reads_unknown_channel_titles_both_ways() {
        let read = |g: &TrackQuery| (g.artist.clone(), g.title.clone());
        let pair = |a: &str, t: &str| (a.to_string(), t.to_string());
        // A lyric-video channel names neither side: "Artist - Song" first.
        let n = normalize_query(&q("The Lanterns - Paper Boats (Lyrics)", "Lyric Channel", "", 180));
        assert_eq!(n.title, "The Lanterns - Paper Boats");
        let g = title_guesses(&n);
        assert_eq!(g.iter().map(read).collect::<Vec<_>>(), [pair("The Lanterns", "Paper Boats"), pair("Paper Boats", "The Lanterns")]);
        assert!(g.iter().all(|g| g.duration_s == 180 && g.album.is_empty()));
        // A record label's upload with the song first: the second reading finds it.
        let n = normalize_query(&q("[Sub Thai] Paper Boats - The Lanterns", "Harbor Music Thailand", "", 236));
        assert_eq!(read(&title_guesses(&n)[1]), pair("The Lanterns", "Paper Boats"));
        // Nothing to read as "A - B".
        assert!(title_guesses(&q("Paper Boats", "The Lanterns", "", 0)).is_empty());
        assert!(title_guesses(&q(" - Paper Boats", "", "", 0)).is_empty());
    }

    #[test]
    fn stubs_never_win() {
        let rec = |id: i64, synced: Option<&str>, plain: Option<&str>| LrclibRecord {
            id,
            track_name: "Paper Boats".into(),
            artist_name: "The Lanterns".into(),
            duration: Some(201.0),
            synced_lyrics: synced.map(Into::into),
            plain_lyrics: plain.map(Into::into),
            ..Default::default()
        };
        let full = "[00:01.00]one\n[00:02.00]two\n[00:03.00]three\n[00:04.00]four\n";
        let stub = rec(1, Some("[00:00.00]Paper Boats"), None);
        assert!(!stub.has_full_synced());
        let records = vec![stub.clone(), rec(2, Some(full), None)];
        assert_eq!(best_match(&records, &q("Paper Boats", "The Lanterns", "", 201)).unwrap().id, 2);
        assert!(best_match(&[stub], &q("Paper Boats", "The Lanterns", "", 201)).is_none());
        // Blank rows don't count as lines; plain-only records need text too.
        assert!(!rec(3, Some("[00:01.00]one\n[00:02.00]\n[00:03.00]\n[00:04.00]two"), None).has_full_synced());
        assert!(rec(4, None, Some("one\ntwo\n\nthree\nfour")).has_full_plain());
        assert!(!rec(5, None, Some("one\n\ntwo")).has_full_plain());
    }

    #[test]
    fn timing_fits_close_lengths_only() {
        assert!(timing_fits(Some(201.0), 205));
        assert!(timing_fits(Some(201.0), 195));
        assert!(!timing_fits(Some(201.0), 230));
        assert!(!timing_fits(Some(201.0), 180));
        // Unknown on either side: nothing to compare.
        assert!(timing_fits(None, 230));
        assert!(timing_fits(Some(201.0), 0));
        assert!(timing_fits(Some(0.0), 230));
    }

    #[test]
    fn non_ascii_case_folding_does_not_panic() {
        // "İ" lowercases to 3 bytes (from 2) and the Kelvin sign "K" to 1 byte
        // (from 3), so lowercase indexes do not fit the original string.
        let n = normalize_query(&q("İzmir - Çiçek", "Other", "", 0));
        assert_eq!(n.title, "İzmir - Çiçek");
        let n = normalize_query(&q("İİ - X", "", "", 0));
        assert_eq!((n.artist.as_str(), n.title.as_str()), ("İİ", "X"));
        let n = normalize_query(&q("İİ - X", "Someone", "", 0));
        assert_eq!(n.title, "İİ - X");
        let n = normalize_query(&q("Kelvin \u{212A} feat. Y", "Kelvin", "", 0));
        assert_eq!(n.title, "Kelvin \u{212A}");
        let n = normalize_query(&q("\u{212A}\u{212A}\u{212A} (Ft. Y)", "", "", 0));
        assert_eq!(n.title, "\u{212A}\u{212A}\u{212A}");
        let n = normalize_query(&q("GİTME (Official Video)", "Artist", "", 0));
        assert_eq!(n.title, "GİTME");
        let n = normalize_query(&q("GİTME - Remastered 2011", "Artist", "İİ (Official Audio)", 0));
        assert_eq!(n.title, "GİTME");
        assert_eq!(n.album, "İİ");
        assert_eq!(strip_decorations("İİ - X"), "İİ - X");
        assert_eq!(strip_decorations("İİ - Remastered"), "İİ");
        assert_eq!(strip_decorations("ÇİÇEK [Lyrics]"), "ÇİÇEK");
    }

    #[test]
    fn feat_markers_need_a_word_start() {
        assert_eq!(normalize_query(&q("Accept Defeat. Again", "A", "", 0)).title, "Accept Defeat. Again");
        assert_eq!(normalize_query(&q("Turn Left. Now", "A", "", 0)).title, "Turn Left. Now");
        assert_eq!(normalize_query(&q("Defeat. Song ft. B", "A", "", 0)).title, "Defeat. Song");
        assert_eq!(normalize_query(&q("Song FEAT. B", "A", "", 0)).title, "Song");
        assert_eq!(normalize_query(&q("Song [ft. B]", "A", "", 0)).title, "Song");
        assert_eq!(normalize_query(&q("Song (with B)", "A", "", 0)).title, "Song");
        assert_eq!(normalize_query(&q("feat. Only", "A", "", 0)).title, "feat. Only");
    }

    #[test]
    fn ascii_ci_find() {
        assert_eq!(find_ascii_ci("Song FEAT. x", "feat."), Some(5));
        assert_eq!(find_ascii_ci("İİ feat. x", "feat."), Some(5));
        assert_eq!(find_ascii_ci("\u{212A} ft.", "ft."), Some(4));
        assert_eq!(find_ascii_ci("abc", "abcd"), None);
        assert_eq!(find_ascii_ci("abc", ""), Some(0));
        // The Kelvin sign is not ASCII "k".
        assert_eq!(find_ascii_ci("\u{212A}", "k"), None);
    }

    #[test]
    fn primary_artist_split() {
        assert_eq!(primary_artist("A, B & C"), "A");
        assert_eq!(primary_artist("Solo"), "Solo");
    }

    #[test]
    fn parses_and_picks_best() {
        let json = r#"[
            {"id":1,"trackName":"Paper Boats","artistName":"The Lanterns","duration":240,"instrumental":false,"plainLyrics":"a\nb\nc\nd","syncedLyrics":null},
            {"id":2,"trackName":"Paper Boats","artistName":"The Lanterns","duration":201.5,"instrumental":false,"plainLyrics":"a\nb\nc\nd","syncedLyrics":"[00:01.00]a\n[00:02.00]b\n[00:03.00]c\n[00:04.00]d"},
            {"id":3,"trackName":"Something Else","artistName":"The Lanterns","duration":201,"instrumental":false,"plainLyrics":"a\nb\nc\nd","syncedLyrics":"[00:01.00]a\n[00:02.00]b\n[00:03.00]c\n[00:04.00]d"}
        ]"#;
        let recs = parse_search(json).unwrap();
        let best = best_match(&recs, &q("Paper Boats", "The Lanterns", "", 201)).unwrap();
        assert_eq!(best.id, 2);
        assert!(best_match(&recs, &q("Nope", "Nobody", "", 0)).is_none());
    }

    #[test]
    fn parse_get_tolerates_missing_fields() {
        let r = parse_get(r#"{"id":7,"trackName":"T","artistName":"A"}"#).unwrap();
        assert_eq!(r.id, 7);
        assert!(!r.has_synced());
    }

    #[test]
    fn cache_key_is_stable_and_safe() {
        let a = cache_key(&q("Paper Boats", "The Lanterns", "x", 201));
        let b = cache_key(&q("paper boats!", "the lanterns", "y", 201));
        assert_eq!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn folds_apostrophes_and_diacritics() {
        assert_eq!(fold("Don't Stop Me Now"), fold("Dont Stop Me Now"));
        assert_eq!(fold("Can\u{2019}t Help Falling"), fold("Cant Help Falling"));
        assert_eq!(fold("Beyonc\u{00e9}"), "beyonce");
        assert_eq!(fold("D\u{00e9}j\u{00e0} Vu"), "deja vu");
        assert_eq!(fold("M\u{00e5}neskin"), "maneskin");
        // Matching works across missing apostrophes and accents.
        let s = match_score(&q("Dont Stop Me Now", "Queen", "", 209), "Don't Stop Me Now", "Queen", Some(209.0), true);
        assert!(s.unwrap() >= MIN_SCORE);
        let s = match_score(&q("Deja Vu", "Olivia Rodrigo", "", 215), "d\u{00e9}j\u{00e0} vu", "Olivia Rodrigo", Some(215.0), true);
        assert!(s.unwrap() >= MIN_SCORE);
    }

    #[test]
    fn splits_collab_artists_and_matches_shared_members() {
        assert_eq!(primary_artist("Feby Putri feat. Fiersa Besari"), "Feby Putri");
        assert_eq!(primary_artist("Artist A FT. Artist B"), "Artist A");
        assert_eq!(primary_artist("Artist A X Artist B"), "Artist A");
        assert_eq!(primary_artist("Artist A \u{00D7} Artist B"), "Artist A");
        let s = match_score(
            &q("Runtuh", "Feby Putri feat. Fiersa Besari", "", 224),
            "Runtuh",
            "Feby Putri, Fiersa Besari",
            Some(224.0),
            true,
        );
        assert!(s.unwrap() >= 100);
    }

    #[test]
    fn bare_title_and_extra_video_formats() {
        assert_eq!(bare_title("Pendampingmu #TahtaHatiku"), "Pendampingmu");
        assert_eq!(bare_title("Zona Nyaman (OST. Filosofi Kopi 2)"), "Zona Nyaman");
        assert_eq!(bare_title("Kangen | Aquarius Musikindo"), "Kangen");
        assert_eq!(bare_title("Paper Boats - Official Video"), "Paper Boats");
        assert_eq!(strip_decorations("Paper Boats - Official Video"), "Paper Boats");
        assert_eq!(strip_decorations("Paper Boats - Lyrics"), "Paper Boats");
        // Label pipe after dash: guesses extract Artist & Song cleanly.
        let n = normalize_query(&q("Dewa 19 - Kangen (Official Music Video) | Aquarius Musikindo", "Aquarius Musikindo", "", 250));
        let g = title_guesses(&n);
        assert_eq!((g[0].artist.as_str(), g[0].title.as_str()), ("Dewa 19", "Kangen"));
        // Song-first Indonesian lyric upload: second guess extracts Artist & Song.
        let n = normalize_query(&q("Flashlight - Jessie J | Lirik Terjemahan", "Indolirik", "", 208));
        assert_eq!((n.artist.as_str(), n.title.as_str()), ("Indolirik", "Flashlight - Jessie J"));
        let g = title_guesses(&n);
        assert_eq!((g[1].artist.as_str(), g[1].title.as_str()), ("Jessie J", "Flashlight"));
        // Japanese bracket format.
        let g = title_guesses(&q("YOASOBI\u{300C}Idol\u{300D}", "Ayase / YOASOBI", "", 213));
        assert_eq!((g[0].artist.as_str(), g[0].title.as_str()), ("YOASOBI", "Idol"));
    }

    #[test]
    fn title_only_matching_is_strict() {
        let full = "[00:01.00]one\n[00:02.00]two\n[00:03.00]three\n[00:04.00]four\n";
        let rec = |id: i64, title: &str, artist: &str, dur: f64| LrclibRecord {
            id,
            track_name: title.into(),
            artist_name: artist.into(),
            duration: Some(dur),
            synced_lyrics: Some(full.into()),
            ..Default::default()
        };
        let recs = vec![rec(1, "Satu Bulan", "Bernadya", 200.0), rec(2, "Satu Bulan Lagi", "Other", 200.0)];
        // Exact title + matching duration wins.
        assert_eq!(best_match_title_only(&recs, &q("Satu Bulan", "", "", 202), 6.0).unwrap().id, 1);
        // Wrong duration is rejected.
        assert!(best_match_title_only(&recs, &q("Satu Bulan", "", "", 260), 6.0).is_none());
        // Substring title is rejected in title-only mode.
        assert!(best_match_title_only(&[rec(2, "Satu Bulan Lagi", "Other", 200.0)], &q("Satu Bulan", "", "", 200), 6.0).is_none());
    }

    #[test]
    fn synced_within_drift_beats_plain_exact_duration() {
        let full = "[00:01.00]one\n[00:02.00]two\n[00:03.00]three\n[00:04.00]four\n";
        let plain = "one\ntwo\nthree\nfour\n";
        let recs = vec![
            LrclibRecord { id: 1, track_name: "Song".into(), artist_name: "Artist".into(), duration: Some(208.0), plain_lyrics: Some(plain.into()), ..Default::default() },
            LrclibRecord { id: 2, track_name: "Song".into(), artist_name: "Artist".into(), duration: Some(200.0), synced_lyrics: Some(full.into()), ..Default::default() },
        ];
        // YouTube video has an 8 s outro: 200 s synced record still fits (<= 12 s) and beats plain 208 s.
        assert_eq!(best_match(&recs, &q("Song", "Artist", "", 208)).unwrap().id, 2);
    }

    #[test]
    fn builds_query_search_url() {
        assert_eq!(query_search_url("Bernadya Satu Bulan"), "https://lrclib.net/api/search?q=Bernadya%20Satu%20Bulan");
    }
}
