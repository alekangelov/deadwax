#![cfg_attr(not(feature = "drive"), windows_subsystem = "windows")]
mod art;
#[cfg(feature = "drive")]
mod drive;
mod cast;
mod deck;
mod library;
mod media;
mod pages;
mod player;
#[allow(dead_code)]
mod shows;
mod sound;
mod remote;
mod spotify;
mod titles;
mod tray;
mod update;
#[allow(dead_code)]
mod video;
mod wave;
mod words;
mod youtube;

use library::{Kind, Library, Store};
use pages::{Pages, Place, go};
use player::{Cmd, Event, Next, Player};
use slint::{Color, ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel, winit_030::WinitWindowAccessor};
use std::{
    cell::RefCell,
    collections::HashSet,
    path::PathBuf,
    rc::Rc,
    sync::mpsc::{Sender, channel},
    time::Duration,
};

slint::include_modules!();

type Pixels = SharedPixelBuffer<Rgba8Pixel>;

#[derive(Clone, Copy, PartialEq)]
enum Pic {
    Spine,
    Big,
    /// Anything on a library page; its key says where it goes.
    Card,
}

/// Work for the picture thread.
enum Order {
    Big(String, PathBuf),
    Card { key: String, path: PathBuf, side: u32 },
    Reel { key: String, parts: Vec<(PathBuf, f32)>, size: (u32, u32) },
    Spine { key: String, path: Option<PathBuf>, plain: [u8; 3], size: (u32, u32), scale: f32, title: f32 },
}

struct State {
    app: slint::Weak<App>,
    store: Store,
    lib: Library,
    titles: titles::Titles,
    player: Player,
    recs: Rc<VecModel<Rec>>,
    songs: Rc<VecModel<Song>>,
    /// Songs picked by hand, then the record (or whatever) that is playing underneath.
    queue: Vec<usize>,
    ctx: Vec<usize>,
    ctx_at: usize,
    ctx_name: String,
    /// What the songs came from, as the library pages name things.
    ctx_id: String,
    shuffle: bool,
    repeat: bool,
    cur: Option<usize>,
    /// Restored from last time but not opened yet: where to start it.
    cold: Option<f64>,
    playing: bool,
    /// Where the current song was started, shown until the speakers report in.
    from: f64,
    counted: bool,
    past: Vec<usize>,
    /// Requests for the picture thread, and what is on its way.
    pics: Sender<Order>,
    asked: HashSet<String>,
    /// Spines with any picture, and those whose picture is the right size.
    held: HashSet<usize>,
    spines: HashSet<usize>,
    spine_size: (u32, u32),
    bigs: Vec<(String, Image)>,
    thumbs: Vec<(String, Image)>,
    hits: Vec<Found>,
    pages: Pages,
    desk: deck::Desk,
    casts: cast::Casts,
    far: remote::Far,
    /// Listening time not written down yet, and when it was last counted.
    heard_for: f64,
    heard_at: std::time::Instant,
    /// What is typed in the search box, and what YouTube found for it.
    typed: String,
    /// The last thing looked for on the web was podcasts.
    looking: bool,
    videos: Vec<youtube::Video>,
    stills: Vec<(String, Image)>,
    ticker: Timer,
    wave: wave::Wave,
    media: media::Media,
    light: bool,
    /// A song is being measured for its loudness.
    weighing: bool,
    /// Close, then come straight back in the other mode.
    restart: bool,
    /// How the window was when it went down to the clock.
    maximized: bool,
}

#[derive(Clone, Copy)]
enum Found {
    Song(usize),
    Record(usize),
    List(i64),
    Artist(usize),
    /// Look on YouTube, open the pasted link, or play one of the videos found.
    Look,
    Link,
    Video(usize),
    /// Look for podcasts, follow the feed pasted, or one of the shows found.
    Shows,
    Feed,
    Show(usize),
}

thread_local!(static STATE: RefCell<Option<State>> = const { RefCell::new(None) });

fn with<R>(f: impl FnOnce(&mut State, &App) -> R) -> Option<R> {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let s = s.as_mut()?;
        let app = s.app.upgrade()?;
        Some(f(s, &app))
    })
}

fn clock(secs: f64) -> String {
    let s = secs.max(0.0) as i64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn count(n: usize, one: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") }
}

/// A dark colour of its own for a record without a cover.
fn tint(key: &str) -> Color {
    let n = key.bytes().fold(7u32, |n, b| n.wrapping_mul(31).wrapping_add(b as u32));
    Color::from_hsva((n % 360) as f32, 0.55, 0.36, 1.0)
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

impl State {
    fn picture(&self, key: &str, kind: &str) -> PathBuf {
        self.store.dir.join("art").join(format!("{key}.{kind}.jpg"))
    }

    fn rec(&self, i: usize) -> Rec {
        let a = &self.lib.albums[i];
        let lay = self.titles.lay(&a.title, &a.artist);
        let mins = (a.tracks.iter().map(|t| self.lib.tracks[*t].secs).sum::<f64>() / 60.0).round() as i64;
        let year = if a.year > 0 { format!(" · {}", a.year) } else { String::new() };
        let video = a.tracks.first().is_some_and(|t| youtube::of(&self.lib.tracks[*t].path).is_some());
        let long = if mins >= 60 { format!("{} hr {} min", mins / 60, mins % 60) } else { format!("{} min", mins.max(1)) };
        Rec {
            key: a.key.as_str().into(),
            title: a.title.as_str().into(),
            artist: a.artist.as_str().into(),
            lines: model(lay.lines.into_iter().map(SharedString::from).collect()),
            k: lay.k,
            title_len: lay.title,
            spine_len: lay.spine,
            line: format!("{}{year}", a.artist).into(),
            meta: if a.kind == Kind::Show {
                format!("Podcast · {}", count(a.tracks.len(), "episode"))
            } else if a.kind == Kind::Book {
                format!("{} · {long}", a.artist)
            } else if a.kind == Kind::Video {
                format!("{} · Video · {long}", a.artist)
            } else if video { format!("{} · YouTube · {long}", a.artist) } else { format!("{}{year} · {} · {long}", a.artist, count(a.tracks.len(), "song")) }.into(),
            video,
            songs: a.tracks.len() as i32,
            has_cover: a.cover,
            strip: Image::default(),
            cut: a.cut,
            tint: tint(&a.key),
            live: self.cur.is_some_and(|c| self.lib.tracks[c].album == i),
        }
    }

    fn thumb(&mut self, album: usize) -> Image {
        let a = &self.lib.albums[album];
        if !a.cover {
            return Image::default();
        }
        if let Some(t) = self.thumbs.iter().find(|t| t.0 == a.key) {
            return t.1.clone();
        }
        let key = a.key.clone();
        let img = art::load(&self.picture(&key, "t")).map(Image::from_rgba8_premultiplied).unwrap_or_default();
        self.thumbs.push((key, img.clone()));
        if self.thumbs.len() > 96 {
            self.thumbs.remove(0);
        }
        img
    }

    fn song(&mut self, t: usize, no: usize, thumb: bool) -> Song {
        let img = if thumb { self.thumb(self.lib.tracks[t].album) } else { Image::default() };
        let x = &self.lib.tracks[t];
        Song {
            id: x.id as i32,
            no: no.to_string().into(),
            title: x.title.as_str().into(),
            artist: x.artist.as_str().into(),
            len: clock(x.secs).into(),
            plays: if x.plays == 0 { "".into() } else { count(x.plays as usize, "play").into() },
            plays_n: x.plays.to_string().into(),
            share: 0.0,
            album: self.lib.albums[x.album].title.as_str().into(),
            liked: x.liked,
            live: self.cur == Some(t),
            thumb: img,
            tint: tint(&self.lib.albums[x.album].key),
        }
    }

    /// Puts the library on the shelf, keeping the open record open.
    fn shelve(&mut self, app: &App, lib: Library) {
        let sel = self.lib.albums.get(app.get_sel() as usize).map(|a| a.key.clone());
        let id = |s: &Self, t: &usize| s.lib.tracks[*t].id;
        let (cur, queue, ctx) = (
            self.cur.map(|c| id(self, &c)),
            self.queue.iter().map(|t| id(self, t)).collect::<Vec<_>>(),
            self.ctx.iter().map(|t| id(self, t)).collect::<Vec<_>>(),
        );
        self.lib = lib;
        let find = |s: &Self, id: &i64| s.lib.tracks.iter().position(|t| t.id == *id);
        self.cur = cur.and_then(|c| find(self, &c));
        self.queue = queue.iter().filter_map(|t| find(self, t)).collect();
        self.ctx = ctx.iter().filter_map(|t| find(self, t)).collect();
        self.ctx_at = self.cur.and_then(|c| self.ctx.iter().position(|t| *t == c)).unwrap_or(0);
        self.past.clear();
        self.spines.clear();
        self.held.clear();
        self.asked.clear();
        self.recs.set_vec((0..self.lib.albums.len()).map(|i| self.rec(i)).collect::<Vec<_>>());
        let i = sel.and_then(|k| self.lib.albums.iter().position(|a| a.key == k)).unwrap_or(0) as i32;
        app.set_sel(i);
        app.set_prev_sel(i);
        app.set_big(Image::default());
        if !self.lib.albums.is_empty() {
            self.open_record(app, i as usize);
        }
        self.show_spines(app, app.get_first(), app.get_slots());
        self.show_now(app, false);
        self.pages.cards.clear();
        self.fill(app);
    }

    /// Paints the spines in view and a few either side, and lets go of the rest.
    fn show_spines(&mut self, app: &App, first: i32, n: i32) {
        if app.global::<Now>().get_mini() {
            return;
        }
        let size = Self::spine_size(app);
        if size != self.spine_size {
            // The window changed height. Old pictures stay up, stretched, until the new ones arrive.
            self.spine_size = size;
            self.spines.clear();
        }
        let want = (first - 6).max(0) as usize..((first + n + 6).max(0) as usize).min(self.lib.albums.len());
        for i in self.held.iter().copied().filter(|i| !want.contains(i)).collect::<Vec<_>>() {
            self.held.remove(&i);
            self.spines.remove(&i);
            if let Some(mut r) = self.recs.row_data(i) {
                r.strip = Image::default();
                self.recs.set_row_data(i, r);
            }
        }
        for i in want {
            if !self.spines.contains(&i) {
                self.ask(Pic::Spine, i);
            }
        }
    }

    fn spine_size(app: &App) -> (u32, u32) {
        let s = app.window().scale_factor();
        ((60.0 * s).round() as u32, (app.get_spine_height().max(1.0) * s).round() as u32)
    }

    fn ask(&mut self, kind: Pic, i: usize) {
        let a = &self.lib.albums[i];
        let key = a.key.clone();
        let ext = if kind == Pic::Big { "b" } else { "s" };
        if !self.asked.insert(format!("{key}{ext}")) {
            return;
        }
        let path = self.picture(&key, ext);
        let _ = self.pics.send(match kind {
            Pic::Big => Order::Big(key, path),
            Pic::Card => return,
            Pic::Spine => {
                let c = tint(&key).to_argb_u8();
                Order::Spine {
                    path: a.cover.then_some(path),
                    plain: [c.red, c.green, c.blue],
                    size: self.spine_size,
                    scale: self.app.upgrade().map_or(1.0, |a| a.window().scale_factor()),
                    title: self.recs.row_data(i).map_or(300.0, |r| r.spine_len),
                    key,
                }
            }
        });
    }

    fn got(&mut self, app: &App, kind: Pic, key: String, px: Option<Pixels>) {
        if kind == Pic::Card {
            return self.got_card(app, key, px);
        }
        let ext = if kind == Pic::Big { "b" } else { "s" };
        self.asked.remove(&format!("{key}{ext}"));
        let (Some(px), Some(i)) = (px, self.lib.albums.iter().position(|a| a.key == key)) else { return };
        let fits = (px.width(), px.height()) == self.spine_size;
        let img = Image::from_rgba8_premultiplied(px);
        match kind {
            Pic::Spine => {
                let (first, n) = (app.get_first(), app.get_slots());
                if (first - 6..first + n + 6).contains(&(i as i32)) {
                    if let Some(mut r) = self.recs.row_data(i) {
                        r.strip = img;
                        self.recs.set_row_data(i, r);
                        self.held.insert(i);
                    }
                    if fits {
                        self.spines.insert(i);
                    } else {
                        self.ask(Pic::Spine, i);
                    }
                }
            }
            Pic::Card => {}
            Pic::Big => {
                self.keep_big(app, key, img.clone());
                if app.get_sel() == i as i32 {
                    app.set_big(img.clone());
                }
                if self.cur.is_some_and(|c| self.lib.tracks[c].album == i) {
                    app.set_art(img);
                }
            }
        }
    }

    /// Full-size covers are the heaviest thing in memory, so only a handful stay.
    fn keep_big(&mut self, app: &App, key: String, img: Image) {
        self.bigs.retain(|b| b.0 != key);
        self.bigs.push((key, img));
        if self.bigs.len() > if self.light { 2 } else { 3 } {
            let open = self.lib.albums.get(app.get_sel() as usize).map(|a| a.key.clone());
            let live = self.cur.map(|c| self.lib.albums[self.lib.tracks[c].album].key.clone());
            let last = self.bigs.len() - 1;
            if let Some(i) = self.bigs[..last].iter().position(|b| Some(&b.0) != open.as_ref() && Some(&b.0) != live.as_ref()) {
                self.bigs.remove(i);
            }
        }
    }

    fn big(&mut self, i: usize) -> Image {
        let key = &self.lib.albums[i].key;
        if let Some(b) = self.bigs.iter().find(|b| b.0 == *key) {
            return b.1.clone();
        }
        if self.lib.albums[i].cover {
            self.ask(Pic::Big, i);
        }
        Image::default()
    }

    fn open_record(&mut self, app: &App, i: usize) {
        let img = self.big(i);
        app.set_big(img);
        let tracks = self.lib.albums[i].tracks.clone();
        let rows: Vec<Song> = tracks.iter().enumerate().map(|(n, t)| self.song(*t, n + 1, false)).collect();
        self.songs.set_vec(rows);
    }

    fn upcoming(&self) -> Option<usize> {
        if let Some(q) = self.queue.first() {
            return Some(*q);
        }
        self.ctx.get(self.ctx_at + 1).or(if self.repeat { self.ctx.first() } else { None }).copied()
    }

    /// Where the current song is, in seconds.
    fn at(&self) -> f64 {
        let id = self.cur.map(|c| self.lib.tracks[c].id);
        self.cold.or(self.player.position().filter(|p| Some(p.0) == id).map(|p| p.1)).unwrap_or(self.from)
    }

    fn seek_to(&mut self, app: &App, at: f64) {
        if self.far.on {
            return self.far_press(app, "seek", at);
        }
        let Some(c) = self.cur else { return };
        let secs = self.lib.tracks[c].secs;
        let at = at.clamp(0.0, (secs - 0.5).max(0.0));
        if self.cold.is_some() {
            self.cold = Some(at);
        } else {
            self.player.send(Cmd::Seek(at));
            self.film_seek(at);
        }
        app.set_pos(if secs > 0.0 { (at / secs) as f32 } else { 0.0 });
        app.set_at(clock(at).into());
        self.follow(app, at);
        self.cast_tick(app, at);
    }

    /// Autoplay: when the list is at its end, songs that fit follow.
    fn carry_on(&mut self) {
        let Some(c) = self.cur.filter(|c| self.desk.tune.autoplay && !self.spoken(*c) && !self.repeat && self.queue.is_empty()) else { return };
        if self.ctx_at + 1 < self.ctx.len() {
            return;
        }
        let recent: HashSet<usize> = self.past.iter().rev().take(30).chain(&self.ctx).copied().collect();
        let more: Vec<usize> = self.mix_from(c, 120).into_iter().filter(|t| !recent.contains(t)).take(20).collect();
        if !more.is_empty() {
            self.ctx = std::iter::once(c).chain(more).collect();
            self.ctx_at = 0;
            self.ctx_name = "songs that fit".into();
        }
    }

    fn line_up(&mut self) {
        self.carry_on();
        let speaks = self.cur.is_some_and(|c| self.spoken(c));
        // Between talk and music the settings differ, so those don't roll into each other.
        let next = self.upcoming().filter(|t| self.spoken(*t) == speaks).map(|t| {
            let (x, c) = (&self.lib.tracks[t], self.cur);
            let row = &self.lib.albums[x.album].tracks;
            let at = |t: Option<usize>| t.and_then(|t| row.iter().position(|r| *r == t));
            let together = speaks || matches!((at(c), at(Some(t))), (Some(a), Some(b)) if b == a + 1);
            Next { id: x.id, path: x.path.clone(), gain: self.gain(t), together }
        });
        self.player.send(Cmd::Next(next));
        self.measure();
    }

    /// Moves the bookkeeping on to `t`, which is what `upcoming` said.
    fn step(&mut self, t: usize) {
        if let Some(c) = self.cur {
            self.past.push(c);
            if self.past.len() > 60 {
                self.past.remove(0);
            }
        }
        if self.queue.first() == Some(&t) {
            self.queue.remove(0);
        } else if let Some(i) = (self.ctx_at + 1..self.ctx.len()).chain(0..self.ctx.len()).find(|i| self.ctx[*i] == t) {
            self.ctx_at = i;
        }
    }

    fn start(&mut self, app: &App, t: usize, at: f64) {
        self.far_leave(app);
        self.remember();
        let at = if at == 0.0 { self.resume(t) } else { at };
        self.cold = None;
        self.from = at;
        self.playing = true;
        self.counted = false;
        self.cur = Some(t);
        self.apply_sound();
        let x = &self.lib.tracks[t];
        self.player.send(Cmd::Play { id: x.id, path: x.path.clone(), at, paused: false, gain: self.gain(t) });
        let web = youtube::of(&self.lib.tracks[t].path).is_some();
        let far = shows::of(&self.lib.tracks[t].path).is_some();
        app.set_note(if web { "Getting it from YouTube…" } else if far { "Getting the episode…" } else { "" }.into());
        self.line_up();
        self.show_now(app, true);
        self.tick(app);
    }

    /// Sets what the player goes through, starting at the `n`th.
    fn place_ctx(&mut self, tracks: Vec<usize>, n: usize, name: &str, id: &str) {
        self.past.extend(self.cur);
        let speaks = tracks.get(n).is_some_and(|t| self.spoken(*t));
        self.ctx = tracks;
        self.ctx_at = n;
        self.ctx_name = name.into();
        self.ctx_id = id.into();
        if self.shuffle && !speaks {
            self.mix();
        }
    }

    fn play_record(&mut self, app: &App, album: usize, n: usize) {
        let tracks = self.lib.albums[album].tracks.clone();
        let Some(&t) = tracks.get(n) else { return };
        if self.cur == Some(t) && self.cold.is_none() {
            return self.toggle(app);
        }
        let (name, id) = (self.lib.albums[album].title.clone(), format!("r:{}", self.lib.albums[album].key));
        self.place_ctx(tracks, n, &name, &id);
        self.start(app, t, 0.0);
    }

    /// Shuffles what is left after the current song.
    fn mix(&mut self) {
        let Some(&now) = self.ctx.get(self.ctx_at) else { return };
        self.ctx.remove(self.ctx_at);
        let mut n = std::time::UNIX_EPOCH.elapsed().map_or(1, |d| d.as_nanos() as u64) | 1;
        for i in (1..self.ctx.len()).rev() {
            n ^= n << 13;
            n ^= n >> 7;
            n ^= n << 17;
            self.ctx.swap(i, (n % (i as u64 + 1)) as usize);
        }
        self.ctx.insert(0, now);
        self.ctx_at = 0;
    }

    fn flip_shuffle(&mut self, app: &App) {
        if self.far.on {
            return self.far_press(app, "shuffle", 0.0);
        }
        self.shuffle = !self.shuffle;
        if self.shuffle {
            self.mix();
        } else if let Some(&now) = self.ctx.get(self.ctx_at) {
            // Back to the order it came in.
            let own = self.songs_of(&self.ctx_id.clone()).0;
            if own.contains(&now) {
                self.ctx = own;
            } else {
                self.ctx.sort();
            }
            self.ctx_at = self.ctx.iter().position(|t| *t == now).unwrap_or(0);
        }
        app.set_shuffle(self.shuffle);
        self.line_up();
        self.show_queue(app);
    }

    fn toggle(&mut self, app: &App) {
        if self.far.on {
            return self.far_press(app, "toggle", 0.0);
        }
        let Some(c) = self.cur else {
            if !self.lib.albums.is_empty() {
                self.play_record(app, app.get_sel() as usize, 0);
            }
            return;
        };
        if let Some(at) = self.cold {
            return self.start(app, c, at);
        }
        self.remember();
        self.playing = !self.playing;
        self.player.send(Cmd::Pause(!self.playing));
        self.film(app);
        app.set_playing(self.playing);
        self.tick(app);
    }

    /// Stops and lets go of what is playing, because it is about to go away.
    fn hush(&mut self, app: &App) {
        self.player.send(Cmd::Pause(true));
        self.playing = false;
        self.cold = None;
        self.cur = None;
        app.set_note("".into());
        self.ticker.stop();
    }

    fn next(&mut self, app: &App) {
        if self.far.on {
            return self.far_press(app, "next", 0.0);
        }
        if let Some(at) = self.chapter_step(1) {
            return self.seek_to(app, at);
        }
        if let Some(t) = self.upcoming() {
            self.step(t);
            self.start(app, t, 0.0);
        }
    }

    fn prev(&mut self, app: &App) {
        if self.far.on {
            return self.far_press(app, "prev", 0.0);
        }
        let at = self.cold.or(self.player.position().map(|p| p.1)).unwrap_or(0.0);
        let Some(c) = self.cur else { return };
        if let Some(at) = self.chapter_step(-1) {
            return self.seek_to(app, at);
        }
        match if at > 3.0 { None } else { self.past.pop() } {
            Some(t) => {
                if let Some(i) = self.ctx.iter().position(|x| *x == t) {
                    self.ctx_at = i;
                }
                self.start(app, t, 0.0)
            }
            // A touch in, so that something spoken really starts over.
            None => self.start(app, c, 0.001),
        }
    }

    fn heard(&mut self, app: &App, e: Event) {
        match e {
            Event::Started(id) => {
                let Some(t) = self.lib.tracks.iter().position(|t| t.id == id) else { return };
                self.cur.inspect(|c| self.finish(*c));
                self.step(t);
                self.cur = Some(t);
                self.from = 0.0;
                self.counted = false;
                self.apply_sound();
                self.line_up();
                self.show_now(app, true);
            }
            Event::Ended => {
                self.cur.inspect(|c| self.finish(*c));
                let sleepy = self.desk.sleep == deck::Sleep::EndOfSong;
                if sleepy {
                    self.desk.sleep = deck::Sleep::Off;
                }
                if sleepy {
                    app.global::<Now>().set_sleep("".into());
                } else if let Some(t) = self.upcoming() {
                    self.step(t);
                    return self.start(app, t, 0.0);
                }
                self.playing = false;
                self.cold = Some(0.0);
                self.show_now(app, false);
                self.tick(app);
            }
            Event::Ready => app.set_note("".into()),
            Event::Faded => {
                self.playing = false;
                app.set_playing(false);
                self.remember();
                self.film(app);
                self.tick(app);
            }
            Event::Failed(id, Some(why)) => {
                // Something from the web: remember the place, so play tries again from there.
                let at = self.player.position().filter(|p| p.0 == id).map_or(self.from, |p| p.1);
                app.set_note(why.into());
                self.playing = false;
                self.cold = Some(at);
                self.show_now(app, false);
                self.tick(app);
            }
            Event::Failed(id, None) => {
                let name = self.lib.tracks.iter().find(|t| t.id == id).map_or("That song", |t| &t.title);
                app.set_note(format!("Can’t play {name}. The file may be damaged, moved or protected.").into());
                self.playing = false;
                self.cold = Some(0.0);
                self.show_now(app, false);
                self.tick(app);
            }
            Event::NoDevice => {
                self.cold = self.player.position().map(|p| p.1).or(Some(0.0));
                self.playing = false;
                app.set_playing(false);
                app.set_note("No speakers or headphones found.".into());
                self.tick(app);
            }
        }
    }

    /// The clock only runs while something plays.
    fn tick(&mut self, app: &App) {
        self.show_time(app);
        if self.playing || self.far_playing() {
            self.ticker.start(TimerMode::Repeated, Duration::from_millis(if self.light { 1000 } else { 250 }), || {
                with(|s, app| {
                    let look = app.global::<Look>();
                    look.set_beat((look.get_beat() + 1) % 1000);
                    s.show_time(app);
                });
            });
        } else {
            self.ticker.stop();
            self.remember();
            self.fill_cast(app);
            self.save();
        }
    }

    fn show_time(&mut self, app: &App) {
        self.media.show(app);
        tray::tell(app);
        if self.far.on {
            return self.far_time(app);
        }
        let gone = self.heard_at.elapsed().as_secs_f64();
        self.heard_at = std::time::Instant::now();
        if self.playing && gone < 3.0 {
            self.heard_for += gone;
        }
        if self.heard_for > if self.playing { 60.0 } else { 1.0 } {
            self.store.listened(std::mem::take(&mut self.heard_for));
        }
        let Some(c) = self.cur else { return };
        let (id, secs, album) = (self.lib.tracks[c].id, self.lib.tracks[c].secs, self.lib.tracks[c].album);
        let at = self.cold.or(self.player.position().filter(|p| p.0 == id).map(|p| p.1)).unwrap_or(self.from).min(secs);
        app.set_pos(if secs > 0.0 { (at / secs) as f32 } else { 0.0 });
        app.set_at(clock(at).into());
        app.set_left(format!("-{}", clock(secs - at.floor())).into());
        self.wave_song(app, c, if secs > 0.0 { at / secs } else { 0.0 });
        self.follow(app, at);
        self.cast_tick(app, at);
        self.film(app);
        let Some(c) = self.cur else { return };
        if self.playing && !self.counted && (at > 30.0 || at > secs * 0.5) {
            self.counted = true;
            self.lib.tracks[c].plays += 1;
            self.store.count_play(id, &self.lib.albums[album].key);
            self.refresh_song(app, c);
        }
    }

    /// Redraws one song wherever it is listed.
    fn refresh_song(&mut self, app: &App, t: usize) {
        let id = self.lib.tracks[t].id as i32;
        if let Some(i) = self.songs.iter().position(|s| s.id == id) {
            let s = self.song(t, i + 1, false);
            self.songs.set_row_data(i, s);
        }
        if self.cur == Some(t) {
            let s = self.song(t, 0, true);
            app.set_now(s);
        }
    }

    fn show_now(&mut self, app: &App, fresh: bool) {
        if self.far.on {
            return self.far_show(app);
        }
        app.global::<Now>().set_spotify(false);
        app.set_playing(self.playing);
        app.set_has_now(self.cur.is_some());
        let Some(c) = self.cur else {
            app.set_now_rec(-1);
            app.global::<Now>().set_full("".into());
            self.film(app);
            return self.show_queue(app);
        };
        self.show_marks(app);
        self.show_words(app);
        let album = self.lib.tracks[c].album;
        let was = app.get_now_rec();
        app.set_lossless(self.lib.tracks[c].lossless);
        let s = self.song(c, 0, true);
        app.set_now(s);
        app.set_now_cover(self.lib.albums[album].cover);
        if was != album as i32 || !fresh {
            let art = self.big(album);
            if fresh && was >= 0 {
                app.set_art_old(app.get_art());
                app.set_art_flip(!app.get_art_flip());
            }
            app.set_art(art);
            app.set_now_rec(album as i32);
            let c = self.lib.albums[album].accent.to_be_bytes();
            app.set_accent(Color::from_rgb_u8(c[1], c[2], c[3]));
            for i in 0..self.recs.row_count() {
                let Some(mut r) = self.recs.row_data(i) else { continue };
                if r.live != (i == album) {
                    r.live = i == album;
                    self.recs.set_row_data(i, r);
                }
            }
        }
        for i in 0..self.songs.row_count() {
            let Some(mut s) = self.songs.row_data(i) else { continue };
            let live = s.id == self.lib.tracks[c].id as i32;
            if s.live != live {
                s.live = live;
                self.songs.set_row_data(i, s);
            }
        }
        self.show_queue(app);
        self.show_time(app);
        self.mark_live(app);
        self.fill_cast(app);
    }

    fn show_queue(&mut self, app: &App) {
        if self.far.on {
            return ();
        }
        let q: Vec<Song> = self.queue.clone().into_iter().map(|t| self.song(t, 0, true)).collect();
        app.set_queue(model(q));
        let rest: Vec<usize> = self.ctx.iter().skip(self.ctx_at + 1).take(12).copied().collect();
        let rest: Vec<Song> = rest.into_iter().map(|t| self.song(t, 0, true)).collect();
        app.set_later(model(rest));
        app.set_later_from(self.ctx_name.as_str().into());
    }

    fn show_folders(&self, app: &App) {
        app.set_folders(model(self.store.folders().into_iter().map(SharedString::from).collect()));
    }

    /// The change in loudness for a song, when that is switched on and known.
    fn gain(&self, t: usize) -> Option<f32> {
        self.lib.tracks[t].gain.filter(|_| self.desk.tune.even && !self.spoken(t))
    }

    /// Finds out how loud this song and the next are, one at a time, off to the side.
    fn measure(&mut self) {
        if !self.desk.tune.even || self.weighing {
            return;
        }
        let want = |t: &usize| self.lib.tracks[*t].gain.is_none() && !self.spoken(*t) && youtube::of(&self.lib.tracks[*t].path).is_none();
        let Some(t) = self.cur.into_iter().chain(self.upcoming()).find(want) else { return };
        let (id, path) = (self.lib.tracks[t].id, self.lib.tracks[t].path.clone());
        self.weighing = true;
        std::thread::spawn(move || {
            // Silence and the unreadable stay as they are.
            let gain = player::measure(&path).unwrap_or(0.0);
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, _| {
                    s.weighing = false;
                    s.store.set_gain(id, gain);
                    if let Some(t) = s.lib.tracks.iter_mut().find(|t| t.id == id) {
                        t.gain = Some(gain);
                    }
                    if s.desk.tune.even {
                        s.player.send(Cmd::Gain(id, Some(gain)));
                    }
                    s.measure();
                });
            });
        });
    }

    fn save(&self) {
        let ids = |v: &[usize]| v.iter().map(|t| self.lib.tracks[*t].id.to_string()).collect::<Vec<_>>().join(" ");
        self.store.set("queue", &ids(&self.queue));
        self.store.set("shuffle", if self.shuffle { "1" } else { "" });
        self.store.set("repeat", if self.repeat { "1" } else { "" });
        let Some(c) = self.cur else { return };
        let at = self.cold.or(self.player.position().map(|p| p.1)).unwrap_or(0.0);
        self.store.set("now", &format!("{} {at:.1}", self.lib.tracks[c].id));
        self.store.set("around", &ids(&self.ctx));
        self.store.set("around_name", &self.ctx_name);
        self.store.set("around_id", &self.ctx_id);
    }

    /// Picks up where the last session stopped, paused, without touching the sound device.
    fn restore(&mut self, app: &App) {
        if let Some(v) = self.store.get("volume").and_then(|v| v.parse().ok()) {
            app.set_volume(v);
        }
        self.player.volume(app.get_volume());
        let list = |k: &str| -> Vec<usize> {
            let v = self.store.get(k).unwrap_or_default();
            v.split(' ').filter_map(|v| v.parse::<i64>().ok()).filter_map(|id| self.lib.tracks.iter().position(|t| t.id == id)).collect()
        };
        let on = |k: &str| self.store.get(k).is_some_and(|v| v == "1");
        let (queue, around, shuffle, repeat) = (list("queue"), list("around"), on("shuffle"), on("repeat"));
        self.queue = queue;
        self.shuffle = shuffle;
        self.repeat = repeat;
        app.set_shuffle(shuffle);
        app.set_repeat(repeat);
        let Some(now) = self.store.get("now") else { return };
        let mut p = now.split(' ');
        let id: Option<i64> = p.next().and_then(|v| v.parse().ok());
        let Some(t) = self.lib.tracks.iter().position(|t| Some(t.id) == id) else { return };
        let album = self.lib.tracks[t].album;
        self.cur = Some(t);
        self.cold = Some(p.next().and_then(|v| v.parse().ok()).unwrap_or(0.0));
        self.ctx = self.lib.albums[album].tracks.clone();
        self.ctx_at = self.ctx.iter().position(|x| *x == t).unwrap_or(0);
        self.ctx_name = self.lib.albums[album].title.clone();
        self.ctx_id = format!("r:{}", self.lib.albums[album].key);
        if let Some(i) = around.iter().position(|x| *x == t) {
            self.ctx = around;
            self.ctx_at = i;
            self.ctx_name = self.store.get("around_name").unwrap_or_default();
            self.ctx_id = self.store.get("around_id").unwrap_or_default();
        }
        self.show_now(app, false);
    }

    fn search(&mut self, app: &App, q: &str) {
        self.typed = q.trim().to_string();
        self.videos.clear();
        self.stills.clear();
        let link = youtube::link(q).is_some();
        let feed = !link && shows::web(&self.typed).is_some();
        let q = if link || feed { String::new() } else { self.typed.to_lowercase() };
        let mut best: Vec<(u8, Found)> = Vec::new();
        if !q.is_empty() {
            let rank = |s: &str| {
                let s = s.to_lowercase();
                if s.starts_with(&q) {
                    Some(0)
                } else if s.split_whitespace().any(|w| w.starts_with(&q)) {
                    Some(1)
                } else {
                    s.contains(&q).then_some(2)
                }
            };
            for (i, a) in self.lib.albums.iter().enumerate() {
                if let Some(r) = rank(&a.title).or(rank(&a.artist).map(|r| r + 2)) {
                    best.push((r * 2, Found::Record(i)));
                }
            }
            for id in self.lib.lists.iter().map(|l| l.id).chain([pages::LIKED]) {
                if let Some(r) = rank(&self.list_name(id)) {
                    best.push((r * 2, Found::List(id)));
                }
            }
            let mut names = HashSet::new();
            for (i, a) in self.lib.albums.iter().enumerate() {
                if let Some(r) = rank(&a.artist).filter(|_| names.insert(a.artist.as_str())) {
                    best.push((r * 2, Found::Artist(i)));
                }
            }
            for (i, t) in self.lib.tracks.iter().enumerate() {
                if let Some(r) = rank(&t.title) {
                    best.push((r * 2 + 1, Found::Song(i)));
                }
            }
            best.sort_by_key(|b| b.0);
            best.truncate(7);
        }
        self.hits = best.iter().map(|b| b.1).collect();
        if link {
            self.hits.push(Found::Link);
        } else if !q.is_empty() {
            self.hits.push(Found::Look);
            self.hits.push(Found::Shows);
        } else if feed {
            self.hits.push(Found::Feed);
        }
        self.show_hits(app, None);
    }

    /// Lists what was found. `say` replaces the small text of the YouTube row.
    fn show_hits(&mut self, app: &App, say: Option<&str>) {
        let rows: Vec<Hit> = self
            .hits
            .clone()
            .into_iter()
            .map(|h| {
                let tube = |title: String, sub: String| Hit { title: title.into(), sub: sub.into(), tint: Color::from_rgb_u8(0x22, 0x22, 0x26), thumb: Image::default(), web: true };
                let (album, title, sub) = match h {
                    Found::Look => return tube(format!("Search YouTube for “{}”", self.typed), say.filter(|_| !self.looking).unwrap_or("Sound only, no video").into()),
                    Found::Link => return tube("Play this YouTube link".into(), say.unwrap_or("Sound only, no video").into()),
                    Found::Shows => return tube(format!("Find podcasts called “{}”", self.typed), say.filter(|_| self.looking).unwrap_or("Follow one and its episodes show up here").into()),
                    Found::Feed => return tube("Follow the podcast at this address".into(), say.unwrap_or("The address of its feed, or an Apple Podcasts link").into()),
                    Found::Show(i) => {
                        let f = &self.casts.found[i];
                        let thumb = self.stills.iter().find(|s| s.0 == f.cover).map(|s| s.1.clone()).unwrap_or_default();
                        let sub = match say {
                            Some(w) if app.get_hit() == i as i32 => w.to_string(),
                            _ => format!("Podcast · {} · {}", f.author, count(f.count.max(0) as usize, "episode")),
                        };
                        return Hit { thumb, ..tube(f.title.clone(), sub) };
                    }
                    Found::Video(i) => {
                        let v = &self.videos[i];
                        let thumb = self.stills.iter().find(|s| s.0 == v.id).map(|s| s.1.clone()).unwrap_or_default();
                        return Hit { thumb, ..tube(v.title.clone(), format!("{} · {}", clock(v.secs), v.artist)) };
                    }
                    Found::List(id) => {
                        let first = self.list_songs(id).first().map(|t| self.lib.tracks[*t].album);
                        let thumb = first.map(|a| self.thumb(a)).unwrap_or_default();
                        let sub = format!("Playlist · {}", count(self.list_songs(id).len(), "song"));
                        return Hit { title: self.list_name(id).into(), sub: sub.into(), tint: Color::from_rgb_u8(0x22, 0x22, 0x26), thumb, web: false };
                    }
                    Found::Artist(i) => (i, self.lib.albums[i].artist.clone(), "Artist".to_string()),
                    Found::Record(i) => {
                        let a = &self.lib.albums[i];
                        let what = match a.kind {
                            Kind::Music => "Record",
                            Kind::Video => "Video",
                            Kind::Show => "Podcast",
                            Kind::Book => "Book",
                        };
                        (i, a.title.clone(), format!("{what} · {}", a.artist))
                    }
                    Found::Song(t) => {
                        let x = &self.lib.tracks[t];
                        (x.album, x.title.clone(), format!("{} · {}", x.artist, self.lib.albums[x.album].title))
                    }
                };
                Hit { title: title.into(), sub: sub.into(), tint: tint(&self.lib.albums[album].key), thumb: self.thumb(album), web: false }
            })
            .collect();
        app.set_hits(model(rows));
    }
}

/// Asks YouTube for whatever is typed in the search box.
fn look() {
    with(|s, _| s.looking = false);
    let Some(q) = with(|s, app| {
        s.show_hits(app, Some("Looking…"));
        s.typed.clone()
    }) else {
        return;
    };
    youtube::prepare();
    std::thread::spawn(move || {
        let found = youtube::search(&q);
        let _ = slint::invoke_from_event_loop(move || {
            with(|s, app| {
                // Typed on since? Then nobody wants these any more.
                if s.typed != q || !app.get_searching() {
                    return;
                }
                match found {
                    Ok(v) if v.is_empty() => s.show_hits(app, Some("Nothing found")),
                    Ok(mut v) => {
                        v.truncate(8);
                        s.hits = (0..v.len()).map(Found::Video).collect();
                        s.videos = v;
                        app.set_hit(0);
                        s.show_hits(app, None);
                        stills(s.videos.iter().map(|v| v.id.clone()).collect());
                    }
                    Err(why) => s.show_hits(app, Some(&why)),
                }
            });
        });
    });
}

/// Fetches the little pictures for the results, a few at a time.
fn stills(ids: Vec<String>) {
    for part in ids.chunks(2).map(|c| c.to_vec()) {
        std::thread::spawn(move || {
            for id in part {
                let Some(px) = youtube::small(&id).and_then(|b| art::square(&b)) else { continue };
                let _ = slint::invoke_from_event_loop(move || {
                    with(|s, app| {
                        if s.videos.iter().any(|v| v.id == id) {
                            s.stills.push((id, Image::from_rgba8(px)));
                            s.show_hits(app, None);
                        }
                    });
                });
            }
        });
    }
}

/// Puts a video on the shelf like a record and plays it.
fn add_video(id: String, known: Option<youtube::Video>) {
    with(|s, app| s.show_hits(app, Some("Getting it from YouTube…")));
    if known.is_some() {
        youtube::warm(&id);
    }
    std::thread::spawn(move || {
        let done = known.map_or_else(|| youtube::about(&id), Ok).and_then(|v| {
            let store = Store::open().map_err(|e| e.to_string())?;
            let look = youtube::cover(&v.id).and_then(|b| art::boil(&b, &store.dir.join("art"), &format!("yt{}", v.id)));
            let key = store.add_video(&v, look).map_err(|e| e.to_string())?;
            Ok(key)
        });
        let _ = slint::invoke_from_event_loop(move || {
            let page = with(|s, app| match done {
                Ok(key) => {
                    let lib = s.store.load().ok()?;
                    s.shelve(app, lib);
                    let i = s.lib.albums.iter().position(|a| a.key == key)?;
                    if s.cur != s.lib.albums[i].tracks.first().copied() || !s.playing {
                        s.play_record(app, i, 0);
                    }
                    Some((app.clone_strong(), Place::Record(s.lib.albums[i].key.clone())))
                }
                Err(why) => {
                    // Said in the search box, or in the player once that has been closed.
                    if app.get_searching() { s.show_hits(app, Some(&why)) } else { app.set_note(why.as_str().into()) }
                    None
                }
            });
            if let Some((app, p)) = page.flatten() {
                app.invoke_close_search();
                go(p, true);
            }
        });
    });
}

/// Reads folders on its own thread, then puts the result on the shelf.
fn scan() {
    let started = with(|_, app| {
        if app.get_scanning() {
            return false;
        }
        app.set_scanning(true);
        app.set_scan_text("Looking for music".into());
        true
    });
    if started != Some(true) {
        return;
    }
    std::thread::spawn(|| {
        let tell = |n: usize| {
            let _ = slint::invoke_from_event_loop(move || {
                with(|_, app| app.set_scan_text(count(n, "song").into()));
            });
        };
        let done = Store::open().and_then(|mut s| s.scan(tell));
        let _ = slint::invoke_from_event_loop(move || {
            with(|s, app| {
                app.set_scanning(false);
                // Read here, not on the other thread: a playlist may have changed in the meantime.
                match done.and_then(|new| if new { s.store.load().map(Some) } else { Ok(None) }) {
                    Ok(Some(lib)) => {
                        let first = s.lib.albums.is_empty();
                        s.shelve(app, lib);
                        if first {
                            s.restore(app);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => app.set_note(format!("Couldn’t read the library: {e}").into()),
                }
                if s.lib.albums.is_empty() && !s.store.folders().is_empty() {
                    app.set_note("Nothing to play in there. Deadwax plays MP3, FLAC, AAC, Ogg, WAV and most videos.".into());
                }
            });
        });
    });
}

fn add_folder(p: PathBuf) {
    with(|s, app| {
        s.store.add_folder(&p);
        app.set_note("".into());
        s.show_folders(app);
    });
    scan();
}

fn wire(app: &App) {
    app.on_showing(|a, b| {
        with(|s, app| s.show_spines(app, a, b));
    });
    app.on_warm(|i| {
        with(|s, _| s.big(i as usize));
    });
    app.on_pick(|i| {
        with(|s, app| {
            app.set_big_prev(app.get_big());
            s.open_record(app, i as usize);
        });
    });
    app.on_play_rec(|i| {
        with(|s, app| {
            let live = s.cur.is_some_and(|c| s.lib.tracks[c].album == i as usize);
            let n = s.first_of(i as usize);
            if live { s.toggle(app) } else { s.play_record(app, i as usize, n) }
        });
    });
    app.on_play_song(|i, n| {
        with(|s, app| s.play_record(app, i as usize, n as usize));
    });
    app.global::<Now>().on_toggle(|| {
        with(|s, app| s.toggle(app));
    });
    app.global::<Now>().on_next(|| {
        with(|s, app| s.next(app));
    });
    app.global::<Now>().on_prev(|| {
        with(|s, app| s.prev(app));
    });
    app.global::<Now>().on_seek(|v| {
        with(|s, app| {
            if s.far.on {
                let secs = s.far_secs();
                return s.seek_to(app, v as f64 * secs);
            }
            let Some(c) = s.cur else { return };
            s.seek_to(app, v as f64 * s.lib.tracks[c].secs);
        });
    });
    app.global::<Now>().on_set_volume(|v| {
        with(|s, app| {
            s.player.volume(v);
            if s.far.on {
                s.far_press(app, "volume", v as f64);
            }
            if v > 0.0 {
                s.store.set("volume", &v.to_string());
            }
        });
    });
    app.global::<Now>().on_like(|id| {
        with(|s, app| if s.far.on { s.far_press(app, "like", 0.0) } else { s.like(app, id as i64) });
    });
    app.on_enqueue(|id| {
        with(|s, app| {
            let Some(t) = s.lib.tracks.iter().position(|t| t.id == id as i64) else { return };
            s.queue.push(t);
            s.line_up();
            s.show_queue(app);
        });
    });
    app.global::<Now>().on_drop(|i| {
        with(|s, app| {
            if (i as usize) < s.queue.len() {
                s.queue.remove(i as usize);
            }
            s.line_up();
            s.show_queue(app);
        });
    });
    app.global::<Now>().on_clear_queue(|| {
        with(|s, app| {
            s.queue.clear();
            s.line_up();
            s.show_queue(app);
        });
    });
    app.global::<Now>().on_jump(|i| {
        with(|s, app| {
            if (i as usize) < s.queue.len() {
                s.queue.drain(..i as usize);
                s.next(app);
            }
        });
    });
    app.global::<Now>().on_jump_later(|i| {
        with(|s, app| {
            if s.far.on {
                return s.far_press(app, "jump", i as f64);
            }
            let at = s.ctx_at + 1 + i as usize;
            if let Some(&t) = s.ctx.get(at) {
                s.past.extend(s.cur);
                s.ctx_at = at;
                s.start(app, t, 0.0);
            }
        });
    });
    app.global::<Now>().on_flip_shuffle(|| {
        with(|s, app| s.flip_shuffle(app));
    });
    app.global::<Now>().on_flip_repeat(|| {
        with(|s, app| {
            if s.far.on {
                return s.far_press(app, "repeat", 0.0);
            }
            s.repeat = !s.repeat;
            app.set_repeat(s.repeat);
            s.line_up();
        });
    });
    app.on_set_light(|on| {
        let app = with(|s, app| {
            s.store.set("light", if on { "1" } else { "" });
            let w = app.window();
            let (at, size) = (w.position(), w.size());
            s.store.set("window", &format!("{} {} {} {} {}", at.x, at.y, size.width, size.height, w.is_maximized() as i32));
            if let Some(a) = s.lib.albums.get(app.get_sel() as usize) {
                s.store.set("open", &a.key);
            }
            s.restart = true;
            app.clone_strong()
        });
        if let Some(app) = app {
            tray::quit(&app);
        }
    });
    app.on_add_folder(|| {
        // On its own thread: the system dialog runs its own loop.
        std::thread::spawn(|| {
            if let Some(p) = rfd::FileDialog::new().set_title("Choose a music folder").pick_folder() {
                let _ = slint::invoke_from_event_loop(move || add_folder(p));
            }
        });
    });
    app.on_use_music(|| {
        if let Some(home) = std::env::var_os("USERPROFILE") {
            add_folder(PathBuf::from(home).join("Music"));
        }
    });
    app.on_search(|q| {
        with(|s, app| s.search(app, &q));
    });
    app.on_remove(|i| {
        let app = with(|s, app| {
            let key = s.lib.albums.get(i as usize)?.key.clone();
            if s.cur.is_some_and(|c| s.lib.tracks[c].album == i as usize) {
                s.hush(app);
            }
            let lib = s.store.remove_video(&key).and_then(|_| s.store.load()).ok()?;
            s.thumbs.retain(|t| t.0 != key);
            s.bigs.retain(|b| b.0 != key);
            s.shelve(app, lib);
            s.line_up();
            s.pages.trail.retain(|p| *p != Place::Record(key.clone()));
            Some(app.get_view() == "home" && app.get_page())
        });
        if app.flatten() == Some(true) {
            pages::back();
        }
    });
    app.on_take(|i| {
        // The YouTube rows keep the box open until there is something to show.
        let web = with(|s, _| {
            Some(match s.hits.get(i as usize)? {
                Found::Look => None,
                Found::Shows | Found::Feed | Found::Show(_) => return None,
                Found::Link => Some((youtube::link(&s.typed)?, None)),
                Found::Video(v) => s.videos.get(*v).map(|v| (v.id.clone(), Some(v.clone()))),
                _ => return None,
            })
        });
        match web.flatten() {
            Some(None) => {
                look();
                return false;
            }
            Some(Some((id, v))) => {
                let close = v.is_some();
                add_video(id, v);
                return close;
            }
            None => {}
        }
        let feed = with(|s, app| {
            Some(match s.hits.get(i as usize)? {
                Found::Shows => {
                    s.looking = true;
                    None
                }
                Found::Feed => Some(s.typed.clone()),
                Found::Show(n) => {
                    app.set_hit(i);
                    Some(s.casts.found.get(*n)?.feed.clone())
                }
                _ => return None,
            })
        });
        match feed.flatten() {
            Some(None) => {
                cast::look();
                return false;
            }
            Some(Some(feed)) => {
                cast::follow(feed);
                return false;
            }
            None => {}
        }
        let page = with(|s, app| match s.hits.get(i as usize).copied()? {
            Found::Look | Found::Link | Found::Video(_) | Found::Shows | Found::Feed | Found::Show(_) => None,
            Found::Record(a) => Some(Place::Record(s.lib.albums[a].key.clone())),
            Found::Artist(a) => Some(Place::Artist(s.lib.albums[a].artist.clone())),
            Found::List(id) => Some(Place::List(id)),
            Found::Song(t) => {
                let album = s.lib.tracks[t].album;
                if s.cur == Some(t) && s.playing {
                    return None;
                }
                let n = s.lib.albums[album].tracks.iter().position(|x| *x == t)?;
                if s.cur != Some(t) || !s.playing {
                    s.play_record(app, album, n);
                }
                None
            }
        });
        if let Some(p) = page.flatten() {
            go(p, true);
        }
        true
    });
    let weak = app.as_weak();
    app.global::<Now>().on_drag_window(move || {
        if let Some(app) = weak.upgrade() {
            app.window().with_winit_window(|w| {
                let _ = w.drag_window();
            });
        }
    });
    let weak = app.as_weak();
    app.global::<Now>().on_win(move |what| {
        let Some(app) = weak.upgrade() else { return };
        match what.as_str() {
            "Mini player" => deck::mini(true),
            "Minimise" => app.window().set_minimized(true),
            "Maximise" => app.window().set_maximized(!app.window().is_maximized()),
            _ => {
                tray::close(&app);
            }
        }
    });
    let weak = app.as_weak();
    app.window().on_close_requested(move || {
        if let Some(app) = weak.upgrade() {
            // Not from in here, where the window is still at work.
            let _ = app.as_weak().upgrade_in_event_loop(|app| tray::close(&app));
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Smooth by default. `--light` draws on the processor instead, in about half the memory.
    // The switch in Settings remembers the choice.
    let arg = |a: &str| std::env::args().any(|x| x == a);
    // A hidden window gives everything back that it was drawn with. No other thread runs yet.
    unsafe { std::env::set_var("SLINT_DESTROY_WINDOW_ON_HIDE", "1") };
    let store = Store::open()?;
    let light = arg("--light") || store.get("light").is_some_and(|v| v == "1");
    let backend = slint::BackendSelector::new().backend_name("winit".into()).renderer_name(if light { "skia-software" } else { "skia-opengl" }.into());
    // The window draws its own edge; Windows rounds the corners to match.
    #[cfg(all(windows, not(feature = "drive")))]
    let backend = {
        use slint::winit_030::winit::platform::windows::{CornerPreference, WindowAttributesExtWindows};
        backend.with_winit_window_attributes_hook(|a| a.with_corner_preference(CornerPreference::Round).with_border_color(None))
    };
    // Tests open their windows beyond the edge of the screen, and leave the keyboard alone.
    #[cfg(feature = "drive")]
    let backend = {
        use slint::winit_030::winit::{dpi::PhysicalPosition, platform::windows::WindowAttributesExtWindows};
        backend.with_winit_window_attributes_hook(|a| a.with_position(PhysicalPosition::new(-20000, 0)).with_active(false).with_skip_taskbar(true))
    };
    backend.select()?;
    let app = App::new()?;
    if !tray::only(&store.dir, &app, arg("--back")) {
        return Ok(());
    }
    app.set_light(light);
    app.global::<Look>().set_calm(light);
    let (pics, wanted) = channel::<Order>();
    std::thread::Builder::new().name("pictures".into()).spawn(move || {
        while let Ok(order) = wanted.recv() {
            let (kind, key, px) = match order {
                o @ (Order::Card { .. } | Order::Reel { .. }) => match pages::paint(o) {
                    Some(done) => done,
                    None => continue,
                },
                Order::Big(key, path) => (Pic::Big, key, art::load(&path)),
                Order::Spine { key, path, plain, size, scale, title } => (Pic::Spine, key, Some(art::spine(path.as_deref(), plain, size, scale, title))),
            };
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, app| s.got(app, kind, key, px));
            });
        }
    })?;
    let player = Player::new(|e| {
        let _ = slint::invoke_from_event_loop(move || {
            with(|s, app| s.heard(app, e));
        });
    });
    let lib = store.load()?;
    let desk = deck::Desk::new(|k| store.get(k));
    let state = State {
        desk,
        casts: cast::Casts::default(),
        far: Default::default(),
        app: app.as_weak(),
        store,
        lib: Library::default(),
        titles: titles::Titles::new(),
        player,
        recs: Rc::new(VecModel::default()),
        songs: Rc::new(VecModel::default()),
        queue: vec![],
        ctx: vec![],
        ctx_at: 0,
        ctx_name: String::new(),
        ctx_id: String::new(),
        shuffle: false,
        repeat: false,
        cur: None,
        cold: None,
        playing: false,
        from: 0.0,
        counted: false,
        past: vec![],
        pics,
        asked: HashSet::new(),
        held: HashSet::new(),
        spines: HashSet::new(),
        spine_size: (0, 0),
        bigs: vec![],
        thumbs: vec![],
        hits: vec![],
        pages: Pages::default(),
        heard_for: 0.0,
        heard_at: std::time::Instant::now(),
        typed: String::new(),
        looking: false,
        videos: vec![],
        stills: vec![],
        ticker: Timer::default(),
        wave: Default::default(),
        media: Default::default(),
        light,
        weighing: false,
        restart: false,
        maximized: false,
    };
    app.set_recs(ModelRc::from(state.recs.clone()));
    app.set_songs(ModelRc::from(state.songs.clone()));
    STATE.with(|s| *s.borrow_mut() = Some(state));
    wire(&app);
    pages::wire(&app);
    deck::wire(&app);
    cast::wire(&app);
    remote::wire(&app);
    with(|s, _| s.far_wake());
    with(|s, app| {
        s.shelve(app, lib);
        s.restore(app);
        s.show_folders(app);
        s.show_prefs(app);
        s.apply_sound();
    });
    let back = arg("--back");
    if back {
        // Back from switching modes: same page, same place on screen.
        go(Place::Settings, true);
        let open = with(|s, _| s.store.get("open").and_then(|k| s.lib.albums.iter().position(|a| a.key == k))).flatten();
        if let Some(i) = open {
            app.invoke_choose(i as i32);
        }
        let v: Vec<i32> = with(|s, _| s.store.get("window")).flatten().unwrap_or_default().split(' ').filter_map(|v| v.parse().ok()).collect();
        if let [x, y, w, h, max] = v[..] {
            // Tests stay out of sight.
            if cfg!(feature = "drive") {
            } else if max == 1 {
                app.window().set_maximized(true);
            } else {
                app.window().set_position(slint::PhysicalPosition::new(x, y));
                app.window().set_size(slint::PhysicalSize::new(w as u32, h as u32));
            }
        }
    }
    if !back && matches!(pages::home(), Place::Spotify(_)) {
        go(pages::home(), false);
    }
    app.set_ready(true);
    if let Err(e) = app.show() {
        if light {
            return Err(e.into());
        }
        // No usable graphics driver: start again without one.
        std::process::Command::new(std::env::current_exe()?).arg("--light").spawn()?;
        return Ok(());
    }
    if with(|s, _| !s.store.folders().is_empty()) == Some(true) {
        scan();
    }
    with(|s, app| {
        s.media = media::Media::start(app);
        s.media.show(app);
    });
    tray::watch(&app);
    update::wire(&app);
    // Shows are checked a little after the start, and then a few times a day.
    let shows_clock = Timer::default();
    Timer::single_shot(Duration::from_secs(8), || cast::refresh(4 * 3600));
    shows_clock.start(TimerMode::Repeated, Duration::from_secs(3600), || cast::refresh(4 * 3600));
    #[cfg(feature = "drive")]
    drive::listen(app.as_weak());
    if arg("--playing") {
        app.global::<Now>().invoke_toggle();
    }
    slint::run_event_loop_until_quit()?;
    with(|s, _| {
        s.casts = Default::default();
        s.far = Default::default();
        s.remember();
        s.store.listened(std::mem::take(&mut s.heard_for));
        s.save();
    });
    let update = if with(|s, _| s.restart) == Some(true) { None } else { update::last() };
    // Dropping the state lets go of the speakers and the database before the next copy starts.
    let old = STATE.with(|s| s.borrow_mut().take());
    if let Some(s) = old.filter(|s| s.restart) {
        let playing = s.playing;
        drop(s);
        let mut next = std::process::Command::new(std::env::current_exe()?);
        next.arg("--back");
        if playing {
            next.arg("--playing");
        }
        next.spawn()?;
    }
    if let Some(mut u) = update {
        u.spawn()?;
    }
    Ok(())
}
