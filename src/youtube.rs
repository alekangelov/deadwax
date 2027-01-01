//! Sound from YouTube, without a browser: search, find where the sound of a video lives, and
//! stream it piece by piece. YouTube scrambles two values in every address; its own player code
//! unscrambles them, inside a tiny JavaScript engine that has no access to anything and is gone
//! again a moment later. The scripts in `yt/` that pick those two functions out are yt-dlp's.
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::{
        Arc, Condvar, LazyLock, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{RecvTimeoutError, channel},
    },
    time::{Duration, Instant},
};

const TV: &str = "Mozilla/5.0 (SMART-TV; Linux; Tizen 2.4.0) AppleWebKit/538.1 (KHTML, like Gecko) Version/2.4.0 TV Safari/538.1";
const TV_VERSION: &str = "5.20260707";
const WEB_VERSION: &str = "2.20260101.00.00";
const LIB: &str = include_str!("yt/yt.solver.lib.min.js");
const CORE: &str = include_str!("yt/yt.solver.core.min.js");
/// Bytes per request, and how much to hold ahead of the listener (about a minute and a half).
const PIECE: u64 = 256 << 10;
const AHEAD: usize = 1536 << 10;

pub type Res<T> = Result<T, String>;

#[derive(Clone, Debug, Default)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub secs: f64,
}

/// Where the sound of one video lives. Good for a few hours.
#[derive(Clone)]
struct Links {
    url: String,
    size: u64,
    init: u64,
    index: (u64, u64),
    /// YouTube serves nothing until its advert could have been skipped.
    ready: Instant,
    until: Instant,
    video: Video,
}

#[derive(Default)]
struct Session {
    visitor: String,
    player: String,
    since: Option<Instant>,
}

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).http_status_as_error(false).build().into()
});
static KNOWN: Mutex<Vec<Links>> = Mutex::new(Vec::new());
static WORK: Mutex<Session> = Mutex::new(Session { visitor: String::new(), player: String::new(), since: None });

/// Turns true once the listener has asked for something else.
#[derive(Clone, Default)]
pub struct Stop {
    pub asked: Arc<AtomicU64>,
    pub turn: u64,
}

impl Stop {
    pub fn now(&self) -> bool {
        self.asked.load(Relaxed) != self.turn
    }
}

fn offline(e: impl std::fmt::Display) -> String {
    eprintln!("youtube: {e}");
    "Can’t reach YouTube. Check your connection.".into()
}

fn get(url: &str, agent: &str) -> Res<Vec<u8>> {
    let mut r = AGENT.get(url).header("User-Agent", agent).header("Accept-Language", "en").call().map_err(offline)?;
    if r.status() != 200 {
        return Err(format!("YouTube answered {}.", r.status().as_u16()));
    }
    r.body_mut().with_config().limit(24 << 20).read_to_vec().map_err(offline)
}

fn post(what: &str, agent: &str, client: (&str, &str), visitor: &str, body: Value) -> Res<Value> {
    let mut q = AGENT
        .post(format!("https://www.youtube.com/youtubei/v1/{what}?prettyPrint=false"))
        .header("User-Agent", agent)
        .header("Content-Type", "application/json")
        .header("Origin", "https://www.youtube.com")
        .header("X-Youtube-Client-Name", client.0)
        .header("X-Youtube-Client-Version", client.1);
    if !visitor.is_empty() {
        q = q.header("X-Goog-Visitor-Id", visitor);
    }
    let mut r = q.send(body.to_string()).map_err(offline)?;
    let b = r.body_mut().with_config().limit(24 << 20).read_to_vec().map_err(offline)?;
    serde_json::from_slice(&b).map_err(|_| format!("YouTube answered {}.", r.status().as_u16()))
}

/// Everything called `name`, at any depth.
fn dig<'a>(v: &'a Value, name: &str, out: &mut Vec<&'a Value>) {
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                if k == name { out.push(v) } else { dig(v, name, out) }
            }
        }
        Value::Array(a) => a.iter().for_each(|v| dig(v, name, out)),
        _ => {}
    }
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}

fn between<'a>(s: &'a str, a: &str, b: &str) -> Option<&'a str> {
    let s = &s[s.find(a)? + a.len()..];
    Some(&s[..s.find(b)?])
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
        out.push(hex.unwrap_or(b[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn escape(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn param(query: &str, name: &str) -> Option<String> {
    query.split(['?', '&']).find_map(|p| p.strip_prefix(name)?.strip_prefix('=')).map(unescape)
}

/// The video behind a song's path, if it lives on YouTube.
pub fn of(path: &std::path::Path) -> Option<&str> {
    path.to_str()?.strip_prefix("youtube:")
}

/// The video a pasted link points at.
pub fn link(s: &str) -> Option<String> {
    let s = s.trim();
    let rest = s.strip_prefix("https://").or(s.strip_prefix("http://")).unwrap_or(s);
    let (host, path) = rest.split_once('/')?;
    let host = host.to_lowercase();
    let id = if host == "youtu.be" {
        path.split(['?', '&', '/', '#']).next()?.to_string()
    } else if host == "youtube.com" || host.ends_with(".youtube.com") {
        let mut parts = path.split(['?', '/', '&', '#']);
        match parts.next()? {
            "live" | "shorts" | "embed" => parts.next()?.to_string(),
            _ => param(path.split('#').next()?, "v")?,
        }
    } else {
        return None;
    };
    (id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')).then_some(id)
}

pub fn search(q: &str) -> Res<Vec<Video>> {
    let client = json!({"client": {"clientName": "WEB", "clientVersion": WEB_VERSION, "hl": "en"}});
    let v = post("search", "Mozilla/5.0", ("1", WEB_VERSION), "", json!({"context": client, "query": q}))?;
    let mut found = Vec::new();
    dig(&v, "videoRenderer", &mut found);
    let text = |v: &Value| v["runs"].as_array().map(|r| r.iter().filter_map(|r| r["text"].as_str()).collect::<String>()).unwrap_or_default();
    Ok(found
        .iter()
        .filter_map(|v| {
            // Live streams have no length.
            let secs = v["lengthText"]["simpleText"].as_str()?.split(':').try_fold(0.0, |n, p| Some(n * 60.0 + p.parse::<f64>().ok()?))?;
            Some(Video { id: v["videoId"].as_str()?.into(), title: text(&v["title"]), artist: text(&v["ownerText"]), secs })
        })
        .collect())
}

/// The widest picture there is, without black bars.
pub fn cover(id: &str) -> Option<Vec<u8>> {
    ["maxresdefault", "hq720", "mqdefault"].iter().find_map(|n| get(&format!("https://i.ytimg.com/vi/{id}/{n}.jpg"), "Mozilla/5.0").ok())
}

/// A small picture for the list of results.
pub fn small(id: &str) -> Option<Vec<u8>> {
    get(&format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"), "Mozilla/5.0").ok()
}

/// Title, channel and length. Also gets the sound ready.
pub fn about(id: &str) -> Res<Video> {
    let mut v = links(id)?.video;
    // The television player leaves the names out; the link preview has them.
    let b = get(&format!("https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{id}"), "Mozilla/5.0");
    if let Some(o) = b.ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        for (to, k) in [(&mut v.title, "title"), (&mut v.artist, "author_name")] {
            if let Some(s) = o[k].as_str() {
                *to = s.into();
            }
        }
    }
    Ok(v)
}

/// Reads YouTube's player ahead of time. Slow only when they have changed it.
pub fn prepare() {
    std::thread::spawn(|| {
        let mut s = WORK.lock().unwrap_or_else(|e| e.into_inner());
        if session(&mut s).and_then(|_| player(&s.player)).is_err() {
            s.since = None;
        }
    });
}

/// Gets a video ready in the background, so it starts without the wait.
pub fn warm(id: &str) {
    let id = id.to_string();
    std::thread::spawn(move || {
        let _ = links(&id);
    });
}

fn shelf() -> PathBuf {
    crate::library::place().0.join("yt")
}

/// YouTube's player code boiled down to the two functions, and its time stamp. Kept on disk,
/// since boiling takes a while and is only needed when YouTube changes its player.
fn player(id: &str) -> Res<(String, String)> {
    let file = shelf().join(format!("{id}.js"));
    let split = |s: String| s.split_once('\n').map(|(a, b)| (a.to_string(), b.to_string()));
    if let Some(p) = std::fs::read_to_string(&file).ok().and_then(split) {
        return Ok(p);
    }
    let code = ["player_es6_tcl", "player_ias_tcl", "player_ias"]
        .iter()
        .find_map(|v| get(&format!("https://www.youtube.com/s/player/{id}/{v}.vflset/en_US/base.js"), TV).ok())
        .ok_or("Can’t load YouTube’s player.")?;
    let code = String::from_utf8_lossy(&code).into_owned();
    let stamp = ["signatureTimestamp:", "sts:"]
        .iter()
        .find_map(|k| {
            code.match_indices(k).find_map(|(i, _)| {
                let n: String = code[i + k.len()..].chars().take_while(|c| c.is_ascii_digit()).collect();
                (5..=8).contains(&n.len()).then_some(n)
            })
        })
        .ok_or("YouTube changed its player.")?;
    let out = run(json!({"type": "player", "player": code, "requests": [], "output_preprocessed": true}))?;
    let small = out["preprocessed_player"].as_str().ok_or("YouTube changed its player.")?.to_string();
    let _ = std::fs::remove_dir_all(shelf());
    let _ = std::fs::create_dir_all(shelf());
    let _ = std::fs::write(&file, format!("{stamp}\n{small}"));
    Ok((stamp, small))
}

/// Runs the scripts on `input` in an engine of their own: no files, no network, capped memory and time.
fn run(input: Value) -> Res<Value> {
    let work = move || -> Res<Value> {
        let bad = |e: rquickjs::Error| format!("script: {e}");
        let rt = rquickjs::Runtime::new().map_err(bad)?;
        rt.set_memory_limit(1 << 30);
        rt.set_max_stack_size(24 << 20);
        let end = Instant::now() + Duration::from_secs(40);
        rt.set_interrupt_handler(Some(Box::new(move || Instant::now() > end)));
        let cx = rquickjs::Context::full(&rt).map_err(bad)?;
        cx.with(|c| {
            let go = || -> rquickjs::Result<String> {
                let eval = |s: &str| {
                    let mut o = rquickjs::context::EvalOptions::default();
                    o.strict = false;
                    c.eval_with_options::<rquickjs::Value, _>(s, o)
                };
                eval(LIB)?;
                eval("var require = n => lib.lib[n];
                    var structuredClone = v => Array.isArray(v) ? v.map(structuredClone)
                        : v && typeof v === 'object' && !(v instanceof RegExp)
                        ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, structuredClone(x)])) : v;")?;
                eval(CORE)?;
                c.globals().set("_in", input.to_string())?;
                eval("JSON.stringify((jsc.default || jsc)(JSON.parse(_in)))")?.get()
            };
            let s = go().map_err(|e| format!("script: {e} {:?}", c.catch().as_exception().map(|x| x.to_string())))?;
            serde_json::from_str(&s).map_err(|e| e.to_string())
        })
    };
    std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(work)
        .map_err(|e| e.to_string())?
        .join()
        .unwrap_or_else(|_| Err("script stopped".into()))
        .map_err(|e| {
            eprintln!("youtube: {e}");
            "YouTube changed something, and Deadwax needs an update to keep up.".into()
        })
}

fn known(id: &str) -> Option<Links> {
    let mut k = KNOWN.lock().unwrap();
    k.retain(|l| l.until > Instant::now());
    k.iter().find(|l| l.video.id == id).cloned()
}

fn forget(id: &str) {
    KNOWN.lock().unwrap().retain(|l| l.video.id != id);
}

fn links(id: &str) -> Res<Links> {
    if let Some(l) = known(id) {
        return Ok(l);
    }
    let mut s = WORK.lock().unwrap_or_else(|e| e.into_inner());
    // Someone else may have found it while this waited.
    if let Some(l) = known(id) {
        return Ok(l);
    }
    let l = find(&mut s, id).inspect_err(|_| s.since = None)?;
    let mut k = KNOWN.lock().unwrap();
    k.push(l.clone());
    if k.len() > 24 {
        k.remove(0);
    }
    Ok(l)
}

fn session(s: &mut Session) -> Res<()> {
    if s.since.is_none_or(|t| t.elapsed() > Duration::from_secs(3 * 3600)) {
        let page = String::from_utf8_lossy(&get("https://www.youtube.com/tv", TV)?).replace("\\/", "/");
        let visitor = between(&page, "\"visitorData\":\"", "\"").or(between(&page, "\"VISITOR_DATA\":\"", "\"")).unwrap_or_default();
        s.visitor = visitor.replace("\\u003d", "=");
        // The page names the television player; the ordinary one has the same number.
        let pick = |p: &str| between(p, "/s/player/", "/").filter(|v| v.len() == 8).map(String::from);
        s.player = match pick(&String::from_utf8_lossy(&get("https://www.youtube.com/iframe_api", TV)?).replace("\\/", "/")) {
            Some(p) => p,
            None => pick(&page).ok_or("YouTube changed its player.")?,
        };
        s.since = Some(Instant::now());
    }
    Ok(())
}

fn find(s: &mut Session, id: &str) -> Res<Links> {
    session(s)?;
    let (stamp, code) = player(&s.player)?;
    let client = json!({"clientName": "TVHTML5", "clientVersion": TV_VERSION, "deviceMake": "Samsung", "deviceModel": "UKS9800",
        "userAgent": TV, "osName": "Tizen", "osVersion": "2.4.0", "hl": "en", "visitorData": s.visitor});
    let asked = Instant::now();
    let v = post("player", TV, ("7", TV_VERSION), &s.visitor, json!({
        "context": {"client": client}, "videoId": id, "contentCheckOk": true, "racyCheckOk": true,
        "playbackContext": {"contentPlaybackContext": {"html5Preference": "HTML5_PREF_WANTS", "signatureTimestamp": stamp.parse::<u64>().unwrap_or(0)}},
    }))?;
    let state = &v["playabilityStatus"];
    if state["status"] != "OK" {
        let why = state["reason"].as_str().unwrap_or("It isn’t available.");
        return Err(format!("YouTube won’t play that one: {why}"));
    }
    let about = &v["videoDetails"];
    if about["isLive"] == true {
        return Err("Live streams don’t work yet, only finished videos.".into());
    }
    let none = Vec::new();
    let all = v["streamingData"]["adaptiveFormats"].as_array().unwrap_or(&none);
    let ours = |f: &&Value| f["mimeType"].as_str().is_some_and(|m| m.starts_with("audio/mp4") && m.contains("mp4a.40.2")) && f["indexRange"].is_object();
    // Dubbed videos carry one of these per language.
    let f = all
        .iter()
        .filter(ours)
        .max_by_key(|f| (f["audioTrack"].is_null() || f["audioTrack"]["audioIsDefault"] == true, f["bitrate"].as_u64()))
        .ok_or("YouTube sent no sound Deadwax can play for that one.")?;

    let mut asks = Vec::new();
    let (mut url, sig) = match f["url"].as_str() {
        Some(u) => (u.to_string(), None),
        None => {
            let c = f["signatureCipher"].as_str().ok_or("YouTube sent no address for the sound.")?;
            let (u, s) = (param(c, "url").unwrap_or_default(), param(c, "s").unwrap_or_default());
            asks.push(json!({"type": "sig", "challenges": [s]}));
            (u, Some((param(c, "sp").unwrap_or("signature".into()), s)))
        }
    };
    let n = param(&url, "n");
    if let Some(n) = &n {
        asks.push(json!({"type": "n", "challenges": [n]}));
    }
    if !asks.is_empty() {
        let out = run(json!({"type": "preprocessed", "preprocessed_player": code, "requests": asks}))?;
        let answer = |key: &str| out["responses"].as_array()?.iter().find_map(|r| r["data"][key].as_str()).map(String::from);
        let lost = "YouTube changed something, and Deadwax needs an update to keep up.";
        if let Some(n) = n {
            url = url.replacen(&format!("n={}", escape(&n)), &format!("n={}", escape(&answer(&n).ok_or(lost)?)), 1);
        }
        if let Some((name, s)) = sig {
            url = format!("{url}&{name}={}", escape(&answer(&s).ok_or(lost)?));
        }
    }
    // Only ever fetch sound from where YouTube keeps it.
    if !between(&url, "https://", "/").is_some_and(|h| h.ends_with(".googlevideo.com")) {
        return Err("YouTube sent an odd address for the sound.".into());
    }

    let at = |k: &str, e: &str| number(&f[k][e]).map(|n| n as u64);
    let life = param(&url, "expire").and_then(|e| e.parse::<u64>().ok()).zip(std::time::UNIX_EPOCH.elapsed().ok()).map_or(3600, |(e, n)| e.saturating_sub(n.as_secs()));
    Ok(Links {
        size: number(&f["contentLength"]).ok_or("YouTube sent no length for the sound.")? as u64,
        init: at("initRange", "end").ok_or("YouTube sent no start for the sound.")?,
        index: at("indexRange", "start").zip(at("indexRange", "end")).ok_or("YouTube sent no index for the sound.")?,
        ready: asked + Duration::from_secs_f64(advert(&v)),
        until: Instant::now() + Duration::from_secs(life.saturating_sub(300)),
        video: Video {
            id: id.into(),
            title: about["title"].as_str().unwrap_or("YouTube").into(),
            artist: about["author"].as_str().unwrap_or("YouTube").into(),
            secs: number(&about["lengthSeconds"]).unwrap_or(0.0),
        },
        url,
    })
}

/// Seconds until the advert before the video could be skipped.
fn advert(v: &Value) -> f64 {
    let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
    let mut before = list("adPlacements");
    before.retain(|p| p["adPlacementRenderer"]["config"]["adPlacementConfig"]["kind"] == "AD_PLACEMENT_KIND_START");
    let mut slots = list("adSlots");
    slots.retain(|p| p["adSlotRenderer"]["adSlotMetadata"]["triggerEvent"] == "SLOT_TRIGGER_EVENT_BEFORE_CONTENT");
    before.append(&mut slots);
    let before = Value::Array(before);
    let mut ads = Vec::new();
    dig(&before, "instreamVideoAdRenderer", &mut ads);
    let long = |a: &&Value| {
        let skip = number(&a["skipOffsetMilliseconds"]).map(|m| m / 1000.0);
        skip.or_else(|| param(a["playerVars"].as_str()?, "length_seconds")?.parse().ok()).unwrap_or(0.0)
    };
    let secs: f64 = ads.iter().map(long).sum();
    if secs > 0.0 { secs.min(120.0) + 1.0 } else { 0.0 }
}

/// Pieces of the file: (first byte, seconds in), from the index at its front.
fn pieces(b: &[u8], after: u64) -> Option<Vec<(u64, f64)>> {
    let u32_at = |i: usize| b.get(i..i + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
    let u64_at = |i: usize| b.get(i..i + 8).map(|b| u64::from_be_bytes(b.try_into().unwrap()));
    if b.get(4..8)? != b"sidx" {
        return None;
    }
    let scale = u32_at(16)?.max(1) as f64;
    let (first, mut i) = if b[8] == 0 { (u32_at(24)? as u64, 28) } else { (u64_at(28)?, 36) };
    let n = u32_at(i)? & 0xffff;
    i += 4;
    let (mut at, mut t, mut out) = (after + first, 0u64, Vec::new());
    for _ in 0..n {
        out.push((at, t as f64 / scale));
        at += (u32_at(i)? & 0x7fff_ffff) as u64;
        t += u32_at(i + 4)? as u64;
        i += 12;
    }
    (!out.is_empty()).then_some(out)
}

fn piece(url: &str, from: u64, to: u64) -> Result<Vec<u8>, Option<u16>> {
    let r = AGENT.get(url).header("User-Agent", TV).header("Range", format!("bytes={from}-{to}")).call();
    let mut r = r.map_err(|e| {
        eprintln!("youtube: {e}");
        None
    })?;
    if r.status() != 206 {
        return Err(Some(r.status().as_u16()));
    }
    r.body_mut().with_config().limit(to - from + 1).read_to_vec().ok().filter(|b| b.len() as u64 == to - from + 1).ok_or(None)
}

#[derive(Default)]
struct Pipe {
    parts: VecDeque<Vec<u8>>,
    held: usize,
    done: bool,
    closed: bool,
    trouble: Option<String>,
}

type Shared = Arc<(Mutex<Pipe>, Condvar)>;

/// The sound of one video from some point on, as one endless-looking file.
pub struct Web {
    pipe: Shared,
    pos: usize,
    stop: Stop,
}

/// Tells why a stream ended early, if it did.
#[derive(Clone)]
pub struct Health(Shared);

impl Health {
    pub fn trouble(&self) -> Option<String> {
        self.0.0.lock().unwrap().trouble.clone()
    }
}

/// Opens a video `at` seconds in. Gives the stream and how many seconds to skip in it.
pub fn open(id: &str, at: f64, stop: Stop) -> Res<(Web, Health, f64)> {
    let (tx, rx) = channel();
    let (name, halt) = (id.to_string(), stop.clone());
    std::thread::spawn(move || {
        let _ = tx.send(begin(&name, at, &halt));
    });
    // The work goes on by itself; this only waits as long as anyone cares.
    let (l, head, from, skip) = loop {
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(r) => break r?,
            Err(RecvTimeoutError::Timeout) if !stop.now() => {}
            Err(_) => return Err("stopped".into()),
        }
    };
    let pipe = Shared::default();
    pipe.0.lock().unwrap().parts.push_back(head);
    let p = pipe.clone();
    std::thread::spawn(move || pump(l, from, &p));
    Ok((Web { pipe: pipe.clone(), pos: 0, stop }, Health(pipe), skip))
}

fn rest(l: &Links, stop: impl Fn() -> bool) {
    while Instant::now() < l.ready && !stop() {
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn begin(id: &str, at: f64, stop: &Stop) -> Res<(Links, Vec<u8>, u64, f64)> {
    for go in 0.. {
        let l = links(id)?;
        rest(&l, || stop.now());
        if stop.now() {
            break;
        }
        match piece(&l.url, 0, l.index.1) {
            Ok(mut b) => {
                let list = b.get(l.index.0 as usize..).and_then(|b| pieces(b, l.index.1 + 1)).ok_or("YouTube sent a broken index for the sound.")?;
                let (from, t) = *list.iter().rev().find(|p| p.1 <= at).unwrap_or(&list[0]);
                b.truncate(l.init as usize + 1);
                return Ok((l, b, from, (at - t).max(0.0)));
            }
            Err(e) if go == 1 => return Err(e.map_or_else(|| offline("no sound"), |c| format!("YouTube refused the sound ({c})."))),
            Err(Some(_)) => forget(id),
            Err(None) => std::thread::sleep(Duration::from_millis(400)),
        }
    }
    Err("stopped".into())
}

/// Keeps the pipe topped up until the end of the file or until nobody listens.
fn pump(mut l: Links, mut at: u64, pipe: &Shared) {
    let (lock, bell) = &**pipe;
    let closed = || lock.lock().unwrap().closed;
    let mut fails = 0;
    while at < l.size {
        {
            let mut p = lock.lock().unwrap();
            while p.held > AHEAD && !p.closed {
                p = bell.wait(p).unwrap();
            }
            if p.closed {
                return;
            }
        }
        let to = (at + PIECE).min(l.size) - 1;
        match piece(&l.url, at, to) {
            Ok(b) => {
                fails = 0;
                at = to + 1;
                let mut p = lock.lock().unwrap();
                p.held += b.len();
                p.parts.push_back(b);
                bell.notify_all();
            }
            Err(why) => {
                fails += 1;
                if fails > 6 {
                    let mut p = lock.lock().unwrap();
                    p.trouble = Some(why.map_or("The connection to YouTube dropped.".into(), |c| format!("YouTube stopped sending the sound ({c}).")));
                    break;
                }
                std::thread::sleep(Duration::from_millis(300 * fails));
                // Addresses run out after a few hours, for instance over a long pause.
                if why.is_some() && !closed() {
                    forget(&l.video.id);
                    if let Ok(new) = links(&l.video.id) {
                        if new.size == l.size {
                            l = new;
                            rest(&l, closed);
                        }
                    }
                }
            }
        }
    }
    lock.lock().unwrap().done = true;
    bell.notify_all();
}

impl Read for Web {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let (lock, bell) = &*self.pipe;
        let mut p = lock.lock().unwrap();
        loop {
            if let Some(b) = p.parts.front() {
                let n = out.len().min(b.len() - self.pos);
                out[..n].copy_from_slice(&b[self.pos..self.pos + n]);
                self.pos += n;
                if self.pos == b.len() {
                    p.held = p.held.saturating_sub(b.len());
                    p.parts.pop_front();
                    self.pos = 0;
                    bell.notify_all();
                }
                return Ok(n);
            }
            if p.done {
                return Ok(0);
            }
            if self.stop.now() {
                return Err(io::Error::other("stopped"));
            }
            p = bell.wait_timeout(p, Duration::from_millis(40)).unwrap().0;
        }
    }
}

impl Seek for Web {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl symphonia::core::io::MediaSource for Web {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        self.pipe.0.lock().unwrap().closed = true;
        self.pipe.1.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_recognised() {
        for s in [
            "https://www.youtube.com/watch?v=LhMyAYil3N8",
            "https://www.youtube.com/watch?list=PL1&v=LhMyAYil3N8&t=40s",
            "youtu.be/LhMyAYil3N8?si=abc",
            "https://m.youtube.com/shorts/LhMyAYil3N8",
            " https://music.youtube.com/watch?v=LhMyAYil3N8#x ",
        ] {
            assert_eq!(link(s).as_deref(), Some("LhMyAYil3N8"), "{s}");
        }
        for s in ["deep focus", "https://youtube.com.evil.test/watch?v=LhMyAYil3N8", "https://www.youtube.com/watch?v=../../x", "youtube.com/@name"] {
            assert_eq!(link(s), None, "{s}");
        }
    }

    #[test]
    fn index_gives_pieces() {
        let mut b = vec![0, 0, 0, 56];
        b.extend(b"sidx");
        for n in [0u32, 1, 1000, 0, 0, 2, 500, 10000, 0, 700, 9000, 0] {
            b.extend(n.to_be_bytes());
        }
        assert_eq!(pieces(&b, 100), Some(vec![(100, 0.0), (600, 10.0)]));
    }

    /// Needs the internet: set RSIFY_TEST_YOUTUBE to a video id.
    #[test]
    fn whole_video_is_reachable() {
        let Ok(id) = std::env::var("RSIFY_TEST_YOUTUBE") else { return };
        let t = Instant::now();
        let l = links(&id).unwrap();
        println!("{} by {}, {} s, {} bytes: found in {:?}, wait {:?}", l.video.title, l.video.artist, l.video.secs, l.size, t.elapsed(), l.ready.saturating_duration_since(Instant::now()));
        forget(&id);
        let t = Instant::now();
        let l = links(&id).unwrap();
        println!("again in {:?}", t.elapsed());
        rest(&l, || false);
        for part in [0.0, 0.1, 0.5, 0.98] {
            let from = (l.size as f64 * part) as u64;
            let t = Instant::now();
            assert_eq!(piece(&l.url, from, from + 65535).map(|b| b.len()), Ok(65536), "at {part}");
            println!("{part}: {:?}", t.elapsed());
        }
    }
}
