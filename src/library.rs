//! Finds music on disk and remembers it, with likes and plays, in one small database.
use crate::{art, shows, video, youtube::Video};
use lofty::{
    file::{AudioFile, TaggedFileExt},
    prelude::{Accessor, ItemKey},
    probe::Probe,
};
use rusqlite::{Connection, params};
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::UNIX_EPOCH,
};

/// Episodes of shows live in the same list as songs, with ids from here up.
pub const EPISODE: i64 = 1_000_000_000;

/// Songs keep the newest this many episodes of a show at hand.
const EPISODES: usize = 500;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Music,
    Video,
    Show,
    Book,
}

#[derive(Clone, Debug)]
pub struct Track {
    pub id: i64,
    pub path: PathBuf,
    pub title: String,
    pub artist: String,
    pub secs: f64,
    pub lossless: bool,
    pub liked: bool,
    pub plays: i64,
    pub album: usize,
    /// dB that bring it to the common loudness; not a number until measured.
    pub gain: Option<f32>,
}

#[derive(Clone, Debug)]
pub struct Album {
    pub key: String,
    pub kind: Kind,
    pub title: String,
    pub artist: String,
    pub year: i32,
    pub tracks: Vec<usize>,
    pub cover: bool,
    pub cut: f32,
    pub accent: u32,
}

#[derive(Clone, Debug)]
pub struct List {
    pub id: i64,
    pub name: String,
    pub tracks: Vec<usize>,
}

/// Listening in the current month.
pub struct History {
    pub month: String,
    /// Day of the month, its name, seconds listened.
    pub days: Vec<(i64, String, f64)>,
    /// Songs heard last, with the time of day.
    pub lately: Vec<(i64, String)>,
}

#[derive(Default)]
pub struct Library {
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub lists: Vec<List>,
}

pub struct Store {
    pub dir: PathBuf,
    pub db: Connection,
}

const KINDS: [&str; 15] = ["mp3", "flac", "m4a", "aac", "ogg", "oga", "wav", "mp4", "m4b", "m4v", "mkv", "mov", "webm", "avi", "wmv"];
/// The ones that usually hold a picture.
const FILMS: [&str; 7] = ["mp4", "m4v", "mkv", "mov", "webm", "avi", "wmv"];

#[derive(Default)]
struct Tags {
    title: String,
    artist: String,
    album: String,
    band: String,
    year: i32,
    disc: u32,
    no: u32,
    secs: f64,
    lossless: bool,
    video: bool,
}

impl Store {
    /// Lives in %LOCALAPPDATA%\Deadwax, or wherever RSIFY_DATA points.
    pub fn open() -> rusqlite::Result<Self> {
        let dir = place().0;
        let _ = std::fs::create_dir_all(dir.join("art"));
        let db = Connection::open(dir.join("library.db"))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(
            "pragma journal_mode=wal; pragma synchronous=normal; pragma cache_size=-512;
             create table if not exists folders(path text primary key);
             create table if not exists state(k text primary key, v text);
             create table if not exists albums(key text primary key, title text, artist text, year int, cover int,
                 cut real, accent int, added int, played int default 0);
             create table if not exists tracks(id integer primary key, path text unique, stamp int, title text,
                 artist text, album text, disc int, no int, secs real, lossless int, liked int default 0, plays int default 0);
             create table if not exists lists(id integer primary key autoincrement, name text, made int);
             create table if not exists list_tracks(list int, pos int, track int, primary key(list, pos)) without rowid;
             create table if not exists heard(at int, track int);
             create index if not exists heard_at on heard(at);
             create table if not exists days(day text primary key, secs real);",
        )?;
        // Added later; already there in any library made since.
        let _ = db.execute("alter table albums add column kind text default ''", []);
        let _ = db.execute("alter table tracks add column gain real", []);
        let _ = db.execute("alter table tracks add column wave blob", []);
        shows::tables(&db)?;
        Ok(Store { dir, db })
    }

    pub fn folders(&self) -> Vec<String> {
        let run = || -> rusqlite::Result<Vec<String>> { self.db.prepare("select path from folders")?.query_map([], |r| r.get(0))?.collect() };
        run().unwrap_or_default()
    }
    pub fn add_folder(&self, p: &Path) {
        let _ = self.db.execute("insert or ignore into folders values(?)", [p.to_string_lossy()]);
    }
    pub fn drop_folder(&self, p: &str) {
        let _ = self.db.execute("delete from folders where path=?", [p]);
    }
    pub fn get(&self, k: &str) -> Option<String> {
        self.db.query_row("select v from state where k=?", [k], |r| r.get(0)).ok()
    }
    pub fn greeting(&self) -> &'static str {
        match self.db.query_row("select cast(strftime('%H','now','localtime') as int)", [], |r| r.get::<_, i64>(0)).unwrap_or(12) {
            5..12 => "GOOD MORNING",
            12..18 => "GOOD AFTERNOON",
            _ => "GOOD EVENING",
        }
    }
    pub fn set(&self, k: &str, v: &str) {
        let _ = self.db.execute("insert or replace into state values(?,?)", [k, v]);
    }
    pub fn unset(&self, k: &str) {
        let _ = self.db.execute("delete from state where k=?", [k]);
    }
    pub fn like(&self, id: i64, on: bool) {
        let _ = self.db.execute("update tracks set liked=? where id=?", params![on, id]);
    }
    pub fn count_play(&self, id: i64, album: &str) {
        let _ = self.db.execute("update tracks set plays=plays+1 where id=?", [id]);
        let _ = self.db.execute("update albums set played=? where key=?", params![now(), album]);
        let _ = self.db.execute("insert into heard values(?,?)", params![now(), id]);
    }

    /// How loud each part of a song is, once it was read.
    pub fn wave(&self, id: i64) -> Option<Vec<u8>> {
        self.db.query_row("select wave from tracks where id=?", [id], |r| r.get(0)).ok().flatten()
    }
    pub fn set_wave(&self, id: i64, raw: &[u8]) {
        let _ = self.db.execute("update tracks set wave=? where id=?", params![raw, id]);
    }

    pub fn set_gain(&self, id: i64, gain: f32) {
        let _ = self.db.execute("update tracks set gain=? where id=?", params![gain, id]);
    }

    /// Lets go of a show's picture.
    pub fn forget_look(&self, key: &str) {
        let _ = self.db.execute("delete from state where k=?", [format!("look {key}")]);
        for e in ["b", "s", "t"] {
            let _ = std::fs::remove_file(self.dir.join("art").join(format!("{key}.{e}.jpg")));
        }
    }

    pub fn new_list(&self, name: &str, id: Option<i64>) -> i64 {
        let _ = self.db.execute("insert into lists(id,name,made) values(?,?,?)", params![id, name, now()]);
        self.db.last_insert_rowid()
    }
    pub fn rename_list(&self, id: i64, name: &str) {
        let _ = self.db.execute("update lists set name=? where id=?", params![name, id]);
    }
    pub fn drop_list(&self, id: i64) {
        let _ = self.db.execute("delete from list_tracks where list=?", [id]);
        let _ = self.db.execute("delete from lists where id=?", [id]);
    }
    pub fn set_list(&self, id: i64, songs: &[i64]) {
        let go = || -> rusqlite::Result<()> {
            let tx = self.db.unchecked_transaction()?;
            tx.execute("delete from list_tracks where list=?", [id])?;
            let mut q = tx.prepare("insert into list_tracks values(?,?,?)")?;
            for (i, t) in songs.iter().enumerate() {
                q.execute(params![id, i as i64, t])?;
            }
            drop(q);
            tx.commit()
        };
        if let Err(e) = go() {
            eprintln!("playlist: {e}");
        }
    }

    /// Adds listening time to today.
    pub fn listened(&self, secs: f64) {
        let _ = self.db.execute("insert into days values(date('now','localtime'),?1) on conflict(day) do update set secs=secs+?1", [secs]);
    }

    pub fn history(&self) -> History {
        const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
        let (month, last): (i64, i64) = self
            .db
            .query_row("select cast(strftime('%m','now','localtime') as int), cast(strftime('%d','now','localtime','start of month','+1 month','-1 day') as int)", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap_or((1, 31));
        let month = MONTHS[(month - 1).clamp(0, 11) as usize];
        let mut days: Vec<_> = (1..=last).map(|n| (n, format!("{n} {month}"), 0.0)).collect();
        let read = || -> rusqlite::Result<(Vec<(i64, f64)>, Vec<(i64, String)>)> {
            let d = self
                .db
                .prepare("select cast(strftime('%d',day) as int), secs from days where day >= date('now','localtime','start of month')")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            let l = self
                .db
                .prepare("select track, case when date(at,'unixepoch','localtime')=date('now','localtime') then strftime('%H:%M',at,'unixepoch','localtime') else strftime('%d/%m',at,'unixepoch','localtime') end from heard order by at desc, rowid desc limit 6")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            Ok((d, l))
        };
        let (d, lately) = read().unwrap_or_default();
        for (n, secs) in d {
            if let Some(x) = days.get_mut(n as usize - 1) {
                x.2 = secs;
            }
        }
        History { month: month.into(), days, lately }
    }

    /// Puts a video on the shelf, in front. Returns the key of its record.
    pub fn add_video(&self, v: &Video, look: Option<art::Look>) -> rusqlite::Result<String> {
        let key = format!("yt{}", v.id);
        let (cut, accent) = look.as_ref().map_or((0.5, art::PLAIN), |l| (l.cut, l.accent));
        self.db.execute(
            "insert into albums(key,title,artist,year,cover,cut,accent,added,played) values(?1,?2,?3,0,?4,?5,?6,?7,?7)
             on conflict(key) do update set played=?7",
            params![key, short(&v.title), v.artist, look.is_some(), cut, accent, now()],
        )?;
        self.db.execute(
            "insert or ignore into tracks(path,stamp,title,artist,album,disc,no,secs,lossless) values(?,0,?,?,?,1,1,?,0)",
            params![format!("youtube:{}", v.id), v.title, v.artist, key, v.secs],
        )?;
        Ok(key)
    }

    /// Takes a video off the shelf again. Only ever touches videos.
    pub fn remove_video(&self, key: &str) -> rusqlite::Result<()> {
        if self.db.execute("delete from tracks where album=? and path like 'youtube:%'", [key])? > 0 {
            self.db.execute("delete from albums where key=?", [key])?;
            for e in ["b", "s", "t"] {
                let _ = std::fs::remove_file(self.dir.join("art").join(format!("{key}.{e}.jpg")));
            }
        }
        Ok(())
    }

    /// Records most recently played first, then most recently added.
    pub fn load(&self) -> rusqlite::Result<Library> {
        let mut lib = Library::default();
        let mut at = HashMap::new();
        let mut q = self.db.prepare(
            "select key,title,artist,year,cover,cut,accent,played,added,kind from albums order by played desc, added desc, artist collate nocase, year",
        )?;
        let rows = q.query_map([], |r| {
            let order: (i64, i64) = (r.get(7)?, r.get(8)?);
            Ok((order, Album {
                kind: match r.get::<_, String>(9)?.as_str() {
                    "video" => Kind::Video,
                    "book" => Kind::Book,
                    _ => Kind::Music,
                },
                key: r.get(0)?,
                title: r.get(1)?,
                artist: r.get(2)?,
                year: r.get(3)?,
                cover: r.get(4)?,
                cut: r.get(5)?,
                accent: r.get(6)?,
                tracks: vec![],
            }))
        })?;
        let mut all = rows.collect::<Result<Vec<_>, _>>()?;
        all.extend(self.shows()?);
        all.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, a) in all {
            at.insert(a.key.clone(), lib.albums.len());
            lib.albums.push(a);
        }
        let mut q = self.db.prepare("select id,path,title,artist,secs,lossless,liked,plays,album,gain from tracks order by disc,no,path")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let Some(&album) = at.get(&r.get::<_, String>(8)?) else { continue };
            lib.albums[album].tracks.push(lib.tracks.len());
            lib.tracks.push(Track {
                id: r.get(0)?,
                path: r.get::<_, String>(1)?.into(),
                title: r.get(2)?,
                artist: r.get(3)?,
                secs: r.get(4)?,
                lossless: r.get(5)?,
                liked: r.get(6)?,
                plays: r.get(7)?,
                album,
                gain: r.get(9)?,
            });
        }
        for i in 0..lib.albums.len() {
            let Some(id) = lib.albums[i].key.strip_prefix("pod").and_then(|k| k.parse().ok()).filter(|_| lib.albums[i].kind == Kind::Show) else { continue };
            for e in shows::episodes(&self.db, id, 0, EPISODES).unwrap_or_default() {
                let file = e.file.is_some().then(|| shows::place(&self.dir, &e)).filter(|p| p.is_file());
                lib.albums[i].tracks.push(lib.tracks.len());
                lib.tracks.push(Track {
                    id: EPISODE + e.id,
                    path: file.unwrap_or_else(|| e.url.clone().into()),
                    title: e.title,
                    artist: e.show_title,
                    // Without a length in the feed, guess from the size at the usual quality.
                    secs: if e.secs > 0.0 { e.secs } else { e.size as f64 / 16000.0 },
                    lossless: false,
                    liked: false,
                    plays: 0,
                    album: i,
                    gain: None,
                });
            }
        }
        let place: HashMap<i64, usize> = lib.tracks.iter().enumerate().map(|(i, t)| (t.id, i)).collect();
        let mut q = self.db.prepare("select id,name from lists order by made desc, id desc")?;
        lib.lists = q.query_map([], |r| Ok(List { id: r.get(0)?, name: r.get(1)?, tracks: vec![] }))?.collect::<Result<_, _>>()?;
        let mut q = self.db.prepare("select list,track from list_tracks order by list,pos")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let (list, track): (i64, i64) = (r.get(0)?, r.get(1)?);
            if let (Some(l), Some(t)) = (lib.lists.iter_mut().find(|l| l.id == list), place.get(&track)) {
                l.tracks.push(*t);
            }
        }
        Ok(lib)
    }

    /// The shows followed, as records, with when they were last heard and added.
    fn shows(&self) -> rusqlite::Result<Vec<((i64, i64), Album)>> {
        let mut q = self.db.prepare(
            "select id,title,author,added,coalesce((select max(played) from progress p join episodes e on p.item='episode:'||e.id where e.show=s.id),0) from shows s",
        )?;
        q.query_map([], |r| {
            let key = format!("pod{}", r.get::<_, i64>(0)?);
            let look = self.get(&format!("look {key}"));
            let look: Option<(f32, u32)> = look.and_then(|l| l.split_once(' ').and_then(|(c, a)| Some((c.parse().ok()?, a.parse().ok()?))));
            let (cut, accent) = look.unwrap_or((0.5, art::PLAIN));
            let a = Album { key, kind: Kind::Show, title: r.get(1)?, artist: r.get(2)?, year: 0, tracks: vec![], cover: look.is_some(), cut, accent };
            Ok(((r.get(4)?, r.get(3)?), a))
        })?
        .collect()
    }

    /// Brings the database in line with the folders. Returns true if anything changed.
    pub fn scan(&mut self, tell: impl Fn(usize) + Sync) -> rusqlite::Result<bool> {
        let known: HashMap<String, i64> =
            self.db.prepare("select path,stamp from tracks where path not like 'youtube:%'")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        let mut found = Vec::new();
        let mut away = Vec::new();
        for f in self.folders() {
            // An unplugged drive must not wipe its songs.
            if Path::new(&f).is_dir() {
                walk(Path::new(&f), &mut found, 0);
            } else {
                away.push(f);
            }
        }
        let mut seen = HashSet::new();
        found.retain(|f| seen.insert(f.0.clone()));
        let fresh: Vec<_> = found.iter().filter(|(p, s)| known.get(&*p.to_string_lossy()) != Some(s)).cloned().collect();
        let gone: Vec<_> =
            known.keys().filter(|k| !seen.contains(Path::new(k)) && !away.iter().any(|a| Path::new(k).starts_with(a))).cloned().collect();
        if fresh.is_empty() && gone.is_empty() {
            return Ok(false);
        }

        let read = spread(&fresh, |(p, _)| read_tags(p), &tell);
        let mut covers: HashMap<String, PathBuf> = HashMap::new();
        let tx = self.db.transaction()?;
        for ((path, stamp), t) in fresh.iter().zip(read) {
            let Some(t) = t else { continue };
            // One record per album name and band; without a band, per folder.
            let home = path.parent().map(|p| p.to_string_lossy().to_lowercase()).unwrap_or_default();
            let mut h = DefaultHasher::new();
            (t.album.to_lowercase(), if t.band.is_empty() { home } else { t.band.to_lowercase() }).hash(&mut h);
            let mut key = format!("{:016x}", h.finish());
            if t.video {
                // Every video stands on its own.
                let mut h = DefaultHasher::new();
                path.hash(&mut h);
                key = format!("v{:016x}", h.finish());
            }
            let title = if t.video { &t.title } else { &t.album };
            let band = if t.band.is_empty() { &t.artist } else { &t.band };
            tx.execute(
                "insert or ignore into albums(key,title,artist,year,cover,cut,accent,added,kind) values(?,?,?,?,0,0.5,?,?,?)",
                params![key, title, band, t.year, art::PLAIN, now(), if t.video { "video" } else { "" }],
            )?;
            if t.band.is_empty() && !t.video {
                tx.execute("update albums set artist='Various artists' where key=? and artist<>?", params![key, t.artist])?;
            }
            tx.execute(
                "insert into tracks(path,stamp,title,artist,album,disc,no,secs,lossless) values(?1,?2,?3,?4,?5,?6,?7,?8,?9)
                 on conflict(path) do update set stamp=?2,title=?3,artist=?4,album=?5,disc=?6,no=?7,secs=?8,lossless=?9,gain=null,wave=null",
                params![path.to_string_lossy(), stamp, t.title, t.artist, key, t.disc, t.no, t.secs, t.lossless],
            )?;
            covers.entry(key).or_insert_with(|| path.clone());
        }
        for g in gone {
            tx.execute("delete from tracks where path=?", [g])?;
        }
        tx.execute("delete from albums where key not in (select album from tracks)", [])?;
        tx.commit()?;

        let covers: Vec<_> = covers.into_iter().collect();
        let dir = self.dir.join("art");
        let looks = spread(&covers, |(key, path)| look_of(key, path).and_then(|b| art::boil(&b, &dir, key)), &|_| {});
        let books = spread(&covers, |(key, path)| !key.starts_with('v') && (shows::is_book(path) || path.parent().is_some_and(shows::is_book)), &|_| {});
        for ((key, _), book) in covers.iter().zip(books) {
            if book {
                self.db.execute("update albums set kind='book' where key=?", [key])?;
            }
        }
        for ((key, _), look) in covers.iter().zip(looks) {
            if let Some(l) = look {
                self.db.execute("update albums set cover=1,cut=?,accent=? where key=?", params![l.cut, l.accent, key])?;
            }
        }
        Ok(true)
    }
}

/// A name the way it sorts: no capitals, no leading "the" or punctuation.
pub fn plain(s: &str) -> String {
    let s = s.to_lowercase();
    let s = s.trim_start_matches(|c: char| !c.is_alphanumeric());
    s.strip_prefix("the ").unwrap_or(s).to_string()
}

/// Video titles are often a whole sentence. The record gets the first part; the song keeps it all.
fn short(title: &str) -> String {
    let mut end = title.len();
    for cut in [" | ", " ｜ ", " // ", " • ", " — ", " – ", " - ", " [", " ("] {
        if title[..end].chars().count() <= 32 {
            break;
        }
        // A name in front of the first dash is often just the artist, so keep something of substance.
        if let Some(i) = title[..end].match_indices(cut).map(|m| m.0).find(|i| title[..*i].chars().count() >= 12) {
            end = i;
        }
    }
    title[..end].trim().to_string()
}

fn now() -> i64 {
    UNIX_EPOCH.elapsed().map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Runs `f` over everything on a few threads, keeping the order.
fn spread<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync, tell: &(impl Fn(usize) + Sync)) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::with_capacity(items.len()));
    let n = std::thread::available_parallelism().map_or(2, |n| n.get() / 2).clamp(1, 4);
    std::thread::scope(|s| {
        for _ in 0..n {
            s.spawn(|| {
                while let Some((i, x)) = Some(next.fetch_add(1, Relaxed)).and_then(|i| Some((i, items.get(i)?))) {
                    let r = f(x);
                    let mut d = done.lock().unwrap();
                    d.push((i, r));
                    let count = d.len();
                    drop(d);
                    if count % 8 == 0 || count == items.len() {
                        tell(count);
                    }
                }
            });
        }
    });
    let mut d = done.into_inner().unwrap();
    d.sort_by_key(|x| x.0);
    d.into_iter().map(|x| x.1).collect()
}

fn walk(dir: &Path, out: &mut Vec<(PathBuf, i64)>, depth: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let Ok(kind) = e.file_type() else { continue };
        let p = e.path();
        if kind.is_dir() {
            if depth < 12 {
                walk(&p, out, depth + 1);
            }
        } else if p.extension().and_then(|e| e.to_str()).is_some_and(|e| KINDS.contains(&e.to_lowercase().as_str())) {
            let stamp = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs() as i64);
            out.push((p, stamp));
        }
    }
}

/// "03 - Title" or "3. Title" to number and title.
fn split_number(stem: &str) -> (u32, &str) {
    let digits = stem.bytes().take_while(u8::is_ascii_digit).count();
    let rest = stem[digits..].trim_start_matches([' ', '.', '-', '_', ')']);
    if digits == 0 || digits > 3 || rest.is_empty() || rest.len() == stem.len() - digits {
        return (0, stem);
    }
    (stem[..digits].parse().unwrap_or(0), rest)
}

fn read_tags(path: &Path) -> Option<Tags> {
    let film = path.extension().and_then(|e| e.to_str()).is_some_and(|e| FILMS.contains(&e.to_lowercase().as_str()));
    if let Some(i) = film.then(|| video::probe(path)).flatten().filter(|i| i.video) {
        let mut t = tags_of(path).unwrap_or_default();
        if t.title.is_empty() {
            t.title = path.file_stem()?.to_str()?.to_string();
        }
        if t.artist.is_empty() || t.artist == "Unknown artist" {
            t.artist = path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("Video").to_string();
        }
        return Some(Tags { secs: if i.secs > 0.0 { i.secs } else { t.secs }, lossless: false, video: true, band: String::new(), ..t });
    }
    // A film Deadwax can't show may still be a song in a film's clothes.
    if film && !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4")) {
        return None;
    }
    tags_of(path)
}

/// The picture for a record: its cover, or a moment from the video.
fn look_of(key: &str, path: &Path) -> Option<Vec<u8>> {
    if !key.starts_with('v') {
        return find_cover(path);
    }
    let at = video::probe(path).map_or(0.0, |i| i.secs * 0.2);
    let img = video::still(path, at, 1280)?;
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Jpeg).ok()?;
    Some(out.into_inner())
}

fn tags_of(path: &Path) -> Option<Tags> {
    let file = Probe::open(path).ok()?.guess_file_type().ok()?.read().map_err(|e| eprintln!("{}: {e}", path.display())).ok()?;
    let p = file.properties();
    let ext = path.extension()?.to_str()?.to_lowercase();
    let mut t = Tags {
        secs: p.duration().as_secs_f64(),
        lossless: matches!(ext.as_str(), "flac" | "wav") || (ext == "m4a" && p.bit_depth().is_some()),
        ..Default::default()
    };
    if let Some(tag) = file.primary_tag().or_else(|| file.first_tag()) {
        let s = |v: Option<std::borrow::Cow<str>>| v.map(|v| v.trim().to_string()).unwrap_or_default();
        t.title = s(tag.title());
        t.artist = s(tag.artist());
        t.album = s(tag.album());
        t.band = tag.get_string(ItemKey::AlbumArtist).unwrap_or_default().trim().to_string();
        t.year = tag.date().map_or(0, |d| d.year as i32);
        t.disc = tag.disk().unwrap_or(0);
        t.no = tag.track().unwrap_or(0);
    }
    // Untagged files still say a lot: "Artist - Album/3. Title.wav".
    let folder = path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("Music");
    let (by, record) = folder.split_once(" - ").unwrap_or(("", folder));
    if t.title.is_empty() {
        let (no, name) = split_number(path.file_stem()?.to_str()?);
        t.title = name.to_string();
        if t.no == 0 {
            t.no = no;
        }
    }
    if t.album.is_empty() {
        t.album = record.trim().to_string();
    }
    if t.artist.is_empty() {
        t.artist = if !t.band.is_empty() {
            t.band.clone()
        } else if by.is_empty() {
            "Unknown artist".into()
        } else {
            by.trim().into()
        };
    }
    Some(t)
}

/// A picture inside the file, else the best looking name in the folder.
fn find_cover(path: &Path) -> Option<Vec<u8>> {
    if let Ok(f) = lofty::read_from_path(path) {
        if let Some(p) = f.tags().iter().flat_map(|t| t.pictures()).next() {
            return Some(p.data().to_vec());
        }
    }
    let mut best: Option<(u8, PathBuf)> = None;
    for e in std::fs::read_dir(path.parent()?).ok()?.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_lowercase();
        if ![".jpg", ".jpeg", ".png", ".webp"].iter().any(|x| name.ends_with(x)) {
            continue;
        }
        let rank = match &name {
            n if n.starts_with("cover") => 0,
            n if n.starts_with("folder") => 1,
            n if n.contains("front") => 2,
            _ => 3,
        };
        if best.as_ref().is_none_or(|b| rank < b.0) {
            best = Some((rank, p));
        }
    }
    std::fs::read(best?.1).ok()
}

/// Where everything is kept, and whether that is from before the app was called Deadwax.
pub fn place() -> (PathBuf, bool) {
    if let Some(d) = std::env::var_os("RSIFY_DATA") {
        return (d.into(), false);
    }
    let home = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default());
    let old = home.join("rsify");
    if old.join("library.db").is_file() { (old, true) } else { (home.join("Deadwax"), false) }
}

#[cfg(test)]
mod tests {
    use super::split_number;
    #[test]
    fn video_titles_get_shorter() {
        for (long, want) in [
            ("Music for Work — Deep Focus Mix for Programming, Coding", "Music for Work"),
            ("Deep Focus Music | ZEN Mode Flow for Calm Productivity", "Deep Focus Music"),
            ("Me at the zoo", "Me at the zoo"),
            ("Bicep - Glue", "Bicep - Glue"),
            ("Bicep - Live from somewhere quite far away (2021)", "Bicep - Live from somewhere quite far away"),
        ] {
            assert_eq!(super::short(long), want);
        }
    }

    #[test]
    fn numbers_come_off_file_names() {
        assert_eq!(split_number("3. Demise (Interlude)"), (3, "Demise (Interlude)"));
        assert_eq!(split_number("01 Vacancy"), (1, "Vacancy"));
        assert_eq!(split_number("99problems"), (0, "99problems"));
        assert_eq!(split_number("1999"), (0, "1999"));
    }
}
