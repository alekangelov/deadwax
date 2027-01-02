//! Spotify, the official way: its Web API for the catalogue and the listener's library, and
//! Spotify Soloist, Spotify's own player without a window, for the sound. The listener brings
//! their own app from Spotify's developer page. What is written to disk: the sign-in, which only this
//! Windows user can read, and the front page as it last was with its covers, until disconnecting.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

pub type Res<T> = Result<T, String>;

/// What has to be entered on Spotify's page. The port may differ when signing in; the path may not.
/// The address listeners register with Spotify. Those who did before the app was renamed keep theirs.
pub fn back_to(port: u16) -> String {
    format!("http://127.0.0.1:{port}/{}", if crate::library::place().1 { "rsify" } else { "deadwax" })
}
pub const DASHBOARD: &str = "https://developer.spotify.com/dashboard/create";
pub const KEY_PAGE: &str = "https://developer.spotify.com/dashboard/soloist";
pub const PLAYER_PAGE: &str = "https://developer.spotify.com/personal/documentation/soloist/reference/downloads-and-updates";
/// The name this computer goes by in Spotify's list of devices.
pub const DEVICE: &str = "Deadwax";
const SCOPES: &str = "user-library-read user-library-modify user-follow-read playlist-read-private user-read-playback-state user-modify-playback-state";

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).http_status_as_error(false).build().into()
});

/// Where Spotify is. Tests put a pretend one here.
fn home(which: &str) -> String {
    #[cfg(any(test, feature = "drive"))]
    if let Ok(h) = std::env::var("RSIFY_TEST_SPOTIFY") {
        return format!("{h}/{which}");
    }
    match which {
        "api" => "https://api.spotify.com/v1".into(),
        _ => "https://accounts.spotify.com".into(),
    }
}

// ---- Signing in ----

#[derive(Clone, Debug, PartialEq)]
pub struct Login {
    pub client: String,
    pub refresh: String,
    access: String,
    until: u64,
}

fn now() -> u64 {
    std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs())
}

impl Login {
    pub fn read(s: &str) -> Option<Login> {
        let (client, refresh) = s.split_once('\n')?;
        Some(Login { client: client.into(), refresh: refresh.into(), access: String::new(), until: 0 })
    }
    pub fn text(&self) -> String {
        format!("{}\n{}", self.client, self.refresh)
    }
}

static LOGIN: Mutex<Option<Login>> = Mutex::new(None);

pub fn set_login(l: Option<Login>) {
    *LOGIN.lock().unwrap() = l;
}
pub fn login() -> Option<Login> {
    LOGIN.lock().unwrap().clone()
}

fn escape(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn base64url(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = c.iter().fold(0u32, |n, b| n << 8 | *b as u32) << (8 * (3 - c.len()));
        (0..=c.len()).for_each(|i| out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char));
    }
    out
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    getrandom::fill(&mut b).expect("Windows has random numbers");
    b
}

fn tokens(form: &[(&str, &str)]) -> Res<Value> {
    let mut r = AGENT.post(format!("{}/api/token", home("accounts"))).send_form(form.iter().copied()).map_err(|_| "Can’t reach Spotify.".to_string())?;
    let status = r.status().as_u16();
    let v: Value = r.body_mut().read_to_string().ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    match (status, v["error"].as_str()) {
        (200, _) => Ok(v),
        (_, Some("invalid_grant")) => Err("Spotify wants you to sign in again.".into()),
        (_, Some("invalid_client")) => Err("Spotify doesn’t know that Client ID.".into()),
        _ => Err("Spotify didn’t let Deadwax in. Try again in a moment.".into()),
    }
}

/// Opens Spotify's own sign-in page in the browser with `open`, and waits for it to come back.
pub fn sign_in(client: &str, open: impl Fn(&str), stop: &AtomicBool) -> Res<Login> {
    let ear = TcpListener::bind("127.0.0.1:8898").or_else(|_| TcpListener::bind("127.0.0.1:0")).map_err(|e| e.to_string())?;
    let back = back_to(ear.local_addr().map_err(|e| e.to_string())?.port());
    ear.set_nonblocking(true).map_err(|e| e.to_string())?;
    let (secret, state) = (base64url(&random::<48>()), base64url(&random::<16>()));
    let hash = base64url(&Sha256::digest(&secret));
    open(&format!(
        "{}/authorize?response_type=code&client_id={}&scope={}&redirect_uri={}&state={state}&code_challenge_method=S256&code_challenge={hash}",
        home("accounts"),
        escape(client),
        escape(SCOPES),
        escape(&back)
    ));
    let begun = Instant::now();
    let code = loop {
        if stop.load(Relaxed) {
            return Err(String::new());
        }
        if begun.elapsed() > Duration::from_secs(600) {
            return Err("Nobody signed in, so Deadwax stopped waiting.".into());
        }
        let Ok((s, _)) = ear.accept() else {
            std::thread::sleep(Duration::from_millis(120));
            continue;
        };
        if let Some(answer) = visitor(s, &state) {
            break answer?;
        }
    };
    let v = tokens(&[("grant_type", "authorization_code"), ("code", &code), ("redirect_uri", &back), ("client_id", client), ("code_verifier", &secret)])?;
    let text = |k: &str| v[k].as_str().map(String::from).ok_or("Spotify sent an answer Deadwax doesn’t understand.".to_string());
    Ok(Login { client: client.into(), refresh: text("refresh_token")?, access: text("access_token")?, until: now() + v["expires_in"].as_u64().unwrap_or(3600) })
}

/// Reads one request from the browser. None if it isn't the one waited for.
fn visitor(mut s: TcpStream, state: &str) -> Option<Res<String>> {
    s.set_nonblocking(false).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    let mut line = String::new();
    BufReader::new((&s).take(8192)).read_line(&mut line).ok()?;
    let query = line.split(' ').nth(1).and_then(|p| p.strip_prefix("/rsify?").or_else(|| p.strip_prefix("/deadwax?")));
    let get = |k: &str| query?.split('&').find_map(|p| p.strip_prefix(k)?.strip_prefix('=')).map(String::from);
    let answer = match (get("state").is_some_and(|s| s == state), get("code"), get("error")) {
        (true, Some(c), _) => Some(Ok(c)),
        (true, _, Some(_)) => Some(Err("You said no on Spotify’s page.".to_string())),
        _ => None,
    };
    let (status, say) = match &answer {
        Some(Ok(_)) => ("200 OK", "You’re signed in. You can close this and go back to Deadwax."),
        Some(Err(_)) => ("200 OK", "Not signed in. You can close this."),
        None => ("404 Not Found", "Nothing here."),
    };
    let page = format!("<!doctype html><meta charset=utf-8><title>Deadwax</title><body style='background:#000;color:#fff;font:600 28px system-ui;display:grid;place-items:center;height:90vh'>{say}");
    let _ = write!(s, "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}", page.len());
    answer
}

/// Called with the new sign-in whenever Spotify replaces it.
type Keep = Box<dyn Fn(&Login) + Send>;
static KEEP: Mutex<Option<Keep>> = Mutex::new(None);
pub fn on_change(f: impl Fn(&Login) + Send + 'static) {
    *KEEP.lock().unwrap() = Some(Box::new(f));
}

/// A key good for the next minutes. One caller at a time, so a refresh happens once.
fn access(again: bool) -> Res<String> {
    let mut l = LOGIN.lock().unwrap();
    let l = l.as_mut().ok_or("Sign in to Spotify first.")?;
    if again || l.access.is_empty() || l.until < now() + 60 {
        let v = tokens(&[("grant_type", "refresh_token"), ("refresh_token", &l.refresh), ("client_id", &l.client)])?;
        l.access = v["access_token"].as_str().ok_or("Spotify sent an answer Deadwax doesn’t understand.")?.into();
        l.until = now() + v["expires_in"].as_u64().unwrap_or(3600);
        if let Some(r) = v["refresh_token"].as_str() {
            l.refresh = r.into();
        }
        if let Some(k) = &*KEEP.lock().unwrap() {
            k(l);
        }
    }
    Ok(l.access.clone())
}

// ---- Asking ----

/// Don't ask again before this moment: Spotify said so.
static REST: AtomicU64 = AtomicU64::new(0);

fn call(method: &str, url: &str, body: Option<Value>) -> Res<Value> {
    let url = if url.starts_with('/') { format!("{}{url}", home("api")) } else { url.to_string() };
    // The key only ever goes to Spotify, also when following "next" addresses.
    if !url.starts_with(&home("api")) {
        return Err("That address isn’t Spotify’s.".into());
    }
    for turn in 0..3 {
        let wait = REST.load(Relaxed).saturating_sub(now());
        if wait > 5 {
            return Err(format!("Spotify asked Deadwax to wait {}.", if wait > 90 { format!("{} minutes", wait.div_ceil(60)) } else { format!("{wait} seconds") }));
        }
        std::thread::sleep(Duration::from_secs(wait));
        let r = ureq::http::Request::builder().method(method).uri(&url).header("authorization", format!("Bearer {}", access(turn == 1)?));
        let r = match &body {
            Some(b) => r.header("content-type", "application/json").body(b.to_string()),
            None => r.header("content-length", "0").body(String::new()),
        };
        let r = r.map_err(|e| e.to_string())?;
        let mut r = if method == "GET" { AGENT.get(&url).header("authorization", r.headers()["authorization"].to_str().unwrap_or_default()).call() } else { AGENT.run(r) }.map_err(|_| "Can’t reach Spotify.".to_string())?;
        let status = r.status().as_u16();
        let later = r.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
        let text = r.body_mut().with_config().limit(16 << 20).read_to_string().unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        match status {
            200..=299 => return Ok(v),
            401 if turn == 0 => continue,
            401 => return Err("Spotify wants you to sign in again.".into()),
            429 => {
                REST.store(now() + later.unwrap_or(5), Relaxed);
                if v["error"]["reason"] == "QUOTA_EXCEEDED" {
                    return Err("That was a lot of Spotify for one day. It opens up again later.".into());
                }
            }
            403 if v["error"]["reason"] == "PREMIUM_REQUIRED" => return Err("Spotify only plays here with Premium.".into()),
            403 => return Err("Spotify doesn’t allow that.".into()),
            404 => return Err("Spotify can’t find that.".into()),
            500.. => std::thread::sleep(Duration::from_millis(600)),
            _ => return Err(v["error"]["message"].as_str().map_or("Spotify said no.".into(), |m| format!("Spotify: {m}"))),
        }
    }
    Err("Spotify is busy. Try again in a moment.".into())
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum What {
    #[default]
    Song,
    Album,
    Playlist,
    Artist,
}

/// A song, album, playlist or artist.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Thing {
    pub what: What,
    pub uri: String,
    pub name: String,
    pub sub: String,
    pub album: String,
    pub secs: f64,
    pub count: usize,
    pub explicit: bool,
    /// Pictures, about 64 and about 300 pixels wide.
    pub small: String,
    pub cover: String,
    /// The same thing on Spotify.
    pub link: String,
}

impl Thing {
    /// On one line, for the list of what is on the sidebar.
    pub fn pin(&self) -> String {
        let what = match self.what {
            What::Song => "song",
            What::Album => "album",
            What::Playlist => "playlist",
            What::Artist => "artist",
        };
        // Always in this order, as pins are compared as they are written.
        format!("s:{}", json!([what, self.uri, self.name, self.cover, self.link]))
    }
    pub fn unpin(s: &str) -> Option<Thing> {
        let v: Vec<String> = serde_json::from_str(s.strip_prefix("s:")?).ok()?;
        let [what, uri, name, cover, link] = <[String; 5]>::try_from(v).ok()?;
        let what = match what.as_str() {
            "album" => What::Album,
            "playlist" => What::Playlist,
            "artist" => What::Artist,
            _ => return None,
        };
        Some(Thing { what, uri, name, cover, link, ..Default::default() })
    }

    pub fn id(&self) -> &str {
        self.uri.rsplit(':').next().unwrap_or_default()
    }
}

/// The narrowest picture that is still wide enough. Playlists often don't say how wide theirs are.
fn picture(images: &Value, wide: i64) -> String {
    let all: Vec<(i64, &str)> = images.as_array().map(|a| a.iter().filter_map(|i| Some((i["width"].as_i64().unwrap_or(640), i["url"].as_str()?))).collect()).unwrap_or_default();
    let fit = all.iter().filter(|i| i.0 >= wide).min_by_key(|i| i.0).or(all.iter().max_by_key(|i| i.0));
    fit.map(|i| i.1.to_string()).unwrap_or_default()
}

fn thing(v: &Value, home: Option<&Thing>) -> Option<Thing> {
    let uri = v["uri"].as_str()?;
    let what = match v["type"].as_str()? {
        "track" | "episode" => What::Song,
        "album" => What::Album,
        "playlist" => What::Playlist,
        "artist" => What::Artist,
        _ => return None,
    };
    let names = |a: &Value| a.as_array().map(|a| a.iter().filter_map(|a| a["name"].as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    let images = if what == What::Song { [&v["album"]["images"], &v["show"]["images"], &v["images"]].into_iter().find(|i| i.is_array()).unwrap_or(&Value::Null) } else { &v["images"] };
    let count = [&v["items"]["total"], &v["tracks"]["total"], &v["total_tracks"]].into_iter().find_map(|v| v.as_u64()).unwrap_or(0) as usize;
    let from = |f: fn(&Thing) -> &String| home.map(f).cloned().unwrap_or_default();
    let mut t = Thing {
        what,
        uri: uri.into(),
        name: v["name"].as_str().unwrap_or_default().into(),
        sub: match what {
            What::Playlist => v["owner"]["display_name"].as_str().unwrap_or_default().into(),
            What::Artist => String::new(),
            What::Song if v["show"].is_object() => v["show"]["name"].as_str().unwrap_or_default().into(),
            _ => names(&v["artists"]),
        },
        album: v["album"]["name"].as_str().map_or_else(|| from(|h| &h.name), String::from),
        secs: v["duration_ms"].as_f64().unwrap_or(0.0) / 1000.0,
        count,
        explicit: v["explicit"].as_bool().unwrap_or(false),
        small: picture(images, 64),
        cover: picture(images, 300),
        link: v["external_urls"]["spotify"].as_str().filter(|l| l.starts_with("https://open.spotify.com/")).unwrap_or_default().into(),
    };
    // Songs of an album come without its picture.
    if t.cover.is_empty() {
        (t.small, t.cover) = (from(|h| &h.small), from(|h| &h.cover));
    }
    Some(t)
}

/// Part of a list, and the address of the next part.
#[derive(Clone, Debug, Default)]
pub struct Part {
    pub all: Vec<Thing>,
    pub next: Option<String>,
}

fn part(v: &Value, home: Option<&Thing>) -> Part {
    let v = if v["artists"]["items"].is_array() { &v["artists"] } else { v };
    let all = v["items"].as_array().map(|a| {
        let inner = |i: &Value| ["item", "track", "album"].iter().find_map(|k| (i.get("added_at").is_some() && i[*k].is_object()).then(|| i[*k].clone()));
        a.iter().filter_map(|i| thing(&inner(i).unwrap_or_else(|| i.clone()), home)).collect()
    });
    Part { all: all.unwrap_or_default(), next: v["next"].as_str().map(String::from) }
}

pub fn more(next: &str, home: Option<&Thing>) -> Res<Part> {
    call("GET", next, None).map(|v| part(&v, home))
}

/// One of the listener's own lists: "Playlists", "Liked", "Albums" or "Artists".
pub fn mine(tab: &str) -> Res<Part> {
    more(
        match tab {
            "Playlists" => "/me/playlists?limit=50",
            "Liked" => "/me/tracks?limit=50",
            "Albums" => "/me/albums?limit=50",
            _ => "/me/following?type=artist&limit=50",
        },
        None,
    )
}

/// What is in an album or playlist, or an artist's albums.
pub fn inside(t: &Thing) -> Res<Part> {
    let id = escape(t.id());
    match t.what {
        What::Album => more(&format!("/albums/{id}/tracks?limit=50"), Some(t)),
        What::Playlist => more(&format!("/playlists/{id}/items?limit=100&additional_types=track,episode"), None),
        What::Artist => more(&format!("/artists/{id}/albums?include_groups=album,single&limit=10"), None),
        What::Song => Ok(Part::default()),
    }
}

/// Songs, albums, artists and playlists, a few of each.
pub fn search(q: &str) -> Res<[Vec<Thing>; 4]> {
    let v = call("GET", &format!("/search?type=track,album,artist,playlist&limit=10&q={}", escape(q)), None)?;
    Ok(["tracks", "albums", "artists", "playlists"].map(|k| part(&v[k], None).all))
}

pub fn is_saved(uri: &str) -> Res<bool> {
    call("GET", &format!("/me/library/contains?uris={}", escape(uri)), None).map(|v| v[0].as_bool().unwrap_or(false))
}

pub fn save(uri: &str, on: bool) -> Res<()> {
    call(if on { "PUT" } else { "DELETE" }, &format!("/me/library?uris={}", escape(uri)), None).map(|_| ())
}

pub fn image(url: &str) -> Option<Vec<u8>> {
    #[cfg(not(any(test, feature = "drive")))]
    if !url.starts_with("https://") {
        return None;
    }
    if let Some(b) = kept(url).and_then(|p| std::fs::read(p).ok()) {
        return Some(b);
    }
    let b = AGENT.get(url).call().ok().filter(|r| r.status() == 200)?.body_mut().with_config().limit(8 << 20).read_to_vec().ok()?;
    if let Some(p) = kept(url) {
        // By way of another name, so that half a picture is never read.
        let half = p.with_extension("new");
        let _ = std::fs::write(&half, &b).and_then(|_| std::fs::rename(&half, &p));
    }
    Some(b)
}

/// What to play: a whole album or playlist from one of its songs on, or just some songs.
#[derive(Clone, Debug)]
pub enum Play {
    From { home: String, song: Option<String> },
    Songs(Vec<String>),
}

pub fn play(what: &Play) -> Res<()> {
    // It takes a moment for the player to turn up in the list after it starts.
    let begun = Instant::now();
    let id = loop {
        let v = call("GET", "/me/player/devices", None)?;
        let found = v["devices"].as_array().and_then(|d| d.iter().find(|d| d["name"] == DEVICE)?["id"].as_str().map(String::from));
        match found {
            Some(id) => break id,
            None if begun.elapsed() > Duration::from_secs(9) => return Err("Spotify can’t see this computer yet. Try again in a moment.".into()),
            None => std::thread::sleep(Duration::from_millis(1200)),
        }
    };
    let body = match what {
        Play::From { home, song: Some(s) } => json!({"context_uri": home, "offset": {"uri": s}}),
        Play::From { home, song: None } => json!({"context_uri": home}),
        Play::Songs(s) => json!({"uris": s}),
    };
    call("PUT", &format!("/me/player/play?device_id={}", escape(&id)), Some(body)).map(|_| ())
}

// ---- Spotify's player ----

/// What the player is doing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub song: Thing,
    pub from: String,
    pub playing: bool,
    pub busy: bool,
    /// Seconds in at a moment, and how fast it moves on from there.
    pub at: f64,
    pub when: f64,
    pub speed: f64,
    pub shuffle: bool,
    pub repeat: bool,
    pub volume: f32,
    pub lossless: bool,
    /// This computer is the one playing, not a phone.
    pub here: bool,
}

pub enum News {
    /// Whether someone is signed in to the player.
    Known(bool),
    State(State),
    Next(Vec<Thing>),
    Trouble(String),
    /// It ended, with its exit code.
    Gone(Option<i32>),
}

fn entity(v: &Value) -> Thing {
    let d = &v["decorations"];
    let covers = [&d["visual_identity"]["cover"], &d["parent"]["entity"]["decorations"]["visual_identity"]["cover"]].into_iter().find(|c| c.as_array().is_some_and(|c| !c.is_empty()));
    let cover = |sizes: [&str; 4]| {
        let c = covers?.as_array()?;
        sizes.iter().find_map(|s| c.iter().find(|c| c["size"] == *s)?["url"].as_str()).map(String::from)
    };
    let uri = v["uri"].as_str().unwrap_or_default();
    let kind = v["entity_type"].as_str().unwrap_or_default();
    let mut path = uri.split(':').skip(1);
    let link = match (path.next(), path.next()) {
        (Some(k), Some(id)) if id.bytes().all(|b| b.is_ascii_alphanumeric()) => format!("https://open.spotify.com/{k}/{id}"),
        _ => String::new(),
    };
    let names: Vec<&str> = d["creators"].as_array().map(|c| c.iter().filter_map(|c| c["entity"]["decorations"]["identity"]["name"].as_str()).collect()).unwrap_or_default();
    let parent = d["parent"]["entity"]["decorations"]["identity"]["name"].as_str().unwrap_or_default();
    Thing {
        what: What::Song,
        uri: uri.into(),
        name: d["identity"]["name"].as_str().unwrap_or(if kind == "ad" { "Advert" } else { "" }).into(),
        sub: if names.is_empty() { parent.into() } else { names.join(", ") },
        album: parent.into(),
        secs: d["playback"]["duration_ms"].as_f64().unwrap_or(0.0) / 1000.0,
        explicit: d["playback"]["content_ratings"].as_array().is_some_and(|r| r.iter().any(|r| r == "explicit")),
        small: cover(["small", "default", "large", "xlarge"]).unwrap_or_default(),
        cover: cover(["large", "default", "xlarge", "small"]).unwrap_or_default(),
        link,
        count: 0,
    }
}

/// Takes one message in. True if the state changed.
fn learn(s: &mut State, v: &Value) -> bool {
    let was = s.clone();
    let place = |s: &mut State, p: &Value| {
        if let Some(at) = p["position_ms"].as_f64() {
            (s.at, s.when, s.speed) = (at / 1000.0, p["timestamp_ms"].as_f64().unwrap_or(0.0) / 1000.0, p["speed"].as_f64().unwrap_or(1.0));
        }
    };
    let status = |s: &mut State, v: &Value| {
        if let Some(t) = v.as_str() {
            s.playing = matches!(t, "playing" | "buffering");
            s.busy = t == "buffering";
        }
    };
    let options = |s: &mut State, o: &Value| {
        s.shuffle = o["shuffle"].as_bool().unwrap_or(s.shuffle);
        s.repeat = o["repeat"].as_str().map_or(s.repeat, |r| r != "off");
    };
    match v["type"].as_str().unwrap_or_default() {
        "playback_state" => {
            status(s, &v["status"]);
            s.song = entity(&v["item"]);
            s.from = entity(&v["context"]).name;
            place(s, &v["position"]);
            options(s, &v["options"]);
            s.volume = v["volume"].as_f64().map_or(s.volume, |v| v as f32 / 100.0);
            s.here = v["is_active"].as_bool().unwrap_or(s.here);
            s.lossless = v["audio_quality"]["tier"] == "lossless";
        }
        "track_changed" => s.song = entity(&v["item"]),
        "context_changed" => s.from = entity(&v["context"]).name,
        "playback_changed" => status(s, &v["status"]),
        "volume_changed" => s.volume = v["volume"].as_f64().map_or(s.volume, |v| v as f32 / 100.0),
        "device_changed" => s.here = v["is_active"].as_bool().unwrap_or(s.here),
        "options_changed" => options(s, &v["options"]),
        "position_sync" => place(s, &v["position"]),
        _ => {}
    }
    *s != was
}

impl State {
    pub fn now(&self) -> f64 {
        let clock = std::time::UNIX_EPOCH.elapsed().map_or(0.0, |d| d.as_secs_f64());
        let run = if self.playing && !self.busy && self.when > 0.0 { (clock - self.when).max(0.0) * self.speed } else { 0.0 };
        (self.at + run).clamp(0.0, self.song.secs.max(self.at))
    }
}

pub struct Engine {
    child: Arc<Mutex<Child>>,
    wire: Arc<Mutex<Option<TcpStream>>>,
    /// Said before the connection was up.
    early: Arc<Mutex<Vec<String>>>,
    _job: Job,
    /// How loud it is.
    pub ear: Arc<crate::wave::Ear>,
}

fn quiet(exe: &Path) -> Command {
    let mut c = Command::new(exe);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000);
    c
}

/// Hands the listener's key to the player, which keeps it with its own things in `dir`.
pub fn set_key(exe: &Path, dir: &Path, key: &str) -> Res<()> {
    if key.is_empty() || key.len() > 4096 || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("That doesn’t look like a key.".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut c = quiet(exe).arg("setup-api-key").arg("--data-dir").arg(dir).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(|_| "Windows couldn’t start Spotify’s player.".to_string())?;
    // Dropped right after, which tells it that this was all.
    let sent = c.stdin.take().map(|mut i| writeln!(i, "{key}"));
    let out = c.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() && matches!(sent, Some(Ok(()))) {
        return Ok(());
    }
    Err(ended(out.status.code()).unwrap_or("Spotify’s player didn’t take that key.".into()))
}

/// Why the player ended, if there is something to say about it.
pub fn ended(code: Option<i32>) -> Option<String> {
    (code == Some(10)).then(|| "Spotify’s player runs out every three months. Download the newest one and Deadwax takes it from there.".into())
}

impl Engine {
    pub fn start(exe: &Path, dir: &Path, tell: impl Fn(News) + Send + 'static) -> Res<Engine> {
        let _ = std::fs::remove_file(dir.join("ws.port"));
        let child = quiet(exe)
            .args(["--device-name", DEVICE, "--integrator-name", "Deadwax", "--ws", "127.0.0.1:0", "--cache-size", "200", "--data-dir"])
            .arg(dir)
            .arg("--cache-dir")
            .arg(dir.join("cache"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "Windows couldn’t start Spotify’s player.".to_string())?;
        let job = Job::with(&child);
        let e = Engine { child: Arc::new(Mutex::new(child)), wire: Default::default(), early: Default::default(), _job: job, ear: crate::wave::Ear::to("soloist.exe") };
        let (child, wire, early, dir) = (e.child.clone(), e.wire.clone(), e.early.clone(), dir.to_path_buf());
        std::thread::spawn(move || {
            let over = || child.lock().unwrap().try_wait().ok().flatten();
            let begun = Instant::now();
            let sock = loop {
                if let Some(c) = over() {
                    return tell(News::Gone(c.code()));
                }
                if begun.elapsed() > Duration::from_secs(20) {
                    let _ = child.lock().unwrap().kill();
                    return tell(News::Gone(None));
                }
                if let Some(s) = port(&dir).and_then(|p| hello(p).ok()) {
                    break s;
                }
                std::thread::sleep(Duration::from_millis(80));
            };
            if let Ok(w) = sock.0.try_clone() {
                let mut wire = wire.lock().unwrap();
                *wire = Some(w);
                for m in std::mem::take(&mut *early.lock().unwrap()) {
                    let _ = frame(wire.as_mut().unwrap(), 1, m.as_bytes());
                }
            }
            let mut state = State::default();
            let (mut sock, mut held) = (sock.1, Default::default());
            while let Ok((kind, text)) = read(&mut sock, &mut held) {
                match kind {
                    8 => break,
                    9 => {
                        if let Some(w) = wire.lock().unwrap().as_mut() {
                            let _ = frame(w, 10, &text);
                        }
                    }
                    1 => {
                        let Ok(v) = serde_json::from_slice::<Value>(&text) else { continue };
                        match v["type"].as_str().unwrap_or_default() {
                            "auth_state" => tell(News::Known(v["logged_in"].as_bool().unwrap_or(false))),
                            "queue_changed" => tell(News::Next(v["upcoming"].as_array().map(|a| a.iter().map(|q| entity(&q["item"])).filter(|t| !t.name.is_empty()).collect()).unwrap_or_default())),
                            "error" => tell(News::Trouble(v["message"].as_str().unwrap_or_default().into())),
                            _ => {
                                if learn(&mut state, &v) {
                                    tell(News::State(state.clone()));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            *wire.lock().unwrap() = None;
            let _ = child.lock().unwrap().kill();
            let code = child.lock().unwrap().wait().ok().and_then(|c| c.code());
            tell(News::Gone(code));
        });
        Ok(e)
    }

    pub fn say(&self, command: &str, mut with: Value) {
        with["type"] = "command".into();
        with["command"] = command.into();
        match self.wire.lock().unwrap().as_mut() {
            Some(w) => {
                let _ = frame(w, 1, with.to_string().as_bytes());
            }
            None => self.early.lock().unwrap().push(with.to_string()),
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.lock().unwrap().kill();
    }
}

/// Makes Windows end the player along with Deadwax, however Deadwax ends.
struct Job(#[cfg(windows)] Option<windows::Win32::Foundation::HANDLE>);
#[cfg(windows)]
impl Job {
    fn with(child: &Child) -> Job {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{Foundation::HANDLE, System::JobObjects::*};
        unsafe {
            let Ok(job) = CreateJobObjectW(None, None) else { return Job(None) };
            let mut l = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            l.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let _ = SetInformationJobObject(job, JobObjectExtendedLimitInformation, &l as *const _ as *const _, size_of_val(&l) as u32);
            let _ = AssignProcessToJobObject(job, HANDLE(child.as_raw_handle()));
            Job(Some(job))
        }
    }
}
#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        if let Some(j) = self.0 {
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(j) };
        }
    }
}

fn port(dir: &Path) -> Option<u16> {
    std::fs::read_to_string(dir.join("ws.port")).ok()?.trim().parse().ok()
}

// ---- A WebSocket, as far as it is needed on one's own computer ----

fn hello(port: u16) -> std::io::Result<(TcpStream, BufReader<TcpStream>)> {
    let mut s = TcpStream::connect(("127.0.0.1", port))?;
    s.set_nodelay(true)?;
    let key = base64url(&random::<16>()).replace('-', "+").replace('_', "/");
    write!(s, "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}==\r\nSec-WebSocket-Version: 13\r\n\r\n")?;
    let mut r = BufReader::new(s.try_clone()?);
    let mut line = String::new();
    r.read_line(&mut line)?;
    if !line.contains(" 101") {
        return Err(std::io::Error::other("no WebSocket there"));
    }
    while line.trim() != "" {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok((s, r))
}

fn frame(s: &mut TcpStream, kind: u8, text: &[u8]) -> std::io::Result<()> {
    let mut out = vec![0x80 | kind];
    match text.len() {
        n if n < 126 => out.push(0x80 | n as u8),
        n if n < 65536 => {
            out.push(0x80 | 126);
            out.extend((n as u16).to_be_bytes());
        }
        n => {
            out.push(0x80 | 127);
            out.extend((n as u64).to_be_bytes());
        }
    }
    let mask = random::<4>();
    out.extend(mask);
    out.extend(text.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    s.write_all(&out)
}

/// The next whole message and its kind. `held` keeps the start of a long one while a ping cuts in.
fn read(s: &mut impl Read, held: &mut (u8, Vec<u8>)) -> std::io::Result<(u8, Vec<u8>)> {
    loop {
        let mut h = [0; 2];
        s.read_exact(&mut h)?;
        let n = match h[1] & 127 {
            126 => {
                let mut b = [0; 2];
                s.read_exact(&mut b)?;
                u16::from_be_bytes(b) as u64
            }
            127 => {
                let mut b = [0; 8];
                s.read_exact(&mut b)?;
                u64::from_be_bytes(b)
            }
            n => n as u64,
        };
        if n + held.1.len() as u64 > 16 << 20 {
            return Err(std::io::Error::other("far too long"));
        }
        let mut mask = [0; 4];
        if h[1] & 128 != 0 {
            s.read_exact(&mut mask)?;
        }
        let mut b = vec![0; n as usize];
        s.read_exact(&mut b)?;
        b.iter_mut().enumerate().for_each(|(i, x)| *x ^= mask[i % 4]);
        // Pings may come in the middle of a long message.
        if h[0] & 15 >= 8 {
            return Ok((h[0] & 15, b));
        }
        if h[0] & 15 != 0 {
            held.0 = h[0] & 15;
        }
        held.1.extend(b);
        if h[0] & 128 != 0 {
            return Ok(std::mem::take(held));
        }
    }
}

// ---- Keeping the sign-in ----

/// Scrambles the sign-in so that only this Windows user can read it.
#[cfg(windows)]
pub fn lock(text: &str) -> Option<String> {
    use windows::Win32::{Foundation::{HLOCAL, LocalFree}, Security::Cryptography::*};
    let b = CRYPT_INTEGER_BLOB { cbData: text.len() as u32, pbData: text.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(&b, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
        let hex = std::slice::from_raw_parts(out.pbData, out.cbData as usize).iter().map(|b| format!("{b:02x}")).collect();
        LocalFree(Some(HLOCAL(out.pbData as *mut _)));
        Some(hex)
    }
}

#[cfg(windows)]
pub fn unlock(hex: &str) -> Option<String> {
    use windows::Win32::{Foundation::{HLOCAL, LocalFree}, Security::Cryptography::*};
    let mut raw: Vec<u8> = (0..hex.len() / 2).map(|i| u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()).collect::<Option<_>>()?;
    let b = CRYPT_INTEGER_BLOB { cbData: raw.len() as u32, pbData: raw.as_mut_ptr() };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(&b, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
        let text = String::from_utf8(std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec()).ok();
        LocalFree(Some(HLOCAL(out.pbData as *mut _)));
        text
    }
}

/// Opens an address in the browser. Only ever Spotify's.
pub fn browse(url: &str) {
    // The pretend Spotify of the tests says yes by itself.
    #[cfg(any(test, feature = "drive"))]
    if std::env::var("RSIFY_TEST_SPOTIFY").is_ok() {
        let url = url.to_string();
        std::thread::spawn(move || AGENT.get(&url).call().map(|_| ()));
        return;
    }
    if url.starts_with("https://developer.spotify.com/") || url.starts_with("https://accounts.spotify.com/") || url.starts_with("https://open.spotify.com/") || url.starts_with("https://github.com/alekangelov/deadwax/") {
        let _ = quiet(Path::new("rundll32.exe")).args(["url.dll,FileProtocolHandler", url]).spawn();
    }
}

/// Where downloads go.
#[cfg(windows)]
fn downloads() -> Option<PathBuf> {
    #[cfg(any(test, feature = "drive"))]
    if let Some(d) = std::env::var_os("RSIFY_TEST_DOWNLOADS") {
        return Some(d.into());
    }
    use windows::Win32::{System::Com::CoTaskMemFree, UI::Shell::{FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath}};
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}
#[cfg(not(windows))]
fn downloads() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join("Downloads"))
}

/// Browsers note where a download came from. Only Spotify's own is unpacked without asking.
fn from_spotify(note: &str) -> bool {
    note.lines().any(|l| l.trim().strip_prefix("HostUrl=").is_some_and(|u| u.starts_with("https://soloist-builds.spotifycdn.com/")))
}

/// Spotify's player, if it was downloaded, unpacked or not. It is unpacked into `dir` then.
/// Anything from before `after` (seconds since 1970) is known to be too old.
pub fn find_player(dir: &Path, after: u64) -> Option<PathBuf> {
    let fresh = |p: &Path| {
        let m = std::fs::metadata(p).ok().filter(|m| m.is_file())?;
        let born = m.created().or(m.modified()).ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
        (born >= after).then_some(())
    };
    let own = dir.join("soloist-app");
    let down = downloads()?;
    let named: Vec<PathBuf> = std::fs::read_dir(&down).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().starts_with("soloist"))).collect();
    let mut all = vec![own.join("soloist.exe"), dir.join("soloist.exe"), down.join("soloist.exe")];
    all.extend(named.iter().map(|p| p.join("soloist.exe")));
    if let Some(p) = all.into_iter().find(|p| fresh(p).is_some()) {
        return Some(p);
    }
    let zip = named.into_iter().find(|p| {
        let note = || std::fs::read_to_string(format!("{}:Zone.Identifier", p.display())).unwrap_or_default();
        p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")) && fresh(p).is_some() && from_spotify(&note())
    })?;
    // Into a folder of its own first, so that half of it never counts.
    let new = dir.join("soloist-new");
    let _ = std::fs::remove_dir_all(&new);
    std::fs::create_dir_all(&new).ok()?;
    let tar = PathBuf::from(std::env::var_os("SystemRoot")?).join("System32").join("tar.exe");
    let done = quiet(&tar).arg("-xf").arg(&zip).arg("-C").arg(&new).stdout(Stdio::null()).stderr(Stdio::null()).status().ok()?;
    if !done.success() || !new.join("soloist.exe").is_file() {
        // Perhaps still on its way; the next look will tell.
        let _ = std::fs::remove_dir_all(&new);
        return None;
    }
    let _ = std::fs::remove_dir_all(&own);
    std::fs::rename(&new, &own).ok()?;
    Some(own.join("soloist.exe"))
}

/// What was copied last, and a number that changes with every copying.
#[cfg(windows)]
pub fn copied() -> u32 {
    unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}
#[cfg(windows)]
pub fn clipboard() -> Option<String> {
    #[cfg(any(test, feature = "drive"))]
    if let Ok(t) = std::env::var("RSIFY_TEST_CLIPBOARD") {
        return std::fs::read_to_string(t).ok();
    }
    use windows::Win32::{
        Foundation::HGLOBAL,
        System::{DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard}, Memory::{GlobalLock, GlobalSize, GlobalUnlock}},
    };
    unsafe {
        OpenClipboard(None).ok()?;
        let text = || {
            let h = HGLOBAL(GetClipboardData(13).ok()?.0);
            let p = GlobalLock(h) as *const u16;
            if p.is_null() {
                return None;
            }
            let all = std::slice::from_raw_parts(p, (GlobalSize(h) / 2).min(4096));
            let t = String::from_utf16_lossy(all.split(|c| *c == 0).next().unwrap_or_default());
            let _ = GlobalUnlock(h);
            Some(t)
        };
        let t = text();
        let _ = CloseClipboard();
        t
    }
}
#[cfg(not(windows))]
pub fn copied() -> u32 {
    0
}
#[cfg(not(windows))]
pub fn clipboard() -> Option<String> {
    None
}

pub fn is_client(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

// ---- The covers of the front page, kept so that it is there at once ----

static KEPT: Mutex<Option<(PathBuf, std::collections::HashSet<String>)>> = Mutex::new(None);

fn kept_name(url: &str) -> String {
    Sha256::digest(url).iter().take(16).map(|b| format!("{b:02x}")).collect::<String>() + ".jpg"
}

/// Keeps these covers in `dir` from now on, and throws out all others.
pub fn keep_covers(dir: PathBuf, urls: impl Iterator<Item = String>) {
    let urls: std::collections::HashSet<String> = urls.filter(|u| !u.is_empty()).collect();
    let names: std::collections::HashSet<String> = urls.iter().map(|u| kept_name(u)).collect();
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        if !names.contains(&*e.file_name().to_string_lossy()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let _ = std::fs::create_dir_all(&dir);
    *KEPT.lock().unwrap() = Some((dir, urls));
}

pub fn drop_covers() {
    if let Some((dir, _)) = KEPT.lock().unwrap().take() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn kept(url: &str) -> Option<PathBuf> {
    KEPT.lock().unwrap().as_ref().filter(|k| k.1.contains(url)).map(|k| k.0.join(kept_name(url)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_things() {
        // The example from RFC 7636.
        assert_eq!(base64url(&Sha256::digest("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_eq!(escape("a b&c/é"), "a%20b%26c%2F%C3%A9");
        let l = Login { client: "id".into(), refresh: "secret".into(), access: "x".into(), until: 9 };
        let shut = lock(&l.text()).unwrap();
        assert!(!shut.contains("secret"));
        assert_eq!(Login::read(&unlock(&shut).unwrap()).unwrap().refresh, "secret");
        assert_eq!(unlock("00ff"), None);
        assert!(call("GET", "https://evil.example/v1/me", None).is_err());
    }

    #[test]
    fn only_spotifys_own_download_is_unpacked() {
        assert!(from_spotify("[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://soloist-builds.spotifycdn.com/soloist_release_windows_x86_64.zip\r\n"));
        assert!(!from_spotify("[ZoneTransfer]\r\nReferrerUrl=https://soloist-builds.spotifycdn.com/\r\nHostUrl=https://soloist-builds.spotifycdn.com.evil.example/a.zip"));
        assert!(!from_spotify(""));
        assert!(is_client("0123456789abcdef0123456789abcdef") && !is_client("0123456789abcdef0123456789abcdeg") && !is_client("https://x"));
    }

    #[test]
    fn kept_covers_come_and_go() {
        let dir = std::env::temp_dir().join(format!("deadwax-covers-{}", std::process::id()));
        keep_covers(dir.clone(), ["https://a/1".to_string(), String::new()].into_iter());
        let p = kept("https://a/1").unwrap();
        std::fs::write(&p, "x").unwrap();
        assert!(kept("https://a/2").is_none());
        assert_eq!(image("https://a/1").as_deref(), Some(&b"x"[..]));
        keep_covers(dir.clone(), ["https://a/2".to_string()].into_iter());
        assert!(!p.exists() && dir.exists());
        drop_covers();
        assert!(!dir.exists());
    }

    #[test]
    fn pins_come_back() {
        let t = Thing { what: What::Album, uri: "spotify:album:1".into(), name: "A \"b\"\nc: d".into(), cover: "https://x/y".into(), link: "l".into(), ..Default::default() };
        assert!(!t.pin().contains('\n'));
        assert_eq!(Thing::unpin(&t.pin()), Some(t));
        assert_eq!(Thing::unpin("r:abc"), None);
    }

    #[test]
    fn lists_are_read() {
        let v = json!({"total": 2, "next": "x", "items": [
            {"added_at": "", "item": {"type": "track", "uri": "spotify:track:1", "name": "One", "duration_ms": 61000, "explicit": true, "artists": [{"name": "A"}, {"name": "B"}],
                "album": {"name": "Rec", "images": [{"url": "big", "width": 640}, {"url": "mid", "width": 300}, {"url": "tiny", "width": 64}]}}},
            {"added_at": "", "item": null},
        ]});
        let p = part(&v, None);
        assert_eq!((p.all.len(), p.next.as_deref()), (1, Some("x")));
        let t = &p.all[0];
        assert_eq!((t.sub.as_str(), t.album.as_str(), t.secs, t.small.as_str(), t.cover.as_str(), t.explicit), ("A, B", "Rec", 61.0, "tiny", "mid", true));
        // Songs of an album borrow its name and picture.
        let home = Thing { name: "Rec".into(), small: "s".into(), cover: "c".into(), ..Default::default() };
        let p = part(&json!({"items": [{"type": "track", "uri": "spotify:track:2", "name": "Two", "artists": []}]}), Some(&home));
        assert_eq!((p.all[0].album.as_str(), p.all[0].cover.as_str()), ("Rec", "c"));
    }

    #[test]
    fn the_player_is_followed() {
        let mut s = State::default();
        let song = json!({"uri": "spotify:track:abc", "entity_type": "track", "decorations": {"identity": {"name": "Song"}, "playback": {"duration_ms": 200000},
            "creators": [{"entity": {"decorations": {"identity": {"name": "Band"}}}}],
            "parent": {"entity": {"decorations": {"identity": {"name": "Rec"}, "visual_identity": {"cover": [{"url": "u", "size": "large"}]}}}}}});
        assert!(learn(&mut s, &json!({"type": "playback_state", "status": "playing", "is_active": true, "item": song, "volume": 40, "audio_quality": {"tier": "lossless"},
            "position": {"position_ms": 5000, "timestamp_ms": 1000, "speed": 0.0}, "options": {"shuffle": true, "repeat": "off"}})));
        assert_eq!((s.song.name.as_str(), s.song.sub.as_str(), s.song.cover.as_str(), s.playing, s.here, s.lossless, s.shuffle, s.repeat), ("Song", "Band", "u", true, true, true, true, false));
        assert_eq!((s.now(), s.song.link.as_str()), (5.0, "https://open.spotify.com/track/abc"));
        assert!(learn(&mut s, &json!({"type": "playback_changed", "status": "paused"})) && !s.playing);
        assert!(!learn(&mut s, &json!({"type": "command_result", "command": "pause"})));
    }

    /// Frames of every length survive the way there and back.
    #[test]
    fn frames() {
        let ear = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut a = TcpStream::connect(ear.local_addr().unwrap()).unwrap();
        let mut b = ear.accept().unwrap().0;
        let writer = std::thread::spawn(move || [0usize, 5, 125, 126, 65535, 65536, 200000].map(|n| frame(&mut a, 1, &vec![b'x'; n]).unwrap()));
        for n in [0usize, 5, 125, 126, 65535, 65536, 200000] {
            assert_eq!(read(&mut b, &mut Default::default()).unwrap(), (1, vec![b'x'; n]));
        }
        writer.join().unwrap();
        // One message in two pieces, with a ping between them.
        let two: Vec<u8> = [&[0x01, 2, b'h', b'e'][..], &[0x89, 0], &[0x80, 1, b'y']].concat();
        let mut r = &two[..];
        let mut held = Default::default();
        assert_eq!(read(&mut r, &mut held).unwrap().0, 9);
        assert_eq!(read(&mut r, &mut held).unwrap(), (1, b"hey".to_vec()));
    }
}
