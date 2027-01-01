//! Podcasts and audiobooks: finding shows, reading their feeds, streaming and keeping episodes,
//! chapters, and where the listener left off. Everything that touches the network is a plain
//! blocking call meant for a background thread; streaming brings its own thread.
use crate::youtube::{Res, Stop};
use lofty::{
    config::ParseOptions,
    file::{AudioFile, TaggedFileExt},
    prelude::{Accessor, ItemKey},
    probe::Probe,
};
use quick_xml::{Reader, events::Event};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, LazyLock, Mutex},
    time::{Duration, Instant, UNIX_EPOCH},
};
use symphonia::core::io::MediaSource;
use ureq::ResponseExt;

/// Most bytes read of one feed, and most episodes taken from it (the first ones, so the newest).
const FEED: u64 = 24 << 20;
const EPISODES: usize = 3000;
/// Most episodes kept per show, however often its feed changes its mind.
const KEPT: i64 = 5000;
/// Characters kept of a description.
const ABOUT: usize = 600;

const LOST: &str = "Can’t reach the show’s server. Check your connection.";

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .user_agent("deadwax/0.1")
        .http_status_as_error(false)
        .timeout_resolve(Some(Duration::from_secs(10)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        // A line that goes quiet counts as dropped.
        .timeout_per_read(Some(Duration::from_secs(20)))
        .input_buffer_size(64 << 10)
        .output_buffer_size(16 << 10)
        .build()
        .into()
});

fn now() -> i64 {
    UNIX_EPOCH.elapsed().map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn lost(e: impl std::fmt::Display) -> String {
    eprintln!("shows: {e}");
    LOST.into()
}

fn refused(code: u16) -> String {
    match code {
        404 | 410 => "That isn’t on the show’s server any more.".into(),
        401 | 403 => "The show’s server won’t let Deadwax have that.".into(),
        416 => "The show’s server sent an empty file.".into(),
        429 => "The show’s server is busy. Try again in a while.".into(),
        _ => format!("The show’s server answered {code}."),
    }
}

// ---------------------------------------------------------------- addresses and text

/// A web address made safe to ask for, or nothing if it is any other kind.
pub fn web(s: &str) -> Option<String> {
    let s = s.trim();
    let (kind, rest) = if let Some(r) = s.strip_prefix("//") { ("https", r) } else { s.split_once("://")? };
    let kind = match kind.to_ascii_lowercase().as_str() {
        "https" => "https",
        "http" | "feed" | "itpc" | "pcast" => "http",
        _ => return None,
    };
    let rest = rest.split('#').next()?;
    let host = rest.split(['/', '?']).next()?;
    if host.is_empty() || rest.len() > 4000 || !host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]_".contains(&b)) {
        return None;
    }
    let mut out = format!("{kind}://");
    for b in rest.bytes() {
        if b <= b' ' || b >= 127 || b"\"<>\\^`{|}".contains(&b) {
            out += &format!("%{b:02X}");
        } else {
            out.push(b as char);
        }
    }
    Some(out)
}

/// The address behind a song's path, if it is streamed from the web.
pub fn of(path: &Path) -> Option<&str> {
    path.to_str().filter(|p| p.starts_with("https://") || p.starts_with("http://"))
}

/// The number in an Apple Podcasts link.
fn apple(s: &str) -> Option<u64> {
    let rest = s.split_once("://").map_or(s, |x| x.1);
    let host = rest.split('/').next()?.to_ascii_lowercase();
    if !["podcasts.apple.com", "itunes.apple.com"].contains(&host.as_str()) {
        return None;
    }
    let id = rest.split(['?', '#']).next()?.rsplit('/').find_map(|p| p.strip_prefix("id"))?;
    id.parse().ok()
}

/// Text from bytes. Old feeds are often not in UTF-8, whether they say so or not.
fn text(b: &[u8]) -> String {
    const HIGH: &str = "€\u{81}‚ƒ„…†‡ˆ‰Š‹Œ\u{8d}Ž\u{8f}\u{90}‘’“”•–—˜™š›œ\u{9d}žŸ";
    match std::str::from_utf8(b) {
        Ok(s) => s.into(),
        // One bad letter in otherwise good text is just a bad letter.
        Err(e) if b[..e.valid_up_to()].iter().any(|b| *b >= 128) => String::from_utf8_lossy(b).into_owned(),
        Err(_) => b.iter().map(|&b| if (0x80..0xa0).contains(&b) { HIGH.chars().nth(b as usize - 0x80).unwrap() } else { b as char }).collect(),
    }
}

/// One HTML or XML character by name, such as `amp`, `eacute`, `#8217` or `#x2019`.
fn letter(name: &str) -> Option<char> {
    // In the order of their numbers, from 160.
    const LATIN: &str = "nbsp iexcl cent pound curren yen brvbar sect uml copy ordf laquo not shy reg macr deg plusmn \
        sup2 sup3 acute micro para middot cedil sup1 ordm raquo frac14 frac12 frac34 iquest Agrave Aacute Acirc Atilde \
        Auml Aring AElig Ccedil Egrave Eacute Ecirc Euml Igrave Iacute Icirc Iuml ETH Ntilde Ograve Oacute Ocirc Otilde \
        Ouml times Oslash Ugrave Uacute Ucirc Uuml Yacute THORN szlig agrave aacute acirc atilde auml aring aelig ccedil \
        egrave eacute ecirc euml igrave iacute icirc iuml eth ntilde ograve oacute ocirc otilde ouml divide oslash \
        ugrave uacute ucirc uuml yacute thorn yuml";
    if let Some(n) = name.strip_prefix('#') {
        let n = n.strip_prefix(['x', 'X']).map_or_else(|| n.parse().ok(), |h| u32::from_str_radix(h, 16).ok())?;
        // Numbers in this range are always meant as Windows letters.
        return if (0x80..0xa0).contains(&n) { text(&[n as u8]).chars().next() } else { char::from_u32(n) };
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "sbquo" => '‚',
        "ldquo" => '“',
        "rdquo" => '”',
        "bdquo" => '„',
        "bull" => '•',
        "trade" => '™',
        "euro" => '€',
        "ensp" | "emsp" | "thinsp" => ' ',
        _ => char::from_u32(LATIN.split(' ').filter(|n| !n.is_empty()).position(|n| n == name)? as u32 + 160)?,
    })
}

/// Swaps `&name;` for the letter it stands for, once.
fn letters(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out += &rest[..i];
        rest = &rest[i + 1..];
        let end = rest.bytes().take(12).position(|b| b == b';');
        match end.and_then(|e| Some((e, letter(&rest[..e])?))) {
            Some((e, c)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => out.push('&'),
        }
    }
    out + rest
}

/// HTML boiled down to at most `max` characters of plain text, keeping paragraphs as line breaks.
fn plain(html: &str, max: usize) -> String {
    let mut bare = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        bare += &rest[..i];
        rest = &rest[i + 1..];
        if let Some(r) = rest.strip_prefix("!--") {
            rest = r.split_once("-->").map_or("", |x| x.1);
            continue;
        }
        // "a < b" is not a tag.
        if !rest.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!') {
            bare.push('<');
            continue;
        }
        // Text cut off in the middle of a tag.
        let Some((tag, after)) = rest.split_once('>') else {
            rest = "";
            break;
        };
        rest = after;
        let name = tag.trim_start_matches('/').split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or("").to_ascii_lowercase();
        match name.as_str() {
            "script" | "style" if !tag.starts_with('/') => {
                let end = format!("</{name}");
                let at = rest.as_bytes().windows(end.len()).position(|w| w.eq_ignore_ascii_case(end.as_bytes()));
                rest = at.map_or("", |i| &rest[i..]);
            }
            "p" | "br" | "div" | "li" | "ul" | "ol" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote" => bare.push('\n'),
            "td" | "img" => bare.push(' '),
            _ => {}
        }
    }
    bare += rest;
    let (mut out, mut n, mut gap) = (String::new(), 0, None);
    for c in letters(&bare).chars() {
        if c == '\n' {
            gap = Some('\n');
        } else if c.is_whitespace() {
            gap = gap.or(Some(' '));
        } else if !c.is_control() && !matches!(c, '\u{ad}' | '\u{200b}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}') {
            if let Some(g) = gap.take().filter(|_| n > 0) {
                out.push(g);
                n += 1;
            }
            if n >= max {
                return out.trim_end().to_string() + "…";
            }
            out.push(c);
            n += 1;
        }
    }
    out
}

/// The same on a single line, for names.
fn line(html: &str) -> String {
    plain(html, 300).replace('\n', " ")
}

/// Seconds since 1970 from "Tue, 5 Mar 2024 10:00:00 +0100", "2024-03-05T10:00:00Z" and the many
/// near misses found in feeds. 0 when there is no telling.
fn date(s: &str) -> i64 {
    fn clock(t: &str) -> Option<i64> {
        let mut p = t.split([':', '.']).map(|n| n.parse::<i64>().unwrap_or(0));
        let (h, m, s) = (p.next()?, p.next().unwrap_or(0), p.next().unwrap_or(0));
        ((0..25).contains(&h) && (0..60).contains(&m) && (0..61).contains(&s)).then_some(h * 3600 + m * 60 + s)
    }
    fn shift(z: &str) -> i64 {
        let d: String = z.chars().filter(char::is_ascii_digit).take(4).collect();
        let n = d.parse::<i64>().unwrap_or(0);
        let n = if d.len() <= 2 { n * 3600 } else { n / 100 * 3600 + n % 100 * 60 };
        if z.starts_with('-') { -n } else { n }
    }
    fn read(s: &str) -> Option<i64> {
        let s = s.trim();
        let (mut day, mut month, mut year, mut secs, mut zone) = (None, None, None, 0i64, 0i64);
        if let Some(d) = s.get(..10).filter(|d| d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-') {
            let mut p = d.split('-').map(|n| n.parse::<i64>().ok());
            (year, month, day) = (p.next()?, p.next()?, p.next()?);
            let t = s[10..].trim_start_matches(['T', 't', ' ']);
            if !t.is_empty() {
                let end = t.find(|c: char| !c.is_ascii_digit() && c != ':' && c != '.').unwrap_or(t.len());
                secs = clock(&t[..end])?;
                zone = shift(t[end..].trim());
            }
        } else {
            for w in s.split(|c: char| c.is_whitespace() || c == ',').filter(|w| !w.is_empty()) {
                let low = w.to_ascii_lowercase();
                let named = low.get(..3).and_then(|m| "janfebmaraprmayjunjulaugsepoctnovdec".match_indices(m).map(|x| x.0).find(|i| i % 3 == 0));
                if w.starts_with(['+', '-']) {
                    zone = shift(w);
                } else if w.contains(':') {
                    secs = clock(w)?;
                } else if let Ok(n) = w.parse::<i64>() {
                    if day.is_none() && n <= 31 {
                        day = Some(n);
                    } else if year.is_none() {
                        year = Some(if n < 70 { n + 2000 } else if n < 100 { n + 1900 } else { n });
                    }
                } else if let Some(m) = named {
                    month = month.or(Some(m as i64 / 3 + 1));
                } else {
                    zone = 3600 * match low.as_str() {
                        "edt" => -4,
                        "est" | "cdt" => -5,
                        "cst" | "mdt" => -6,
                        "mst" | "pdt" => -7,
                        "pst" => -8,
                        "bst" | "cet" => 1,
                        "cest" => 2,
                        _ => 0,
                    };
                }
            }
        }
        let (d, m, y) = (day?, month?, year?);
        if !(1..=31).contains(&d) || !(1..=12).contains(&m) || !(1970..=9999).contains(&y) {
            return None;
        }
        // Days since 1970, counting years from March.
        let y = if m <= 2 { y - 1 } else { y };
        let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * ((m + 9) % 12) + 2) / 5 + d - 1 - 719468;
        Some(days * 86400 + secs - zone)
    }
    read(s).unwrap_or(0).max(0)
}

/// Seconds from "3600", "62:03", "1:02:03", "1h 2m 3s", "PT1H2M3S" or "45 min". 0 if unclear.
fn length(s: &str) -> f64 {
    let s = s.trim().to_ascii_lowercase();
    let secs = if s.contains(':') {
        s.split(':').map(str::trim).try_fold(0.0, |n, p| Some(n * 60.0 + if p.is_empty() { 0.0 } else { p.parse::<f64>().ok().filter(|p| *p >= 0.0)? }))
    } else if let Ok(n) = s.parse::<f64>() {
        Some(n)
    } else {
        let (mut sum, mut num) = (0.0, String::new());
        for c in s.chars() {
            let unit = match c {
                'h' => 3600.0,
                'm' => 60.0,
                's' => 1.0,
                _ => {
                    if c.is_ascii_digit() || c == '.' {
                        num.push(c);
                    }
                    continue;
                }
            };
            sum += num.parse::<f64>().unwrap_or(0.0) * unit;
            num.clear();
        }
        Some(sum)
    };
    secs.filter(|s| s.is_finite() && (0.0..=1e6).contains(s)).unwrap_or(0.0)
}

// ---------------------------------------------------------------- finding and reading shows

/// A show found by name, not subscribed to yet.
#[derive(Clone, Debug, Default)]
pub struct Found {
    pub title: String,
    pub author: String,
    pub feed: String,
    /// Address of a picture 600 pixels wide, or empty.
    pub cover: String,
    pub count: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Feed {
    pub address: String,
    pub title: String,
    pub author: String,
    pub about: String,
    pub cover: String,
    pub etag: String,
    pub modified: String,
    /// False when the feed broke off or was too long; what came before that is still here.
    pub whole: bool,
    pub episodes: Vec<Entry>,
}

/// An episode as its feed describes it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub guid: String,
    pub title: String,
    pub about: String,
    /// Seconds since 1970, or 0.
    pub date: i64,
    pub secs: f64,
    pub url: String,
    pub kind: String,
    pub size: i64,
}

fn ask_apple(what: &str) -> Res<Vec<Found>> {
    let bad = |e: ureq::Error| {
        eprintln!("shows: {e}");
        "Can’t reach the podcast directory. Check your connection.".to_string()
    };
    let q = AGENT.get(format!("https://itunes.apple.com/{what}")).config().timeout_global(Some(Duration::from_secs(30))).build();
    let mut r = q.call().map_err(bad)?;
    if r.status() != 200 {
        return Err(format!("The podcast directory answered {}. Try again in a while.", r.status().as_u16()));
    }
    Ok(directory(&r.body_mut().with_config().limit(8 << 20).read_to_vec().map_err(bad)?))
}

fn directory(b: &[u8]) -> Vec<Found> {
    let v: serde_json::Value = serde_json::from_slice(b).unwrap_or_default();
    let list = v["results"].as_array().map(Vec::as_slice).unwrap_or_default();
    list.iter()
        .filter_map(|r| {
            let s = |k: &str| r[k].as_str().unwrap_or_default();
            // Some shows are only on Apple's own service and have no feed.
            Some(Found {
                feed: web(s("feedUrl"))?,
                title: line(s("collectionName")),
                author: line(s("artistName")),
                cover: web(s("artworkUrl600")).or(web(s("artworkUrl100"))).unwrap_or_default(),
                count: r["trackCount"].as_i64().unwrap_or(0),
            })
        })
        .collect()
}

/// Shows whose name matches, from Apple's public directory.
pub fn search(name: &str) -> Res<Vec<Found>> {
    let q: String = name.trim().bytes().take(300).map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    if q.is_empty() { Ok(Vec::new()) } else { ask_apple(&format!("search?media=podcast&limit=50&term={q}")) }
}

/// Reads a show's feed from its address or an Apple Podcasts link.
pub fn look(address: &str) -> Res<Feed> {
    let s = address.trim();
    let bare = || (!s.contains("://") && s.contains('.')).then(|| web(&format!("https://{s}"))).flatten();
    let url = match apple(s) {
        Some(id) => ask_apple(&format!("lookup?id={id}&entity=podcast"))?.into_iter().next().ok_or("That show has no public feed.")?.feed,
        None => web(s).or_else(bare).ok_or("That isn’t a web address.")?,
    };
    fetch(&url, "", "")?.ok_or("The show’s server sent nothing.".into())
}

/// Reads a feed, or gives nothing if it is still what `etag` and `modified` stand for.
pub fn fetch(url: &str, etag: &str, modified: &str) -> Res<Option<Feed>> {
    let url = web(url).ok_or("That isn’t a web address.")?;
    let mut q = AGENT.get(&url).header("Accept", "application/rss+xml, application/atom+xml, application/xml;q=0.9, */*;q=0.5");
    for (k, v) in [("If-None-Match", etag), ("If-Modified-Since", modified)] {
        if !v.is_empty() {
            q = q.header(k, v);
        }
    }
    let r = q.config().timeout_global(Some(Duration::from_secs(90))).build().call().map_err(lost)?;
    if r.status() == 304 {
        return Ok(None);
    }
    if r.status() != 200 {
        return Err(refused(r.status().as_u16()));
    }
    let (etag, modified) = (head(&r, "etag"), head(&r, "last-modified"));
    let mut f = parse(BufReader::with_capacity(32 << 10, r.into_body().into_reader()))?;
    f.address = url;
    // Half a feed must be read again next time.
    if f.whole {
        (f.etag, f.modified) = (etag, modified);
    }
    Ok(Some(f))
}

fn head(r: &ureq::http::Response<ureq::Body>, k: &str) -> String {
    r.headers().get(k).and_then(|v| v.to_str().ok()).filter(|v| v.len() < 500).unwrap_or_default().to_string()
}

/// A picture from the web, such as a show's cover.
pub fn picture(url: &str) -> Option<Vec<u8>> {
    let mut r = AGENT.get(web(url)?).config().timeout_global(Some(Duration::from_secs(40))).build().call().ok()?;
    (r.status() == 200).then(|| r.body_mut().with_config().limit(12 << 20).read_to_vec().ok()).flatten()
}

#[derive(Clone, Copy, PartialEq)]
enum Spot {
    Channel,
    Item,
    /// A tag whose own text is of no use, such as a picture's.
    Mute,
    Other,
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Title,
    Author,
    About,
    Cover,
    Guid,
    Date,
    Secs,
}

/// The best value seen so far for each field; several tags can fill the same one.
#[derive(Default)]
struct Draft {
    text: [(u8, String); 7],
    sound: Option<(u8, String, String, i64)>,
}

impl Draft {
    fn put(&mut self, f: Field, rank: u8, s: String) {
        let old = &mut self.text[f as usize];
        if rank > old.0 && !s.trim().is_empty() {
            *old = (rank, s);
        }
    }
    fn get(&self, f: Field) -> &str {
        &self.text[f as usize].1
    }
    fn offer(&mut self, rank: u8, url: &str, kind: &str, size: &str) {
        let Some(url) = web(url) else { return };
        let kind = kind.trim().to_ascii_lowercase();
        let name = url.split('?').next().unwrap_or("").to_ascii_lowercase();
        let known = [".mp3", ".m4a", ".m4b", ".aac", ".mp4", ".m4v", ".ogg", ".oga", ".wav", ".flac"].iter().any(|e| name.ends_with(e));
        let good = kind.starts_with("audio/") || kind.starts_with("video/") || known;
        if good && self.sound.as_ref().is_none_or(|s| rank > s.0) {
            self.sound = Some((rank, url, kind.chars().take(60).collect(), size.trim().parse().unwrap_or(0)));
        }
    }
    fn entry(&self) -> Option<Entry> {
        let (_, url, kind, size) = self.sound.clone()?;
        let guid = self.get(Field::Guid).trim();
        let title = line(self.get(Field::Title));
        Some(Entry {
            guid: if guid.is_empty() { url.clone() } else { guid.chars().take(500).collect() },
            title: if title.is_empty() { "Untitled episode".into() } else { title },
            about: plain(self.get(Field::About), ABOUT),
            // A date in the future would sit on top of the list for ever.
            date: date(self.get(Field::Date)).min(now()),
            secs: length(self.get(Field::Secs)),
            url,
            kind,
            size: size.max(0),
        })
    }
}

/// What a tag inside a show or an episode is good for, and how much to trust it.
fn field(tag: &str) -> Option<(Field, u8)> {
    use Field::*;
    Some(match tag {
        "title" => (Title, 9),
        "itunes:title" => (Title, 5),
        "itunes:author" => (Author, 9),
        "author" => (Author, 6),
        "dc:creator" => (Author, 5),
        "managingeditor" => (Author, 2),
        "description" => (About, 9),
        "itunes:summary" => (About, 8),
        "summary" => (About, 7),
        "content:encoded" => (About, 6),
        "content" => (About, 5),
        "subtitle" | "itunes:subtitle" => (About, 4),
        "guid" | "id" => (Guid, 9),
        "pubdate" => (Date, 9),
        "published" => (Date, 8),
        "dc:date" => (Date, 7),
        "updated" => (Date, 6),
        "itunes:duration" => (Secs, 9),
        "logo" => (Cover, 6),
        "icon" => (Cover, 3),
        _ => return None,
    })
}

/// A field being read: which, how far to trust it, how deep its tag is, and its text so far.
struct Grab {
    field: Field,
    rank: u8,
    depth: usize,
    text: String,
}

fn add(grab: &mut Option<Grab>, s: &str) {
    if let Some(g) = grab.as_mut().filter(|g| g.text.len() < 16 << 10) {
        g.text.extend(s.chars().take(16 << 10));
    }
}

/// Reads RSS and Atom, forgiving what can be forgiven.
pub fn parse(mut from: impl BufRead) -> Res<Feed> {
    let start = from.fill_buf().map_err(lost)?;
    let wide = |m: [u8; 2]| start.starts_with(&m);
    let (little, big) = (wide([0xff, 0xfe]), wide([0xfe, 0xff]));
    if !little && !big {
        return parse_text(from);
    }
    let mut b = Vec::new();
    from.take(FEED / 3).read_to_end(&mut b).map_err(lost)?;
    let pairs = b.chunks_exact(2).map(|c| if big { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) });
    let s: String = char::decode_utf16(pairs).map(|c| c.unwrap_or('\u{fffd}')).skip(1).collect();
    parse_text(s.as_bytes())
}

fn parse_text(mut from: impl BufRead) -> Res<Feed> {
    // Blank lines before the first tag are common and harmless.
    while let Some(n) = from.fill_buf().ok().map(|b| b.iter().take_while(|b| b.is_ascii_whitespace()).count()).filter(|n| *n > 0) {
        from.consume(n);
    }
    let mut r = Reader::from_reader(from.take(FEED));
    let c = r.config_mut();
    c.allow_dangling_amp = true;
    c.allow_unmatched_ends = true;
    c.check_end_names = false;
    c.expand_empty_elements = true;

    let mut feed = Feed::default();
    let (mut show, mut item) = (Draft::default(), None::<Draft>);
    let mut path: Vec<(Spot, String)> = Vec::new();
    let mut grab: Option<Grab> = None;
    let (mut buf, mut known, mut guids) = (Vec::new(), false, HashSet::new());
    'all: loop {
        buf.clear();
        if buf.capacity() > 1 << 20 {
            buf = Vec::new();
        }
        let e = match r.read_event_into(&mut buf) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("shows: feed breaks off: {e}");
                break;
            }
        };
        match e {
            Event::Start(e) => {
                let tag = text(e.name().as_ref()).to_ascii_lowercase();
                if !known && !matches!(tag.as_str(), "rss" | "feed" | "rdf:rdf" | "channel") {
                    break;
                }
                known = true;
                if path.len() > 200 {
                    eprintln!("shows: feed is nested too deep");
                    break;
                }
                let up = path.last().map(|p| p.0);
                let picture = up == Some(Spot::Mute) && path.last().is_some_and(|p| p.1 == "image");
                let attr = |name: &str| {
                    let mut all = e.html_attributes();
                    let found = all.with_checks(false).flatten().find(|a| a.key.as_ref().eq_ignore_ascii_case(name.as_bytes()));
                    found.map(|a| letters(&text(&a.value))).unwrap_or_default()
                };
                let spot = match tag.as_str() {
                    "feed" | "channel" => Spot::Channel,
                    "item" | "entry" => {
                        item = Some(Draft::default());
                        grab = None;
                        Spot::Item
                    }
                    // Atom keeps an author's address next to the name.
                    "image" | "email" | "uri" => Spot::Mute,
                    _ => Spot::Other,
                };
                let here = match up {
                    Some(Spot::Item) => item.as_mut(),
                    Some(Spot::Channel) => Some(&mut show),
                    _ if picture && item.is_none() => Some(&mut show),
                    // Several versions of the same episode come wrapped in a group.
                    _ if tag == "media:content" => item.as_mut(),
                    _ => None,
                };
                if grab.is_some() {
                    if matches!(tag.as_str(), "p" | "br" | "div" | "li") {
                        add(&mut grab, "\n");
                    }
                } else if let Some(d) = here {
                    let depth = path.len();
                    match tag.as_str() {
                        "enclosure" => d.offer(9, &attr("url"), &attr("type"), &attr("length")),
                        "media:content" => d.offer(5, &attr("url"), &attr("type"), &attr("filesize")),
                        "link" if attr("rel").eq_ignore_ascii_case("enclosure") => d.offer(8, &attr("href"), &attr("type"), &attr("length")),
                        "itunes:image" => d.put(Field::Cover, 9, attr("href")),
                        "url" if picture => grab = Some(Grab { field: Field::Cover, rank: 7, depth, text: String::new() }),
                        _ if picture => {}
                        _ => grab = field(&tag).map(|(field, rank)| Grab { field, rank, depth, text: String::new() }),
                    }
                }
                path.push((spot, tag));
            }
            Event::End(e) => {
                // Tags left open are closed along the way, and strays are ignored.
                let tag = text(e.name().as_ref()).to_ascii_lowercase();
                let Some(to) = path.iter().rposition(|p| p.1 == tag) else { continue };
                while path.len() > to {
                    let (was, _) = path.pop().unwrap();
                    if let Some(g) = grab.take_if(|g| g.depth >= path.len()) {
                        item.as_mut().unwrap_or(&mut show).put(g.field, g.rank, g.text);
                    }
                    if was == Spot::Item {
                        let e = item.take().and_then(|d| d.entry());
                        feed.episodes.extend(e.filter(|e| guids.insert(e.guid.clone())));
                        if feed.episodes.len() >= EPISODES {
                            feed.whole = true;
                            break 'all;
                        }
                    }
                }
            }
            Event::Text(t) if path.last().is_some_and(|p| p.0 != Spot::Mute) => add(&mut grab, &text(&t)),
            Event::CData(t) => add(&mut grab, &text(&t)),
            Event::GeneralRef(n) => {
                let n = text(&n);
                match letter(&n) {
                    Some(c) => add(&mut grab, c.encode_utf8(&mut [0; 4])),
                    None => add(&mut grab, &format!("&{n};")),
                }
            }
            Event::Eof => {
                feed.whole = path.is_empty();
                break;
            }
            _ => {}
        }
    }
    if !known {
        return Err("That address isn’t a podcast feed.".into());
    }
    feed.title = line(show.get(Field::Title));
    if feed.title.is_empty() {
        feed.title = "Untitled show".into();
    }
    feed.author = line(show.get(Field::Author));
    feed.about = plain(show.get(Field::About), ABOUT * 2);
    feed.cover = web(show.get(Field::Cover)).unwrap_or_default();
    Ok(feed)
}

// ---------------------------------------------------------------- streaming

/// The file is held in blocks of this many bytes: this many ahead of the listener, and at most
/// this many in all (2 MB).
const BLOCK: u64 = 32 << 10;
const AHEAD: u64 = 48;
const HOLD: usize = 62;
/// Most blocks per request.
const PIECE: u64 = 24;

/// An answer to a request for part of a file.
struct Answer {
    body: ureq::BodyReader<'static>,
    /// First byte sent, and how long the whole file is, if the server says.
    from: u64,
    total: Option<u64>,
    /// Whether the server can jump.
    parts: bool,
    /// Where the redirects led.
    url: String,
    kind: String,
    /// Something that changes when the file does.
    mark: String,
}

/// Asks for bytes `from..=to`. Fails with the server's code, or nothing if it could not be reached.
fn ask(url: &str, from: u64, to: Option<u64>, mark: &str) -> Result<Answer, Option<u16>> {
    let range = to.map_or(format!("bytes={from}-"), |to| format!("bytes={from}-{to}"));
    let mut q = AGENT.get(url).header("Range", range).header("Accept-Encoding", "identity");
    if !mark.is_empty() {
        q = q.header("If-Range", mark);
    }
    let r = q.call().map_err(|e| {
        eprintln!("shows: {e}");
        None
    })?;
    let code = r.status().as_u16();
    // "bytes 0-99/1234", or a star when the server does not know.
    let span = head(&r, "content-range");
    let (first, total) = match code {
        206 => {
            let (a, all) = span.trim_start_matches("bytes").trim().split_once('/').ok_or(None)?;
            (a.split('-').next().and_then(|a| a.parse().ok()).ok_or(None)?, all.parse().ok())
        }
        200 => (0, head(&r, "content-length").parse().ok()),
        _ => return Err(Some(code)),
    };
    if code == 206 && first != from {
        return Err(None);
    }
    let etag = head(&r, "etag");
    Ok(Answer {
        from: first,
        total,
        parts: code == 206,
        url: r.get_uri().to_string(),
        kind: head(&r, "content-type").to_ascii_lowercase(),
        mark: if etag.is_empty() || etag.starts_with("W/") { head(&r, "last-modified") } else { etag },
        body: r.into_body().into_reader(),
    })
}

/// What the listener's side and the network's side share.
#[derive(Default)]
struct Tank {
    /// Blocks by number, with when each was last of use.
    blocks: HashMap<u64, (Vec<u8>, u64)>,
    clock: u64,
    /// Block being read.
    want: u64,
    size: Option<u64>,
    parts: bool,
    /// The server has answered at least once.
    met: bool,
    /// Since when the listener has been waiting.
    thirst: Option<Instant>,
    closed: bool,
    trouble: Option<String>,
}

impl Tank {
    fn store(&mut self, n: u64, b: Vec<u8>) {
        // Whatever is not about to be heard goes first, oldest first.
        while self.blocks.len() >= HOLD {
            let want = self.want;
            let Some(old) = self.blocks.iter().filter(|(k, _)| !(want..want + AHEAD).contains(k)).min_by_key(|(_, v)| v.1).map(|x| *x.0) else { break };
            self.blocks.remove(&old);
        }
        self.clock += 1;
        self.blocks.insert(n, (b, self.clock));
    }
    /// The next block worth fetching, and how many are missing in a row from there.
    fn gap(&self) -> Option<(u64, u64)> {
        let need = |n: &u64| !self.blocks.contains_key(n) && self.size.is_none_or(|s| n * BLOCK < s);
        let first = (self.want..self.want + AHEAD).find(need)?;
        Some((first, (first..self.want + AHEAD).take_while(need).count() as u64))
    }
}

type Shared = Arc<(Mutex<Tank>, Condvar)>;

/// Tells why a stream ended early, if it did.
#[derive(Clone)]
pub struct Health(Shared);

impl Health {
    pub fn trouble(&self) -> Option<String> {
        self.0.0.lock().unwrap().trouble.clone()
    }
}

/// Where in the file which second was heard, every few seconds, for the last few episodes. In an
/// MP3 with a changing bit rate there is no other way to find a place again.
static HEARD: Mutex<Vec<(String, BTreeMap<u32, (f64, u64)>)>> = Mutex::new(Vec::new());
const STEP: f64 = 5.0;

fn hear_at(url: &str, secs: f64, byte: u64) {
    let mut h = HEARD.lock().unwrap();
    let mut one = h.iter().position(|x| x.0 == url).map_or_else(|| (url.to_string(), BTreeMap::new()), |i| h.remove(i));
    one.1.insert((secs / STEP) as u32, (secs, byte));
    if one.1.len() > 20_000 {
        one.1.pop_first();
    }
    h.push(one);
    if h.len() > 8 {
        h.remove(0);
    }
}

/// The last place known at or before `secs`, unless that is too long before to be of use.
fn heard(url: &str, secs: f64) -> Option<(f64, u64)> {
    let h = HEARD.lock().unwrap();
    let all = &h.iter().find(|x| x.0 == url)?.1;
    all.range(..=(secs / STEP) as u32).rev().map(|x| *x.1).find(|x| x.0 <= secs).filter(|x| secs - x.0 < 600.0)
}

/// Counts the frames of an MP3 as they go by, to know what time it is at which byte.
struct Meter {
    url: String,
    secs: f64,
    /// Where the next frame starts, and the bytes of its head that have gone by.
    next: u64,
    head: Vec<u8>,
    noted: f64,
}

impl Meter {
    fn pass(&mut self, at: u64, b: &[u8]) {
        let end = at + b.len() as u64;
        while self.next + (self.head.len() as u64) < end {
            let from = self.next + self.head.len() as u64;
            let Some(i) = from.checked_sub(at) else { return };
            let need = 4 - self.head.len();
            self.head.extend(b[i as usize..].iter().take(need));
            if self.head.len() < 4 {
                return;
            }
            match frame(&self.head) {
                Some(f) => {
                    if self.secs - self.noted >= STEP {
                        self.noted = self.secs;
                        hear_at(&self.url, self.secs, self.next);
                    }
                    self.secs += f.samples as f64 / f.rate as f64;
                    self.next += f.len as u64;
                    self.head.clear();
                }
                // Something in between that is not sound.
                None => {
                    self.next += 1;
                    self.head.remove(0);
                }
            }
        }
    }
}

/// A file on the web that reads and seeks like one on disk, holding 2 MB of it at most.
pub struct Far {
    tank: Shared,
    pos: u64,
    stop: Stop,
    /// Set when the stream is meant to be read from here to the end, without looking back.
    start: Option<u64>,
    meter: Option<Meter>,
}

impl Far {
    /// Starts fetching at once, on a thread of its own that ends when this is dropped.
    fn new(url: &str, stop: Stop) -> Self {
        let tank = Shared::default();
        let (t, url) = (tank.clone(), url.to_string());
        std::thread::spawn(move || fill(&url, &t));
        Far { tank, pos: 0, stop, start: None, meter: None }
    }
    /// Up to `n` bytes from `at`, fewer only at the end.
    fn peek(&mut self, at: u64, n: usize) -> io::Result<Vec<u8>> {
        self.pos = at;
        let mut b = Vec::with_capacity(n);
        self.take(n as u64).read_to_end(&mut b)?;
        Ok(b)
    }
    fn size(&self) -> Option<u64> {
        self.tank.0.lock().unwrap().size
    }
    fn parts(&self) -> bool {
        self.tank.0.lock().unwrap().parts
    }
}

/// Where the redirects of the last few episodes led. Podcast addresses often go through three or
/// four trackers, which takes seconds, and every jump in an episode opens it again.
static LED: Mutex<Vec<(String, String, Instant)>> = Mutex::new(Vec::new());

fn led(url: &str) -> Option<String> {
    let mut l = LED.lock().unwrap();
    l.retain(|x| x.2.elapsed() < Duration::from_secs(1800));
    l.iter().find(|x| x.0 == url).map(|x| x.1.clone())
}

fn lead(url: &str, to: Option<&str>) {
    let mut l = LED.lock().unwrap();
    // Counted from when it was found, since that is when it starts to run out.
    if to.is_some_and(|to| l.iter().any(|x| x.0 == url && x.1 == to)) {
        return;
    }
    l.retain(|x| x.0 != url);
    if let Some(to) = to.filter(|to| *to != url) {
        l.push((url.into(), to.into(), Instant::now()));
        if l.len() > 8 {
            l.remove(0);
        }
    }
}

/// Keeps the tank topped up around where the listener is, until nobody listens.
fn fill(url: &str, shared: &Shared) {
    struct Line {
        body: ureq::BodyReader<'static>,
        at: u64,
        end: Option<u64>,
    }
    let (lock, bell) = &**shared;
    // Later requests go straight to where the redirects led: quicker, and shows with adverts
    // put in on the fly stay the same file throughout.
    let mut direct = led(url).unwrap_or(url.into());
    let mut line: Option<Line> = None;
    let (mut piece, mut last, mut fails) = (4, 0, 0u32);
    loop {
        let (next, run, met, parts, size) = {
            let mut t = lock.lock().unwrap();
            loop {
                if t.closed {
                    return;
                }
                // Fetch in good-sized pieces rather than a little all the time.
                match t.gap() {
                    Some((n, run)) if line.is_some() || n - t.want < AHEAD / 2 => break (n, run, t.met, t.parts, t.size),
                    _ => t = bell.wait(t).unwrap(),
                }
            }
        };
        if next != last + 1 {
            piece = 4;
        }
        // A server that can't jump has to be read through up to the right place.
        if line.as_ref().is_some_and(|l| l.end.is_some_and(|e| l.at >= e) || if parts { l.at != next * BLOCK } else { l.at > next * BLOCK }) {
            line = None;
        }
        let mut go = || -> Result<(), Option<u16>> {
            if line.is_none() {
                let from = if met && !parts { 0 } else { next * BLOCK };
                // The first answer is mostly about what kind of file this is.
                let many = if met { piece.min(run) } else { 2 };
                let a = ask(&direct, from, (parts || !met).then_some((next + many) * BLOCK - 1), "")?;
                if met && (a.total != size || a.parts != parts) {
                    return Err(Some(0));
                }
                if a.kind.starts_with("text/html") {
                    return Err(Some(1));
                }
                piece = (many * 2).min(PIECE);
                direct = a.url;
                lead(url, Some(&direct));
                let mut t = lock.lock().unwrap();
                (t.met, t.parts, t.size) = (true, a.parts, a.total);
                let end = if a.parts { Some(((next + many) * BLOCK).min(a.total.unwrap_or(u64::MAX))) } else { a.total };
                line = Some(Line { body: a.body, at: a.from, end });
            }
            let l = line.as_mut().unwrap();
            let mut b = Vec::with_capacity(BLOCK as usize);
            let broke = (&mut l.body).take(BLOCK).read_to_end(&mut b).inspect_err(|e| eprintln!("shows: {e}")).is_err();
            let end = l.at + b.len() as u64;
            let mut t = lock.lock().unwrap();
            if (b.len() as u64) < BLOCK {
                if broke || l.end.is_some_and(|e| end < e) {
                    return Err(None);
                }
                if t.size.is_none() {
                    t.size = Some(end);
                }
            }
            let n = l.at / BLOCK;
            l.at = end;
            last = n;
            if n >= next && !b.is_empty() {
                t.store(n, b);
            }
            bell.notify_all();
            Ok(())
        };
        let Err(why) = go() else {
            fails = 0;
            continue;
        };
        line = None;
        fails += 1;
        let mut t = lock.lock().unwrap();
        let dry = t.thirst.is_some_and(|t| t.elapsed() > Duration::from_secs(20));
        let straight = direct == url;
        let give_up = match why {
            Some(1) => straight,
            Some(0) => straight || fails > 2,
            Some(401 | 403 | 404 | 410 | 416) => straight,
            _ => (!t.met && fails >= 3) || (fails >= 5 && dry),
        };
        if give_up {
            t.trouble = Some(match why {
                Some(0) => "This episode changed on its server. Play it again to go on.".into(),
                Some(1) => "The show’s server sent a web page instead of sound.".into(),
                Some(c) => refused(c),
                None if t.met => "The connection to the show’s server dropped.".into(),
                None => LOST.into(),
            });
            bell.notify_all();
            return;
        }
        // Addresses found through a redirect run out after a while, for instance over a long pause.
        if why.is_some() || fails > 1 {
            direct = url.into();
            lead(url, None);
        }
        // The first try again is free, since servers hang up on idle lines all the time. With
        // nobody waiting there is no hurry.
        let calm = t.thirst.is_none();
        let wait = if fails == 1 { 0 } else { (200u64 << fails.min(8)).min(if calm { 30_000 } else { 4_000 }) };
        drop(bell.wait_timeout_while(t, Duration::from_millis(wait), |t| !t.closed && calm == t.thirst.is_none()).unwrap());
    }
}

impl Read for Far {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let (lock, bell) = &*self.tank;
        let (n, from) = (self.pos / BLOCK, (self.pos % BLOCK) as usize);
        let mut t = lock.lock().unwrap();
        loop {
            if self.stop.now() {
                return Err(io::Error::other("stopped"));
            }
            if out.is_empty() || t.size.is_some_and(|s| self.pos >= s) {
                return Ok(0);
            }
            if t.want != n {
                t.want = n;
                bell.notify_all();
            }
            t.clock += 1;
            let clock = t.clock;
            if let Some((b, used)) = t.blocks.get_mut(&n) {
                *used = clock;
                let k = out.len().min(b.len().saturating_sub(from));
                out[..k].copy_from_slice(&b[from..from + k]);
                t.thirst = None;
                drop(t);
                if let Some(m) = &mut self.meter {
                    m.pass(self.pos, &out[..k]);
                }
                self.pos += k as u64;
                return Ok(k);
            }
            if let Some(why) = &t.trouble {
                return Err(io::Error::other(why.clone()));
            }
            if t.thirst.is_none() {
                t.thirst = Some(Instant::now());
                bell.notify_all();
            }
            if t.thirst.is_some_and(|t| t.elapsed() > Duration::from_secs(90)) {
                t.trouble = Some("The show’s server stopped answering.".into());
            }
            t = bell.wait_timeout(t, Duration::from_millis(40)).unwrap().0;
        }
    }
}

impl Seek for Far {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        if self.start.is_some() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let at = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
            SeekFrom::End(n) => self.size().ok_or(io::ErrorKind::Unsupported)?.checked_add_signed(n),
        };
        self.pos = at.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

impl MediaSource for Far {
    fn is_seekable(&self) -> bool {
        self.start.is_none() && self.parts() && self.size().is_some()
    }
    fn byte_len(&self) -> Option<u64> {
        if self.start.is_some() { None } else { self.size() }
    }
}

impl Drop for Far {
    fn drop(&mut self) {
        self.tank.0.lock().unwrap().closed = true;
        self.tank.1.notify_all();
    }
}

/// An MP4 file with everything but its sound hidden. Chapter titles and cover pictures are
/// tracks of their own in there, which make the player jump about, and make seeking fail near
/// the end when they are shorter than the sound.
struct Veil<R> {
    from: R,
    pos: u64,
    /// Where the names of the hidden tracks are.
    spots: Vec<u64>,
}

impl<R: Read + Seek> Veil<R> {
    fn new(mut from: R) -> io::Result<Self> {
        let m = movie(&mut from).unwrap_or_default();
        let spots = m.tracks.iter().filter(|t| !m.pieces && &t.kind != b"soun").map(|t| t.name).collect();
        from.seek(SeekFrom::Start(0))?;
        Ok(Veil { from, pos: 0, spots })
    }
}

impl<R: Read> Read for Veil<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.from.read(out)?;
        for s in &self.spots {
            for (i, c) in b"free".iter().enumerate() {
                if let Some(at) = (s + i as u64).checked_sub(self.pos).filter(|at| *at < n as u64) {
                    out[at as usize] = *c;
                }
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Seek> Seek for Veil<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pos = self.from.seek(to)?;
        Ok(self.pos)
    }
}

impl<R: MediaSource> MediaSource for Veil<R> {
    fn is_seekable(&self) -> bool {
        self.from.is_seekable()
    }
    fn byte_len(&self) -> Option<u64> {
        self.from.byte_len()
    }
}

/// A file on disk for the player, with the extras of an audiobook out of the way.
pub fn file(path: &Path) -> io::Result<Box<dyn MediaSource>> {
    let f = File::open(path)?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    Ok(if ["m4b", "m4a", "mp4"].contains(&ext.as_str()) { Box::new(Veil::new(f)?) } else { Box::new(f) })
}

/// Sound from the web, ready for the player.
pub struct Stream {
    pub source: Box<dyn MediaSource>,
    pub health: Health,
    /// What kind of file it is, as a hint: "mp3", "m4a", or empty.
    pub ext: &'static str,
    /// Where to seek to once the file is open, in seconds. 0 if the stream already starts there.
    pub seek: f64,
}

/// Opens an episode `at` seconds in. Reads only the front of the file and the place asked for.
pub fn open(url: &str, at: f64, stop: Stop) -> Res<Stream> {
    let url = web(url).ok_or("That isn’t a web address.")?;
    let at = if at.is_finite() { at.max(0.0) } else { 0.0 };
    let mut far = Far::new(&url, stop.clone());
    let health = Health(far.tank.clone());
    let bad = |e: io::Error| if stop.now() { "stopped".into() } else { health.trouble().unwrap_or_else(|| lost(e)) };
    let mut b = far.peek(0, 12).map_err(bad)?;
    if b.is_empty() {
        return Err("The show’s server sent an empty file.".into());
    }
    // Tags with a big picture in them can be passed over.
    let mut start = 0;
    for _ in 0..4 {
        let Some(n) = tag_size(&b) else { break };
        start += n;
        b = far.peek(start, 12).map_err(bad)?;
    }
    let parts = far.is_seekable();
    let mut ext = "";
    if start == 0 && b.get(4..8) == Some(b"ftyp") {
        ext = "m4a";
    } else {
        let b = far.peek(start, 48 << 10).map_err(bad)?;
        if let Some(first) = sync(&b) {
            start += first as u64;
            let (mut seek, mut secs) = (at, 0.0);
            let whole = far.size().unwrap_or(0);
            let steady = rates(&b[first..]).1;
            if let Some(size) = far.size().filter(|_| parts && at > 0.0) {
                let guess = |at: f64| locate(&b[first..], start, size, at);
                let known = heard(&url, at).filter(|k| !steady && k.1 >= start && k.1 < size);
                if let Some(k) = known.filter(|k| at - k.0 < 30.0) {
                    // The player reads the last few seconds itself, so this is exact.
                    (seek, secs, start) = (at - k.0, k.0, k.1);
                } else {
                    let to = known.map_or_else(|| guess(at), |k| k.1 + guess(at).saturating_sub(guess(k.0)));
                    let to = to.min(size.saturating_sub(16 << 10)).max(start);
                    let near = far.peek(to, 16 << 10).map_err(bad)?;
                    start = to + sync(&near).unwrap_or(0) as u64;
                    (seek, secs) = (0.0, at);
                }
            }
            if !steady && whole > 0 {
                hear_at(&url, secs, start);
                far.meter = Some(Meter { url, secs, next: start, head: Vec::new(), noted: secs });
            }
            (far.pos, far.start) = (start, Some(start));
            return Ok(Stream { source: Box::new(far), health, ext: "mp3", seek });
        }
    }
    if ext == "m4a" && !parts {
        // The index has to come before the sound, since there is no going to the end and back.
        let mut at = 0;
        for _ in 0..16 {
            let b = far.peek(at, 8).map_err(bad)?;
            if b.get(4..8).is_none_or(|n| n == b"mdat") {
                return Err("This show’s server can’t stream that one. Download it to listen.".into());
            }
            if &b[4..] == b"moov" {
                break;
            }
            at += be32(&b, 0).unwrap_or(0).max(8) as u64;
        }
    }
    far.pos = 0;
    if ext == "m4a" && parts {
        let v = Veil::new(far).map_err(bad)?;
        return Ok(Stream { source: Box::new(v), health, ext, seek: at });
    }
    Ok(Stream { source: Box::new(far), health, ext, seek: at })
}

/// Length of the ID3 tag at the front of `b`.
fn tag_size(b: &[u8]) -> Option<u64> {
    let n = b.get(..10).filter(|b| b.starts_with(b"ID3") && b[6..].iter().all(|b| *b < 128))?;
    Some(n[6..].iter().fold(0, |a, b| a << 7 | *b as u64) + if n[5] & 16 != 0 { 20 } else { 10 })
}

/// One frame of MP3.
struct Frame {
    len: usize,
    /// Bits per second, samples per second, samples in the frame.
    bits: u32,
    rate: u32,
    samples: u32,
    /// Bytes from the start to where a Xing tag would be.
    side: usize,
}

fn frame(b: &[u8]) -> Option<Frame> {
    let b = b.get(..4)?;
    // Layer 3 only.
    if b[0] != 0xff || b[1] & 0xe6 != 0xe2 {
        return None;
    }
    let (new, half) = (b[1] >> 3 & 3 == 3, b[1] >> 3 & 3 == 0);
    if b[1] >> 3 & 3 == 1 {
        return None;
    }
    let table: [u32; 15] = if new { [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320] } else { [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160] };
    let bits = *table.get(b[2] as usize >> 4).filter(|b| **b > 0)? * 1000;
    let rate = *[44100, 48000, 32000].get(b[2] as usize >> 2 & 3)? / if new { 1 } else if half { 4 } else { 2 };
    let samples = if new { 1152 } else { 576 };
    let mono = b[3] >> 6 == 3;
    let side = 4 + match (new, mono) {
        (true, false) => 32,
        (false, true) => 9,
        _ => 17,
    };
    Some(Frame { len: (samples / 8 * bits / rate + (b[2] as u32 >> 1 & 1)) as usize, bits, rate, samples, side })
}

/// Where the first real frame begins: one with two more like it right behind.
fn sync(b: &[u8]) -> Option<usize> {
    (0..b.len()).find(|&i| {
        let mut at = i;
        let mut rate = 0;
        for n in 0..3 {
            // The end of what was read counts as a match, if something came before.
            if n > 0 && at + 4 > b.len() {
                return true;
            }
            let Some(f) = frame(&b[at..]).filter(|f| rate == 0 || f.rate == rate) else { return false };
            (rate, at) = (f.rate, at + f.len);
        }
        true
    })
}

/// The byte `at` seconds into an MP3 whose sound starts with `b` at byte `start`. Exact when the
/// bit rate is constant, as it is for nearly all podcasts; otherwise as good as the file's own
/// table of contents, or its average.
fn locate(b: &[u8], start: u64, size: u64, at: f64) -> u64 {
    let Some(first) = frame(b) else { return start };
    let all = (size - start) as f64;
    let num = |i: usize| b.get(i..i + 4).map_or(0, |b| u32::from_be_bytes(b.try_into().unwrap()));
    let mut mean = None;
    let (mut from, x) = (0, first.side);
    let secs = |frames: u32| frames as f64 * first.samples as f64 / first.rate as f64;
    if b.get(x..x + 4).is_some_and(|t| t == b"Xing" || t == b"Info") {
        from = first.len;
        let flags = num(x + 4);
        let (frames, bytes, mut i) = (num(x + 8), num(x + 12) as f64, x + 8);
        i += (flags & 1) as usize * 4 + (flags >> 1 & 1) as usize * 4;
        // Files put together from several still carry the numbers of the first.
        if flags & 3 == 3 && frames > 0 && (bytes - all).abs() < all / 50.0 + 4096.0 {
            mean = Some(bytes / secs(frames));
            if let Some(toc) = b.get(i..i + 100).filter(|t| flags & 4 != 0 && b[x] == b'X' && t.windows(2).all(|w| w[0] <= w[1])) {
                let part = (at / secs(frames)).min(1.0) * 100.0;
                let n = (part as usize).min(99);
                let (lo, hi) = (toc[n] as f64, toc.get(n + 1).map_or(256.0, |t| *t as f64));
                return start + ((lo + (hi - lo) * (part - n as f64)) / 256.0 * bytes) as u64;
            }
        }
    } else if b.get(36..40) == Some(b"VBRI") && num(50) > 0 {
        mean = Some(num(46) as f64 / secs(num(50)));
    }
    let (own, same) = rates(b);
    start + from as u64 + (at * if same { own } else { mean.unwrap_or(own) }) as u64
}

/// Bytes per second of the frames in `b`, and whether they are all alike.
fn rates(b: &[u8]) -> (f64, bool) {
    let info = frame(b).filter(|f| b.get(f.side..f.side + 4).is_some_and(|t| t == b"Xing" || t == b"Info"));
    let mut i = info.map_or(0, |f| f.len);
    let (mut secs, mut from, mut kind, mut same) = (0.0, i, None, true);
    if b.get(36..40) == Some(b"VBRI") || frame(b).is_some_and(|f| b.get(f.side..f.side + 4) == Some(b"Xing")) {
        same = false;
    }
    while let Some(f) = b.get(i..).and_then(frame) {
        // The very first frame is often an odd one out.
        if kind.is_none() {
            (kind, from) = (Some(f.bits), i);
        }
        same &= kind == Some(f.bits);
        secs += f.samples as f64 / f.rate as f64;
        i += f.len;
    }
    match kind {
        Some(bits) if same => (bits as f64 / 8.0, true),
        Some(_) => ((i - from) as f64 / secs, false),
        None => (16000.0, false),
    }
}

// ---------------------------------------------------------------- keeping episodes

/// Where an episode plays from: its file if it was downloaded, else its address.
pub fn place(dir: &Path, e: &Episode) -> PathBuf {
    e.remind();
    let kept = e.file.as_ref().map(|f| dir.join("episodes").join(f));
    kept.filter(|f| f.is_file()).unwrap_or_else(|| e.url.clone().into())
}

/// The name an episode's file gets. Never made of anything the feed says.
fn file_name(id: i64, url: &str) -> String {
    let hash = url.bytes().fold(0x811c9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x01000193));
    let path = url.split('?').next().unwrap_or("").to_ascii_lowercase();
    let ext = ["m4a", "m4b", "mp4", "m4v", "aac", "ogg", "oga", "wav", "flac"].iter().find(|e| path.ends_with(&format!(".{e}"))).unwrap_or(&"mp3");
    format!("{id}-{hash:08x}.{ext}")
}

/// Downloads an episode into the `episodes` folder under `dir`, going on where an earlier try
/// left off. `tell` hears how many bytes are there and how many there will be. Stopping keeps
/// what has arrived. Pass the result to `downloaded`.
pub fn download(dir: &Path, e: &Episode, stop: &Stop, tell: impl Fn(u64, Option<u64>)) -> Res<PathBuf> {
    let url = web(&e.url).ok_or("That episode has no web address.")?;
    let disk = |e: io::Error| {
        eprintln!("shows: {e}");
        if e.kind() == io::ErrorKind::StorageFull { "The disk is full.".to_string() } else { "Can’t save the episode on this disk.".into() }
    };
    let folder = dir.join("episodes");
    std::fs::create_dir_all(&folder).map_err(disk)?;
    let name = file_name(e.id, &url);
    let (done, part, note) = (folder.join(&name), folder.join(format!("{name}.part")), folder.join(format!("{name}.txt")));
    if done.is_file() {
        return Ok(done);
    }
    let mut f = File::options().create(true).truncate(false).write(true).open(&part).map_err(disk)?;
    if f.try_lock().is_err() {
        return Err("That episode is already being downloaded.".into());
    }
    let mut have = f.seek(SeekFrom::End(0)).map_err(disk)?;
    let empty = |f: &mut File| f.set_len(0).and_then(|_| f.rewind()).map_err(disk);
    // Without something to tell whether the file is still the same, it is safer to start over.
    let mut mark = std::fs::read_to_string(&note).unwrap_or_default();
    if mark.is_empty() && have > 0 {
        empty(&mut f)?;
        have = 0;
    }
    let (mut direct, mut size, mut fails) = (url.clone(), None, 0u32);
    let mut buf = vec![0; 64 << 10];
    loop {
        if stop.now() {
            return Err("stopped".into());
        }
        let why = match ask(&direct, have, None, if have > 0 { &mark } else { "" }) {
            Ok(mut a) => {
                if a.kind.starts_with("text/html") {
                    return Err("The show’s server sent a web page instead of sound.".into());
                }
                // Not the rest of what is here: a server that can't, or a file that changed.
                if a.from != have || (size.is_some() && a.total != size) {
                    empty(&mut f)?;
                    have = 0;
                    size = None;
                    if a.from != 0 {
                        direct = url.clone();
                        continue;
                    }
                }
                size = a.total.or(size);
                direct = a.url;
                if mark != a.mark {
                    mark = a.mark;
                    std::fs::write(&note, &mark).map_err(disk)?;
                }
                let mut told = 0;
                let end = loop {
                    if stop.now() {
                        return Err("stopped".into());
                    }
                    match a.body.read(&mut buf) {
                        Ok(0) => break true,
                        Ok(n) => {
                            f.write_all(&buf[..n]).map_err(disk)?;
                            have += n as u64;
                            fails = 0;
                            if have - told >= 256 << 10 || Some(have) == size {
                                told = have;
                                tell(have, size);
                            }
                        }
                        Err(e) => {
                            eprintln!("shows: {e}");
                            break false;
                        }
                    }
                };
                if size.map_or(end, |s| have >= s) {
                    break;
                }
                None
            }
            // Asked for more than there is: it was already complete, or it is another file now.
            Err(Some(416)) if have > 0 => {
                empty(&mut f)?;
                have = 0;
                None
            }
            Err(why) => why,
        };
        fails += 1;
        match why {
            Some(c @ (401 | 403 | 404 | 410)) if direct == url => return Err(refused(c)),
            _ if fails > 6 => return Err(why.map_or("The connection dropped. What arrived is kept, so you can go on later.".into(), refused)),
            Some(_) => direct = url.clone(),
            None => {}
        }
        let until = Instant::now() + Duration::from_millis(if fails == 1 { 0 } else { 200 << fails });
        while Instant::now() < until && !stop.now() {
            std::thread::sleep(Duration::from_millis(40));
        }
    }
    if have == 0 {
        return Err("The show’s server sent an empty file.".into());
    }
    f.sync_all().map_err(disk)?;
    drop(f);
    std::fs::rename(&part, &done).map_err(disk)?;
    let _ = std::fs::remove_file(note);
    Ok(done)
}

/// Remembers a finished download.
pub fn downloaded(db: &Connection, id: i64, file: &Path) -> Res<()> {
    let name = file.file_name().and_then(|n| n.to_str()).ok_or("That file has no name.")?;
    db.execute("update episodes set file=? where id=?", params![name, id]).map(|_| ()).map_err(base)
}

/// Deletes an episode's file, or what there is of it. The episode itself stays.
pub fn delete_download(db: &Connection, dir: &Path, id: i64) -> Res<()> {
    let Some(e) = episode(db, id)? else { return Ok(()) };
    let name = web(&e.url).map(|u| file_name(id, &u)).unwrap_or_default();
    for f in [e.file.unwrap_or_default(), name.clone(), format!("{name}.part"), format!("{name}.txt")] {
        // Only ever a plain name inside the folder.
        if !f.is_empty() && Path::new(&f).components().count() == 1 && !f.contains("..") {
            match std::fs::remove_file(dir.join("episodes").join(f)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err("Can’t delete the file. It may be playing right now.".into()),
                _ => {}
            }
        }
    }
    db.execute("update episodes set file=null where id=?", [id]).map(|_| ()).map_err(base)
}

// ---------------------------------------------------------------- chapters

/// A chapter: seconds from the start, and its title.
pub type Chapter = (f64, String);

/// What the front matter of an MP4 file says about its tracks.
#[derive(Default)]
struct Movie {
    tracks: Vec<Track>,
    /// Ticks per second.
    scale: f64,
    /// Cut into fragments, each with a front matter of its own.
    pieces: bool,
    /// Nero's list of chapters.
    nero: Vec<Chapter>,
}

#[derive(Default)]
struct Track {
    /// Where the four letters naming this track's box are.
    name: u64,
    id: u32,
    kind: [u8; 4],
    scale: f64,
    /// Silence before it starts, in ticks of the movie.
    wait: f64,
    /// Tracks that hold this one's chapters.
    chapters: Vec<u32>,
    /// Where the tables of samples are.
    table: (u64, u64),
}

/// The boxes between two places: name, and where the inside starts and ends.
fn boxes<R: Read + Seek>(r: &mut R, mut at: u64, end: u64) -> io::Result<Vec<([u8; 4], u64, u64)>> {
    let mut out = Vec::new();
    while at + 8 <= end && out.len() < 4096 {
        r.seek(SeekFrom::Start(at))?;
        let mut h = [0; 8];
        r.read_exact(&mut h)?;
        let (mut size, mut inside) = (u32::from_be_bytes(h[..4].try_into().unwrap()) as u64, at + 8);
        if size == 1 {
            let mut b = [0; 8];
            r.read_exact(&mut b)?;
            (size, inside) = (u64::from_be_bytes(b), at + 16);
        } else if size == 0 {
            size = end - at;
        }
        let next = at.saturating_add(size).min(end);
        if next < inside {
            break;
        }
        out.push((h[4..].try_into().unwrap(), inside, next));
        at = next;
    }
    Ok(out)
}

/// The inside of a box, as long as it is of a sensible size.
fn inside<R: Read + Seek>(r: &mut R, (from, to): (u64, u64)) -> io::Result<Vec<u8>> {
    let mut b = Vec::new();
    r.seek(SeekFrom::Start(from))?;
    r.take((to - from).min(1 << 20)).read_to_end(&mut b)?;
    Ok(b)
}

fn be32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(i..i.checked_add(4)?)?.try_into().ok()?))
}
fn be64(b: &[u8], i: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(i..i.checked_add(8)?)?.try_into().ok()?))
}

/// Ticks per second, from an `mvhd` or `mdhd` box.
fn scale(b: &[u8]) -> f64 {
    be32(b, if b.first() == Some(&1) { 20 } else { 12 }).unwrap_or(1).max(1) as f64
}

fn movie<R: Read + Seek>(from: &mut R) -> io::Result<Movie> {
    let end = from.seek(SeekFrom::End(0))?;
    let r = &mut BufReader::with_capacity(16 << 10, from);
    let mut m = Movie { scale: 1.0, ..Default::default() };
    let Some(moov) = boxes(r, 0, end)?.into_iter().find(|b| &b.0 == b"moov") else { return Ok(m) };
    for (name, a, z) in boxes(r, moov.1, moov.2)? {
        match &name {
            b"mvhd" => m.scale = scale(&inside(r, (a, z))?),
            b"mvex" => m.pieces = true,
            b"udta" => {
                for (_, a, z) in boxes(r, a, z)?.into_iter().filter(|b| &b.0 == b"chpl") {
                    m.nero = nero(&inside(r, (a, z))?).unwrap_or_default();
                }
            }
            b"trak" if m.tracks.len() < 64 => {
                let mut t = Track { name: a - 4, scale: 1.0, ..Default::default() };
                for (name, a, z) in boxes(r, a, z)? {
                    match &name {
                        b"tkhd" => {
                            let b = inside(r, (a, z))?;
                            t.id = be32(&b, if b.first() == Some(&1) { 20 } else { 12 }).unwrap_or(0);
                        }
                        b"edts" => {
                            for (_, a, z) in boxes(r, a, z)?.into_iter().filter(|b| &b.0 == b"elst") {
                                let b = inside(r, (a, z))?;
                                // An edit with no place in the track is a gap.
                                let (long, time) = if b.first() == Some(&1) { (be64(&b, 8), be64(&b, 16)) } else { (be32(&b, 8).map(u64::from), be32(&b, 12).map(|t| t as i32 as u64)) };
                                if time == Some(u64::MAX) {
                                    t.wait = long.unwrap_or(0) as f64;
                                }
                            }
                        }
                        b"tref" => {
                            for (_, a, z) in boxes(r, a, z)?.into_iter().filter(|b| &b.0 == b"chap") {
                                t.chapters = inside(r, (a, z))?.chunks_exact(4).filter_map(|c| be32(c, 0)).collect();
                            }
                        }
                        b"mdia" => {
                            for (name, a, z) in boxes(r, a, z)? {
                                match &name {
                                    b"mdhd" => t.scale = scale(&inside(r, (a, z))?),
                                    b"hdlr" => t.kind = inside(r, (a, z))?.get(8..12).and_then(|k| k.try_into().ok()).unwrap_or_default(),
                                    b"minf" => {
                                        if let Some(b) = boxes(r, a, z)?.into_iter().find(|b| &b.0 == b"stbl") {
                                            t.table = (b.1, b.2);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
                m.tracks.push(t);
            }
            _ => {}
        }
    }
    Ok(m)
}

/// Nero's list: a count, then for each a time in tenths of a microsecond and a short title.
fn nero(b: &[u8]) -> Option<Vec<Chapter>> {
    let mut i = if *b.first()? == 0 { 4 } else { 8 };
    let n = *b.get(i)?;
    i += 1;
    let mut out = Vec::new();
    for _ in 0..n {
        let (Some(t), Some(len)) = (be64(b, i), b.get(i + 8)) else { break };
        let Some(s) = b.get(i + 9..i + 9 + *len as usize) else { break };
        out.push((t as f64 / 1e7, text(s)));
        i += 9 + *len as usize;
    }
    Some(out)
}

/// QuickTime's list: a track of text, with one sample per chapter.
fn quick<R: Read + Seek>(r: &mut R, t: &Track, movie: f64) -> io::Result<Vec<Chapter>> {
    let r = &mut BufReader::with_capacity(4 << 10, r);
    let (mut times, mut runs, mut sizes, mut places, mut same) = (vec![], vec![], vec![], vec![], 0);
    for (name, a, z) in boxes(r, t.table.0, t.table.1)? {
        let mut b = Vec::new();
        if [b"stts", b"stsc", b"stsz", b"stco", b"co64"].contains(&&name) {
            b = inside(r, (a, z))?;
        }
        let list = |from: usize, wide: usize| b.get(from..).unwrap_or_default().chunks_exact(wide * 4).map(|c| c.chunks_exact(4).map(|n| be32(n, 0).unwrap()).collect::<Vec<_>>()).collect::<Vec<_>>();
        match &name {
            b"stts" => times = list(8, 2),
            b"stsc" => runs = list(8, 3),
            b"stsz" => (same, sizes) = (be32(&b, 4).unwrap_or(0), list(12, 1)),
            b"stco" => places = list(8, 1).iter().map(|p| p[0] as u64).collect(),
            b"co64" => places = list(8, 2).iter().map(|p| (p[0] as u64) << 32 | p[1] as u64).collect(),
            _ => {}
        }
    }
    let mut starts = times.iter().flat_map(|t| std::iter::repeat_n(t[1] as u64, t[0] as usize)).scan(0u64, |at, d| {
        let t = *at;
        *at += d;
        Some(t)
    });
    let (mut out, mut n) = (Vec::new(), 0usize);
    'all: for (i, place) in places.iter().enumerate() {
        let many = runs.iter().rev().find(|r| r[0] as usize <= i + 1).map_or(1, |r| r[1]);
        let mut at = *place;
        for _ in 0..many {
            let size = if same > 0 { same } else { sizes.get(n).map_or(0, |s| s[0]) };
            let Some(start) = starts.next().filter(|_| size > 0 && out.len() < MOST) else { break 'all };
            let b = inside(r, (at, at.saturating_add(size.min(2048) as u64)))?;
            let len = b.get(..2).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]) as usize);
            let s = b.get(2..(2 + len).min(b.len())).unwrap_or_default();
            out.push((start as f64 / t.scale + t.wait / movie, if s.starts_with(&[0xfe, 0xff]) || s.starts_with(&[0xff, 0xfe]) { id3_text(1, s) } else { text(s) }));
            n += 1;
            at += size as u64;
        }
    }
    Ok(out)
}

/// Most chapters read from one file.
const MOST: usize = 2000;

/// Reads past the zero that ID3 puts after every 255, so nothing in a tag looks like sound.
struct Clean<R> {
    from: R,
    on: bool,
    last: bool,
}

impl<R: BufRead> Read for Clean<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if !self.on {
            return self.from.read(out);
        }
        let mut n = 0;
        while n < out.len() {
            let b = self.from.fill_buf()?;
            let Some(&c) = b.first() else { break };
            self.from.consume(1);
            if !(self.last && c == 0) {
                out[n] = c;
                n += 1;
            }
            self.last = c == 0xff;
        }
        Ok(n)
    }
}

fn id3_text(kind: u8, b: &[u8]) -> String {
    let wide = |big: bool, b: &[u8]| {
        let pairs = b.chunks_exact(2).map(|c| if big { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) });
        char::decode_utf16(pairs.take_while(|c| *c != 0)).map(|c| c.unwrap_or('\u{fffd}')).collect()
    };
    match kind {
        1 if b.starts_with(&[0xfe, 0xff]) => wide(true, &b[2..]),
        1 => wide(false, b.strip_prefix(&[0xff, 0xfe]).unwrap_or(b)),
        2 => wide(true, b),
        _ => text(b.split(|b| *b == 0).next().unwrap_or_default()),
    }
}

/// Chapters from an ID3 tag, without loading the pictures in it.
fn id3<R: Read>(r: R) -> io::Result<Vec<Chapter>> {
    let mut r = BufReader::with_capacity(16 << 10, r);
    let mut h = [0; 10];
    r.read_exact(&mut h)?;
    let Some(size) = tag_size(&h) else { return Ok(vec![]) };
    let (new, flags) = (h[3] >= 4, h[5]);
    if h[3] < 3 {
        return Ok(vec![]);
    }
    // Before version 4 the zeros run through the whole tag, since then through each frame.
    let mut r = Clean { from: r.take(size - 10), on: flags & 128 != 0 && !new, last: false };
    if flags & 64 != 0 {
        let mut b = [0; 4];
        r.read_exact(&mut b)?;
        let n = if new { b.iter().fold(0, |a, b| a << 7 | *b as u64).saturating_sub(4) } else { u32::from_be_bytes(b) as u64 };
        io::copy(&mut (&mut r).take(n), &mut io::sink())?;
    }
    let mut out = Vec::new();
    frames(&mut r, new, flags & 128 != 0, &mut |name, mut body| {
        if name != b"CHAP" || out.len() >= MOST {
            return Ok(());
        }
        // A name of its own that ends with a zero, then start, end and two places in the file.
        let mut b = [0; 1];
        while body.read(&mut b)? == 1 && b[0] != 0 {}
        let mut t = [0; 16];
        body.read_exact(&mut t)?;
        let start = be32(&t, 0).unwrap_or(0);
        let mut title = String::new();
        frames(&mut body, new, false, &mut |name, body| {
            if name == b"TIT2" {
                let mut b = Vec::new();
                body.take(4096).read_to_end(&mut b)?;
                if let Some((kind, s)) = b.split_first() {
                    title = id3_text(*kind, s);
                }
            }
            Ok(())
        })?;
        if start != u32::MAX {
            out.push((start as f64 / 1000.0, title));
        }
        Ok(())
    })?;
    Ok(out)
}

/// Hands every ID3 frame in `r` to `each`, skipping what it leaves unread.
fn frames(r: &mut dyn Read, new: bool, zeros: bool, each: &mut dyn FnMut(&[u8; 4], &mut dyn Read) -> io::Result<()>) -> io::Result<()> {
    loop {
        let mut h = [0; 10];
        if r.read_exact(&mut h).is_err() || h[0] == 0 {
            return Ok(());
        }
        let name: [u8; 4] = h[..4].try_into().unwrap();
        // Some programs write version 4 with the sizes of version 3.
        let size = if new && h[4..8].iter().all(|b| *b < 128) { h[4..8].iter().fold(0, |a, b| a << 7 | *b as u64) } else { be32(&h, 4).unwrap() as u64 };
        let mut body = r.take(size);
        if new && h[9] & 1 != 0 {
            io::copy(&mut (&mut body).take(4), &mut io::sink())?;
        }
        let on = new && (zeros || h[9] & 2 != 0);
        // Packed or locked frames are of no use.
        let plain = if new { h[9] & 12 == 0 } else { h[9] & 192 == 0 };
        if plain {
            let mut b = Clean { from: BufReader::with_capacity(256, &mut body), on, last: false };
            // A broken frame does not spoil the rest.
            let _ = each(&name, &mut b);
        }
        io::copy(&mut body, &mut io::sink())?;
    }
}

/// Chapters of any MP3 or MP4 file, be it on disk or a `Far` one. In order, with no title left empty.
fn chapters_in<R: Read + Seek>(r: &mut R) -> io::Result<Vec<Chapter>> {
    let mut h = [0; 12];
    r.seek(SeekFrom::Start(0))?;
    r.read_exact(&mut h)?;
    r.seek(SeekFrom::Start(0))?;
    let mut list = if &h[4..8] == b"ftyp" {
        let m = movie(r)?;
        let wanted: Vec<u32> = m.tracks.iter().flat_map(|t| t.chapters.clone()).collect();
        // The other kind of chapter track holds pictures.
        let t = m.tracks.iter().find(|t| wanted.contains(&t.id) && [*b"text", *b"sbtl"].contains(&t.kind));
        let list = t.map(|t| quick(r, t, m.scale)).transpose().unwrap_or_default().unwrap_or_default();
        // Nero's list stops at 255. Up to there its times are the better ones, while its titles are cut short.
        if list.len() > m.nero.len() {
            list
        } else if list.len() == m.nero.len() {
            m.nero.into_iter().zip(list).map(|(n, q)| (n.0, q.1)).collect()
        } else {
            m.nero
        }
    } else if h.starts_with(b"ID3") {
        id3(r)?
    } else {
        vec![]
    };
    list.sort_by(|a, b| a.0.total_cmp(&b.0));
    list.dedup_by(|b, a| b.0 == a.0);
    for (i, c) in list.iter_mut().enumerate() {
        c.1 = c.1.chars().filter(|c| !c.is_control()).take(300).collect::<String>().trim().to_string();
        if c.1.is_empty() {
            c.1 = format!("Chapter {}", i + 1);
        }
    }
    Ok(list)
}

/// Chapters of a file, or of a folder that is a book. Empty if there are none.
pub fn chapters(path: &Path) -> Vec<Chapter> {
    if path.is_dir() {
        return book(path).map(|b| b.chapters()).unwrap_or_default();
    }
    File::open(path).and_then(|mut f| chapters_in(&mut f)).unwrap_or_default()
}

/// Chapters of an episode that is streamed. Reads only the parts that hold them.
pub fn chapters_web(url: &str, stop: Stop) -> Vec<Chapter> {
    web(url).and_then(|u| chapters_in(&mut Far::new(&u, stop)).ok()).unwrap_or_default()
}

// ---------------------------------------------------------------- audiobooks

#[derive(Clone, Debug)]
pub struct Book {
    /// The file, or the folder with the parts in it. This is what its place is remembered under.
    pub path: PathBuf,
    pub title: String,
    pub author: String,
    pub secs: f64,
    pub parts: Vec<Part>,
}

#[derive(Clone, Debug)]
pub struct Part {
    pub path: PathBuf,
    pub title: String,
    /// Seconds into the book at which this part begins.
    pub start: f64,
    pub secs: f64,
}

impl Book {
    /// The part playing `at` seconds into the book, and how far into it that is.
    pub fn part(&self, at: f64) -> Option<(usize, f64)> {
        let i = self.parts.iter().rposition(|p| p.start <= at).unwrap_or(0);
        self.parts.get(i).map(|p| (i, (at - p.start).max(0.0)))
    }
    /// All chapters, counted from the start of the book.
    pub fn chapters(&self) -> Vec<Chapter> {
        let one = self.parts.len() == 1;
        self.parts
            .iter()
            .flat_map(|p| {
                let own = chapters(&p.path);
                if one || own.len() > 1 { own.into_iter().map(|c| (c.0 + p.start, c.1)).collect() } else { vec![(p.start, p.title.clone())] }
            })
            .collect()
    }
}

/// What the tags of one file say.
struct Facts {
    title: String,
    artist: String,
    album: String,
    genre: String,
    /// Disc and number.
    no: (u32, u32),
    secs: f64,
}

fn facts(path: &Path) -> Option<Facts> {
    let f = Probe::open(path).ok()?.options(ParseOptions::new().read_cover_art(false)).guess_file_type().ok()?.read().ok()?;
    let mut x = Facts { title: String::new(), artist: String::new(), album: String::new(), genre: String::new(), no: (0, 0), secs: f.properties().duration().as_secs_f64() };
    if let Some(t) = f.primary_tag().or_else(|| f.first_tag()) {
        let s = |v: Option<std::borrow::Cow<str>>| v.map(|v| v.trim().to_string()).unwrap_or_default();
        (x.title, x.artist, x.album, x.genre) = (s(t.title()), s(t.artist()), s(t.album()), s(t.genre()));
        if let Some(a) = t.get_string(ItemKey::AlbumArtist).filter(|a| !a.trim().is_empty()) {
            x.artist = a.trim().into();
        }
        x.no = (t.disk().unwrap_or(0), t.track().unwrap_or(0));
    }
    Some(x)
}

fn stem(p: &Path) -> String {
    p.file_stem().and_then(|n| n.to_str()).unwrap_or("Untitled").trim().to_string()
}

/// "Audiobook", "Audio Books", "Hörbuch" and so on, in a genre or the name of a folder.
fn bookish(s: &str) -> bool {
    let s: String = s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
    ["audiobook", "hörbuch", "hörbücher", "hoerbuch", "livreaudio", "audiolivre", "audiolibro", "luisterboek", "ljudbok", "аудиокниг"].iter().any(|w| s.contains(w))
}

fn ext(p: &Path) -> String {
    p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

/// Audio files right inside a folder.
fn sounds(dir: &Path) -> Vec<PathBuf> {
    let all = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    all.filter(|p| ["mp3", "m4a", "m4b", "mp4", "ogg", "flac", "aac"].contains(&ext(p).as_str()) && p.is_file()).take(2000).collect()
}

/// Splits a name so that "part 10" comes after "part 9".
fn natural(p: &Path) -> Vec<(u64, String)> {
    let mut out = vec![(0u64, String::new())];
    for c in p.to_string_lossy().to_lowercase().chars() {
        let l = out.last_mut().unwrap();
        match c.to_digit(10) {
            Some(d) if l.1.is_empty() => l.0 = l.0.saturating_mul(10).saturating_add(d as u64),
            Some(d) => out.push((d as u64, String::new())),
            None => l.1.push(c),
        }
    }
    out
}

/// Tells whether a file or folder is an audiobook. See `book`.
pub fn is_book(path: &Path) -> bool {
    book(path).is_some()
}

/// Reads a file or folder as an audiobook, or gives nothing if it does not look like one.
///
/// A file is a book if it is an .m4b, if its genre says so, if it lies in a folder called
/// something like "Audiobooks", or if it has chapters and runs for half an hour or more.
/// A folder is one if its files' genre says so, if it or a folder above is called that, or if
/// most of its files are called "chapter" or "part" something and it runs for an hour or more.
/// Plain folders of songs, even long ones, are not.
pub fn book(path: &Path) -> Option<Book> {
    let above = |p: &Path| p.parent().is_some_and(|p| p.iter().any(|n| bookish(&n.to_string_lossy())));
    if path.is_file() {
        let e = ext(path);
        if !["m4b", "m4a", "mp4", "mp3"].contains(&e.as_str()) {
            return None;
        }
        let f = facts(path)?;
        if e != "m4b" && !bookish(&f.genre) && !above(path) && (f.secs < 1800.0 || chapters(path).len() < 2) {
            return None;
        }
        let title = [&f.album, &f.title].into_iter().find(|t| !t.is_empty()).cloned().unwrap_or(stem(path));
        let part = Part { path: path.into(), title: title.clone(), start: 0.0, secs: f.secs };
        return Some(Book { path: path.into(), title, author: f.artist, secs: f.secs, parts: vec![part] });
    }
    let name = path.file_name()?.to_string_lossy().into_owned();
    let mut files = sounds(path);
    if files.is_empty() {
        // One book over several discs.
        let discs = std::fs::read_dir(path).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_dir());
        let named = |p: &PathBuf| p.file_name().is_some_and(|n| ["cd", "disc", "disk", "part"].iter().any(|w| n.to_string_lossy().to_lowercase().strip_prefix(w).is_some_and(|r| r.contains(|c: char| c.is_ascii_digit()))));
        files = discs.filter(named).take(100).flat_map(|d| sounds(&d)).collect();
    }
    if files.len() < 2 {
        return None;
    }
    files.sort_by_cached_key(|p| natural(p));
    let numbered = |s: &str| ["chapter", "chap ", "part", "kapitel", "teil", "chapitre", "capitulo", "capítulo", "hoofdstuk"].iter().any(|w| s.to_lowercase().contains(w));
    let first = facts(&files[0])?;
    // A shelf of books, each a file of its own, is not one book.
    if bookish(&name) && files.iter().any(|f| ext(f) == "m4b") || name.to_lowercase().ends_with('s') && bookish(&name) {
        return None;
    }
    let sure = bookish(&first.genre) || bookish(&name) || above(path);
    if !sure && files.iter().filter(|f| numbered(&stem(f))).count() * 2 < files.len() && !numbered(&first.title) {
        return None;
    }
    let mut parts: Vec<_> = files.into_iter().filter_map(|p| Some((facts(&p)?, p))).collect();
    let secs: f64 = parts.iter().map(|p| p.0.secs).sum();
    let titled = parts.iter().filter(|p| numbered(&p.0.title) || numbered(&stem(&p.1))).count();
    if parts.len() < 2 || !sure && (secs < 3600.0 || titled * 2 < parts.len()) {
        return None;
    }
    // Several whole books side by side.
    if parts.iter().filter(|p| ext(&p.1) == "m4b" && p.0.secs > 3600.0 && p.0.album != parts[0].0.album).count() > 0 {
        return None;
    }
    // Numbers in the tags beat names, if every file has its own.
    let mut seen = HashSet::new();
    if parts.iter().all(|p| p.0.no.1 > 0 && seen.insert(p.0.no)) {
        parts.sort_by_key(|p| p.0.no);
    }
    let title = if first.album.is_empty() { name } else { first.album };
    let mut at = 0.0;
    let parts: Vec<Part> = parts
        .into_iter()
        .map(|(f, p)| {
            let title = if f.title.is_empty() { stem(&p) } else { f.title };
            at += f.secs;
            Part { path: p, title, start: at - f.secs, secs: f.secs }
        })
        .collect();
    Some(Book { path: path.into(), title, author: first.artist, secs, parts })
}

/// Every audiobook under a folder.
pub fn find_books(dir: &Path, stop: &Stop) -> Vec<Book> {
    fn walk(dir: &Path, depth: usize, stop: &Stop, out: &mut Vec<Book>) {
        if stop.now() || depth > 12 {
            return;
        }
        if let Some(b) = book(dir) {
            return out.push(b);
        }
        // Songs are not worth opening to look for chapters.
        let big = |p: &PathBuf| ext(p) == "m4b" || p.metadata().is_ok_and(|m| m.len() > 8 << 20) && ["m4a", "mp4", "mp3"].contains(&ext(p).as_str());
        for p in sounds(dir).into_iter().filter(big) {
            if stop.now() {
                return;
            }
            out.extend(book(&p));
        }
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                walk(&e.path(), depth + 1, stop, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, 0, stop, &mut out);
    out
}

// ---------------------------------------------------------------- remembering

fn base(e: rusqlite::Error) -> String {
    eprintln!("shows: {e}");
    "Can’t read or write the library.".into()
}

#[derive(Clone, Debug)]
pub struct Show {
    pub id: i64,
    pub feed: String,
    pub title: String,
    pub author: String,
    pub about: String,
    /// Address of its picture, or empty.
    pub cover: String,
    /// When its feed was last looked at, and what went wrong then, if anything.
    pub checked: i64,
    pub problem: String,
    pub episodes: i64,
    /// Episodes that came in since subscribing and have not been started.
    pub fresh: i64,
}

#[derive(Clone, Debug)]
pub struct Episode {
    pub id: i64,
    pub show: i64,
    pub show_title: String,
    pub title: String,
    pub about: String,
    /// Seconds since 1970, or 0.
    pub date: i64,
    /// What the feed says; often 0 and sometimes wrong.
    pub secs: f64,
    pub url: String,
    pub kind: String,
    pub size: i64,
    /// Name of the downloaded file. Use `place` to get at it.
    pub file: Option<String>,
    pub fresh: bool,
    /// Where the listener is, in seconds.
    pub at: f64,
    pub finished: bool,
    /// A second near `at` and the byte it was heard at. `place` and `position` pass it on to the stream.
    pub mark: (f64, i64),
}

impl Episode {
    /// Tells the streaming side where in the file the listener left off.
    fn remind(&self) {
        if let Some(u) = web(&self.url).filter(|_| self.mark.1 > 0) {
            hear_at(&u, self.mark.0, self.mark.1 as u64);
        }
    }
}

/// Something whose place is remembered.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Episode(i64),
    Book(PathBuf),
}

impl Item {
    fn key(&self) -> String {
        match self {
            Item::Episode(id) => format!("episode:{id}"),
            Item::Book(p) => p.to_string_lossy().into_owned(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Progress {
    pub item: Item,
    pub at: f64,
    /// Length, as last known from playing it.
    pub secs: f64,
    /// When it was last played.
    pub played: i64,
}

/// Makes the tables, if they are not there yet.
pub fn tables(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "create table if not exists shows(id integer primary key, feed text unique not null, title text, author text, about text,
             cover text, etag text default '', modified text default '', checked int default 0, problem text default '', added int);
         create table if not exists episodes(id integer primary key, show int not null, guid text not null, title text, about text,
             date int, secs real, url text, kind text, size int, file text, fresh int default 0, unique(show,guid));
         create index if not exists episodes_by_date on episodes(show,date);
         create index if not exists episodes_fresh on episodes(date) where fresh=1;
         create table if not exists progress(item text primary key, at real, secs real, finished int default 0, played int,
             mark_at real default 0, mark int default 0);",
    )
}

/// A connection of its own to the library, for refreshing on a background thread.
pub fn connect(dir: &Path) -> Res<Connection> {
    let db = Connection::open(dir.join("library.db")).map_err(base)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(base)?;
    db.execute_batch("pragma journal_mode=wal; pragma synchronous=normal; pragma cache_size=-512;").map_err(base)?;
    tables(&db).map_err(base)?;
    Ok(db)
}

/// Adds a show by the address of its feed or an Apple Podcasts link. Gives its id.
pub fn subscribe(db: &Connection, address: &str) -> Res<i64> {
    let f = look(address)?;
    if f.episodes.is_empty() {
        return Err("That feed has no episodes Deadwax can play.".into());
    }
    keep(db, &f).map(|x| x.0)
}

/// Writes a feed into the library: a new show, or what is new in a known one. Gives the id of the
/// show and how many episodes were added.
pub fn keep(db: &Connection, f: &Feed) -> Res<(i64, usize)> {
    let run = || -> rusqlite::Result<(i64, usize)> {
        let tx = db.unchecked_transaction()?;
        let old: Option<i64> = tx.query_row("select id from shows where feed=?", [&f.address], |r| r.get(0)).optional()?;
        // A feed that broke off may lack these.
        tx.execute(
            "insert into shows(feed,title,author,about,cover,etag,modified,checked,problem,added) values(?1,?2,?3,?4,?5,?6,?7,?8,'',?8)
             on conflict(feed) do update set title=?2,author=?3,about=?4,cover=case ?5 when '' then cover else ?5 end,etag=?6,modified=?7,checked=?8,problem=''",
            params![f.address, f.title, f.author, f.about, f.cover, f.etag, f.modified, now()],
        )?;
        let id: i64 = tx.query_row("select id from shows where feed=?", [&f.address], |r| r.get(0))?;
        let newest: i64 = tx.query_row("select coalesce(max(date),0) from episodes where show=?", [id], |r| r.get(0))?;
        let mut known: HashMap<String, (String, String)> = HashMap::new();
        for r in tx.prepare("select guid,url,title from episodes where show=?")?.query_map([id], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))? {
            let (guid, rest) = r?;
            known.insert(guid, rest);
        }
        let urls: HashSet<String> = known.values().map(|k| k.0.clone()).collect();
        let latest = f.episodes.iter().enumerate().max_by_key(|(i, e)| (e.date, usize::MAX - i)).map(|x| x.0);
        let mut added = 0;
        for (i, e) in f.episodes.iter().enumerate() {
            match known.get(&e.guid) {
                // Addresses do change, for instance when a show moves house.
                Some(k) if k.0 != e.url || k.1 != e.title => {
                    tx.execute("update episodes set url=?,title=?,about=?,kind=?,size=? where show=? and guid=?", params![e.url, e.title, e.about, e.kind, e.size, id, e.guid])?;
                }
                Some(_) => {}
                // The same sound under a new name is no new episode.
                None if urls.contains(&e.url) => {}
                None => {
                    // Of a new show only the latest episode is news; later, not what is dug out of the archive.
                    let fresh = if old.is_none() { Some(i) == latest } else { e.date == 0 || e.date > newest - 7 * 86400 };
                    added += tx
                        .prepare_cached("insert or ignore into episodes(show,guid,title,about,date,secs,url,kind,size,fresh) values(?,?,?,?,?,?,?,?,?,?)")?
                        .execute(params![id, e.guid, e.title, e.about, e.date, e.secs, e.url, e.kind, e.size, fresh])?;
                }
            }
        }
        if (known.len() + added) as i64 > KEPT {
            tx.execute(
                "delete from episodes where show=?1 and file is null and 'episode:'||id not in (select item from progress)
                 and id not in (select id from episodes where show=?1 order by date desc, id limit ?2)",
                params![id, KEPT],
            )?;
        }
        tx.commit()?;
        Ok((id, added))
    };
    run().map_err(base)
}

/// Removes a show with its episodes, their files and places.
pub fn unsubscribe(db: &Connection, dir: &Path, id: i64) -> Res<()> {
    let kept = || -> rusqlite::Result<Vec<i64>> { db.prepare("select id from episodes where show=? and file is not null")?.query_map([id], |r| r.get(0))?.collect() };
    for e in kept().map_err(base)? {
        // A file in use right now must not keep the show around.
        let _ = delete_download(db, dir, e);
    }
    let run = || -> rusqlite::Result<()> {
        let tx = db.unchecked_transaction()?;
        tx.execute("delete from progress where item in (select 'episode:'||id from episodes where show=?)", [id])?;
        tx.execute("delete from episodes where show=?", [id])?;
        tx.execute("delete from shows where id=?", [id])?;
        tx.commit()
    };
    run().map_err(base)
}

/// All shows, by name.
pub fn shows(db: &Connection) -> Res<Vec<Show>> {
    let run = || -> rusqlite::Result<_> {
        db.prepare(
            "select s.id,feed,s.title,author,s.about,cover,checked,problem,count(e.id),
                 coalesce(sum(e.fresh and not exists(select 1 from progress where item='episode:'||e.id)),0)
             from shows s left join episodes e on e.show=s.id group by s.id order by s.title collate nocase",
        )?
        .query_map([], |r| {
            Ok(Show {
                id: r.get(0)?,
                feed: r.get(1)?,
                title: r.get(2)?,
                author: r.get(3)?,
                about: r.get(4)?,
                cover: r.get(5)?,
                checked: r.get(6)?,
                problem: r.get(7)?,
                episodes: r.get(8)?,
                fresh: r.get(9)?,
            })
        })?
        .collect()
    };
    run().map_err(base)
}

const EPISODE: &str = "select e.id,e.show,s.title,e.title,e.about,e.date,e.secs,e.url,e.kind,e.size,e.file,e.fresh,
     coalesce(p.at,0),coalesce(p.finished,0),coalesce(p.secs,0),coalesce(p.mark_at,0),coalesce(p.mark,0)
     from episodes e join shows s on s.id=e.show left join progress p on p.item='episode:'||e.id ";

fn read_episode(r: &Row) -> rusqlite::Result<Episode> {
    let real: f64 = r.get(14)?;
    Ok(Episode {
        id: r.get(0)?,
        show: r.get(1)?,
        show_title: r.get(2)?,
        title: r.get(3)?,
        about: r.get(4)?,
        date: r.get(5)?,
        secs: if real > 0.0 { real } else { r.get(6)? },
        url: r.get(7)?,
        kind: r.get(8)?,
        size: r.get(9)?,
        file: r.get(10)?,
        fresh: r.get(11)?,
        at: r.get(12)?,
        finished: r.get(13)?,
        mark: (r.get(15)?, r.get(16)?),
    })
}

/// A show's episodes, newest first: `many` of them, after skipping `from`.
pub fn episodes(db: &Connection, show: i64, from: usize, many: usize) -> Res<Vec<Episode>> {
    let run = || -> rusqlite::Result<_> {
        db.prepare_cached(&format!("{EPISODE} where e.show=? order by e.date desc, e.id limit ? offset ?"))?.query_map(params![show, many as i64, from as i64], read_episode)?.collect()
    };
    run().map_err(base)
}

pub fn episode(db: &Connection, id: i64) -> Res<Option<Episode>> {
    db.query_row(&format!("{EPISODE} where e.id=?"), [id], read_episode).optional().map_err(base)
}

/// Episodes of all shows that are new and not started, newest first.
pub fn new_episodes(db: &Connection, many: usize) -> Res<Vec<Episode>> {
    let run = || -> rusqlite::Result<_> {
        db.prepare_cached(&format!("{EPISODE} where e.fresh=1 and p.item is null order by e.date desc, e.id limit ?"))?.query_map([many as i64], read_episode)?.collect()
    };
    run().map_err(base)
}

/// Takes an episode off the list of new ones without playing it.
pub fn seen(db: &Connection, id: i64) -> Res<()> {
    db.execute("update episodes set fresh=0 where id=?", [id]).map(|_| ()).map_err(base)
}

/// Looks for new episodes of one show. Gives how many there are.
pub fn refresh(db: &Connection, id: i64) -> Res<usize> {
    let get = |r: &Row| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?));
    let (feed, etag, modified) = db.query_row("select feed,etag,modified from shows where id=?", [id], get).map_err(base)?;
    let r = fetch(&feed, &etag, &modified);
    // It may have been unsubscribed while this was on its way.
    let there = db.query_row("select 1 from shows where id=?", [id], |_| Ok(())).optional().map_err(base)?.is_some();
    match r {
        _ if !there => Ok(0),
        Ok(Some(f)) => keep(db, &f).map(|x| x.1),
        r => {
            let problem = r.as_ref().err().cloned().unwrap_or_default();
            db.execute("update shows set checked=?,problem=? where id=?", params![now(), problem, id]).map_err(base)?;
            r.map(|_| 0)
        }
    }
}

/// Looks for new episodes of every show not looked at for `rest` seconds, one after the other.
/// What goes wrong is noted with the show. Gives how many new episodes there are in all.
pub fn refresh_all(db: &Connection, rest: i64, stop: &Stop) -> Res<usize> {
    let due = || -> rusqlite::Result<Vec<i64>> { db.prepare("select id from shows where checked<=? order by checked")?.query_map([now() - rest], |r| r.get(0))?.collect() };
    let mut n = 0;
    for id in due().map_err(base)? {
        if stop.now() {
            break;
        }
        n += refresh(db, id).unwrap_or(0);
    }
    Ok(n)
}

/// Remembers the place in an episode or book. Within the last bit it counts as finished.
pub fn save_position(db: &Connection, item: &Item, at: f64, secs: f64) -> Res<()> {
    let (at, secs) = (if at.is_finite() { at.max(0.0) } else { 0.0 }, if secs.is_finite() { secs.max(0.0) } else { 0.0 });
    let done = secs > 0.0 && at >= secs - (secs * 0.02).min(30.0);
    let url = |id: &i64| db.prepare_cached("select url from episodes where id=?").ok()?.query_row([id], |r| r.get::<_, String>(0)).ok();
    let mark = match item {
        Item::Episode(id) if !done => url(id).and_then(|u| heard(&web(&u)?, at)).unwrap_or_default(),
        _ => (0.0, 0),
    };
    db.prepare_cached(
        "insert into progress(item,at,secs,finished,played,mark_at,mark) values(?1,?2,?3,?4,?5,?6,?7)
         on conflict(item) do update set at=?2,secs=case when ?3>0 then ?3 else secs end,finished=?4,played=?5,mark_at=?6,mark=?7",
    )
    .and_then(|mut q| q.execute(params![item.key(), if done { 0.0 } else { at }, secs, done, now(), mark.0, mark.1 as i64]))
    .map(|_| ())
    .map_err(base)
}

/// Marks something finished, or not started after all.
pub fn mark_finished(db: &Connection, item: &Item, done: bool) -> Res<()> {
    let r = if done {
        db.execute("insert into progress(item,at,secs,finished,played) values(?1,0,0,1,?2) on conflict(item) do update set at=0,finished=1,played=?2", params![item.key(), now()])
    } else {
        db.execute("delete from progress where item=?", [item.key()])
    };
    r.map(|_| ()).map_err(base)
}

/// Where to go on in something, in seconds, and whether it was finished.
pub fn position(db: &Connection, item: &Item) -> Res<(f64, bool)> {
    if let Item::Episode(id) = item {
        let e = episode(db, *id)?;
        return Ok(e.map_or((0.0, false), |e| {
            e.remind();
            (e.at, e.finished)
        }));
    }
    let r = db.query_row("select at,finished from progress where item=?", [item.key()], |r| Ok((r.get(0)?, r.get(1)?))).optional();
    r.map(|r| r.unwrap_or((0.0, false))).map_err(base)
}

/// Everything started and not finished, most recently played first.
pub fn in_progress(db: &Connection, many: usize) -> Res<Vec<Progress>> {
    let run = || -> rusqlite::Result<_> {
        db.prepare_cached("select item,at,secs,played from progress where finished=0 and at>0 order by played desc, rowid desc limit ?")?
            .query_map([many as i64], |r| {
                let key: String = r.get(0)?;
                let item = key.strip_prefix("episode:").and_then(|n| n.parse().ok()).map_or_else(|| Item::Book(key.clone().into()), Item::Episode);
                Ok(Progress { item, at: r.get(1)?, secs: r.get(2)?, played: r.get(3)? })
            })?
            .collect()
    };
    run().map_err(base)
}

#[cfg(test)]
#[path = "shows/tests.rs"]
mod tests;
