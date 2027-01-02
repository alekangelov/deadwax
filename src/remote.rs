//! Spotify on its page and in the player column. While it plays, the buttons of the player speak
//! to Spotify's own player and Deadwax's is silent; the two never sound together.
use crate::{
    App, Now, Song, Spot, SpotItem, State, art, clock, count, deck, model,
    pages::{Place, go},
    player::Cmd,
    spotify::{self, Engine, News, Part, Play, Thing, What},
    with,
};
use serde_json::json;
use slint::{ComponentHandle, Image, Model, Timer, TimerMode};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

#[derive(Clone, PartialEq, Debug)]
pub struct Where {
    pub tab: String,
    pub query: String,
    pub open: Option<Thing>,
}

impl Default for Where {
    fn default() -> Self {
        Where { tab: "Playlists".into(), query: String::new(), open: None }
    }
}

#[derive(Default)]
pub struct Far {
    engine: Option<Engine>,
    exe: Option<PathBuf>,
    keyed: bool,
    paired: bool,
    /// Spotify is what the player column shows.
    pub on: bool,
    state: spotify::State,
    next: Vec<Thing>,
    liked: bool,
    waiting: bool,
    stop: Arc<AtomicBool>,
    /// Signing in was begun, so each step leads to the next by itself.
    going: bool,
    /// The step whose page was opened last.
    opened: i32,
    /// What the clipboard was at when it was last looked into.
    copied: u32,
    look: Timer,
    looking: bool,

    cards: Vec<Thing>,
    songs: Vec<Thing>,
    more: Option<String>,
    total: usize,
    loading: bool,
    window: (usize, usize),
    /// Counts what was asked for, so that late answers are dropped.
    ask: u64,
    visits: i32,
    /// Only while they are on screen: Spotify's pictures aren't kept.
    pics: HashMap<String, Option<Image>>,
    fetch: Vec<(String, u32)>,
    idle: Timer,
    /// The front page: playlists, liked songs, albums and artists, and when they came.
    home: Option<(Option<std::time::Instant>, [Vec<Thing>; 4])>,
    /// Where in `cards` each row of the front page is: its name, its tab, from and to.
    rows: Vec<(&'static str, &'static str, usize, usize)>,
}

/// How many covers a row of the front page has at most.
const ROW: usize = 8;

impl Where {
    pub fn home() -> Self {
        Where { tab: "Home".into(), ..Default::default() }
    }
    fn is_home(&self) -> bool {
        self.tab == "Home" && self.query.is_empty() && self.open.is_none()
    }
}

impl State {
    fn soloist(&self) -> PathBuf {
        self.store.dir.join("soloist")
    }

    /// Reads what was set up before.
    pub fn far_wake(&mut self) {
        spotify::set_login(self.store.get("spotify").and_then(|t| spotify::unlock(&t)).and_then(|t| spotify::Login::read(&t)));
        self.far.exe = self.store.get("soloist").map(PathBuf::from).filter(|p| p.is_file());
        self.far.keyed = self.store.get("soloist-key").is_some();
        self.far.paired = self.store.get("soloist-paired").is_some();
        self.far.window = (0, 30);
        // The front page as it was, until Spotify answers.
        let mut all: [Vec<Thing>; 4] = Default::default();
        for l in self.store.get("spot-home").unwrap_or_default().lines() {
            if let Some((i, t)) = l.split_once(' ').and_then(|(i, t)| Some((i.parse::<usize>().ok().filter(|i| *i < 4)?, Thing::unpin(t)?))) {
                all[i].push(t);
            }
        }
        if self.far_step() == 5 && all.iter().any(|a| !a.is_empty()) {
            self.far.home = Some((None, all));
            self.far_keep_covers();
        }
    }

    fn far_keep_covers(&self) {
        let Some((_, all)) = &self.far.home else { return };
        let urls = all.iter().flat_map(|a| a.iter().take(ROW)).map(|t| t.cover.clone()).chain(self.far_recent().into_iter().map(|t| t.cover));
        spotify::keep_covers(self.store.dir.join("spot"), urls);
    }

    fn far_keep_home(&self) {
        let Some((_, all)) = &self.far.home else { return };
        let lines: Vec<String> = all.iter().enumerate().flat_map(|(i, a)| a.iter().take(ROW).map(move |t| format!("{i} {}", t.pin()))).collect();
        self.store.set("spot-home", &lines.join("\n"));
        self.far_keep_covers();
    }

    // ---- Signing in, one step leading to the next ----

    fn far_refill(&mut self, app: &App) {
        if let Place::Spotify(w) = self.pages.place.clone() {
            self.fill_spot(app, &w);
        }
        self.far_next(app);
    }

    /// Opens what the next step needs, once.
    fn far_next(&mut self, app: &App) {
        let step = self.far_step();
        if !self.far.going || step == self.far.opened {
            return;
        }
        self.far.opened = step;
        match step {
            0 => spotify::browse(spotify::DASHBOARD),
            1 => self.far_sign_in(app),
            // It may have been downloaded before.
            2 => self.far_look(true),
            3 => spotify::browse(spotify::KEY_PAGE),
            5 => {
                self.far.going = false;
                // Done: there it is. Unless the listener went elsewhere meanwhile.
                let waiting = matches!(self.pages.place, Place::Spotify(_)) || (self.pages.place == Place::Home && self.lib.albums.is_empty());
                if waiting {
                    let _ = slint::invoke_from_event_loop(|| go(Place::Spotify(Where::home()), false));
                }
            }
            _ => {}
        }
        self.far_watch();
    }

    fn far_client(&mut self, app: &App, id: &str) {
        self.store.set("spotify-app", id);
        app.global::<Spot>().set_step(self.far_step());
        self.far_next(app);
    }

    /// Looks for what the listener copied or downloaded, while the page waits for it.
    fn far_watch(&mut self) {
        let wanted = |s: &State| (s.far.going && s.far_step() == 0) || s.far_step() == 2;
        if !wanted(self) || self.far.look.running() {
            return;
        }
        self.far.look.start(TimerMode::Repeated, Duration::from_millis(800), move || {
            with(|s, app| {
                if !wanted(s) || !matches!(s.pages.place, Place::Spotify(_)) {
                    return s.far.look.stop();
                }
                if s.far_step() == 2 {
                    return s.far_look(false);
                }
                let n = spotify::copied();
                if n != s.far.copied || cfg!(feature = "drive") {
                    s.far.copied = n;
                    if let Some(id) = spotify::clipboard().filter(|t| spotify::is_client(t.trim())) {
                        s.far_client(app, id.trim());
                    }
                }
            });
        });
    }

    /// Is the player there? If not, and `page`, opens where to get it.
    fn far_look(&mut self, page: bool) {
        if std::mem::replace(&mut self.far.looking, true) {
            return;
        }
        let (dir, after) = (self.store.dir.clone(), self.store.get("soloist-old").and_then(|v| v.parse().ok()).unwrap_or(0));
        std::thread::spawn(move || {
            let got = spotify::find_player(&dir, after);
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, app| {
                    s.far.looking = false;
                    match got {
                        Some(exe) if s.far.exe.is_none() => {
                            s.store.set("soloist", &exe.to_string_lossy());
                            s.far.exe = Some(exe);
                            app.global::<Spot>().set_note("".into());
                            s.far_refill(app);
                        }
                        None if page => spotify::browse(spotify::PLAYER_PAGE),
                        _ => {}
                    }
                });
            });
        });
    }

    fn far_sign_in(&mut self, app: &App) {
        let Some(id) = self.store.get("spotify-app").filter(|_| !self.far.waiting) else { return };
        self.far.waiting = true;
        self.far.stop = Default::default();
        let stop = self.far.stop.clone();
        app.global::<Spot>().set_waiting(true);
        app.global::<Spot>().set_note("".into());
        std::thread::spawn(move || {
            let got = spotify::sign_in(&id, spotify::browse, &stop);
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, app| {
                    if stop.load(Relaxed) {
                        return;
                    }
                    s.far.waiting = false;
                    app.global::<Spot>().set_waiting(false);
                    match got {
                        Ok(l) => {
                            spotify::set_login(Some(l));
                            s.keep_login();
                            s.far_refill(app);
                        }
                        Err(why) => app.global::<Spot>().set_note(why.into()),
                    }
                });
            });
        });
    }

    fn keep_login(&self) {
        if let Some(t) = spotify::login().and_then(|l| spotify::lock(&l.text())) {
            self.store.set("spotify", &t);
        }
    }

    fn far_step(&self) -> i32 {
        match spotify::login() {
            None if self.store.get("spotify-app").is_none() => 0,
            None => 1,
            _ if self.far.exe.is_none() => 2,
            _ if !self.far.keyed => 3,
            _ if !self.far.paired => 4,
            _ => 5,
        }
    }

    /// The page, wherever in it we are.
    pub fn fill_spot(&mut self, app: &App, w: &Where) {
        let p = app.global::<Spot>();
        let step = self.far_step();
        p.set_step(step);
        p.set_going(self.far.going || step > 0);
        self.far_watch();
        p.set_back_to(spotify::back_to(8898).into());
        p.set_waiting(self.far.waiting);
        // The front page alone doesn't need the player; it starts with the first song.
        if step == 4 || (step == 5 && !w.is_home()) {
            self.far_start(app);
        }
        p.set_ready(step == 5);
        p.set_home(step == 5 && w.is_home());
        if step < 5 {
            return;
        }
        p.set_tab(w.tab.as_str().into());
        p.set_query(w.query.as_str().into());
        self.far.visits += 1;
        p.set_visit_no(self.far.visits);
        p.set_inside(w.open.is_some());
        if let Some(t) = &w.open {
            p.set_name(t.name.as_str().into());
            p.set_round(t.what == What::Artist);
            p.set_can_play(t.what != What::Artist);
        }
        p.set_note("".into());
        self.far.ask += 1;
        self.far.window = (0, self.far.window.1);
        self.far_forget_pics();
        (self.far.cards, self.far.songs, self.far.more, self.far.total) = (vec![], vec![], None, 0);
        self.far.rows.clear();
        if w.is_home() {
            return self.fill_front(app);
        }
        self.far.loading = true;
        self.show_far_list(app);
        let (ask, w) = (self.far.ask, w.clone());
        std::thread::spawn(move || {
            let got = match (&w.open, w.query.as_str()) {
                (Some(t), _) => spotify::inside(t),
                (_, "") => spotify::mine(&w.tab),
                (_, q) => spotify::search(q).map(|[songs, albums, artists, lists]| {
                    Part { all: songs.into_iter().chain(albums).chain(artists).chain(lists).collect(), next: None }
                }),
            };
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, app| s.far_got(app, ask, got));
            });
        });
    }

    /// The front page, from what is known, and asked for again if that is a while ago.
    fn fill_front(&mut self, app: &App) {
        let p = app.global::<Spot>();
        p.set_hello(self.store.greeting().into());
        p.set_shelf(!self.lib.albums.is_empty());
        self.far.loading = self.far.home.is_none();
        self.lay_front(app);
        if self.far.home.as_ref().is_some_and(|h| h.0.is_some_and(|t| t.elapsed() < Duration::from_secs(300))) {
            return;
        }
        let ask = self.far.ask;
        std::thread::spawn(move || {
            let got = std::thread::scope(|s| ["Playlists", "Liked", "Albums", "Artists"].map(|t| s.spawn(move || spotify::mine(t))).map(|t| t.join().unwrap_or_else(|_| Err("Spotify didn’t answer.".into()))));
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, app| {
                    // Kept even if the page was left meanwhile.
                    let here = ask == s.far.ask;
                    let why = got.iter().find_map(|g| g.as_ref().err().cloned());
                    if got.iter().any(|g| g.is_ok()) {
                        let old = s.far.home.take().map(|h| h.1).unwrap_or_default();
                        let mut old = old.into_iter();
                        // What didn't come stays as it was.
                        s.far.home = Some((Some(std::time::Instant::now()), got.map(|g| { let was = old.next().unwrap_or_default(); g.map_or(was, |p| p.all) })));
                        s.far_keep_home();
                    }
                    if !here {
                        return;
                    }
                    match why {
                        Some(why) if s.far.home.is_none() || why.contains("sign in again") => s.far_got(app, ask, Err(why)),
                        _ => s.far.loading = false,
                    }
                    s.lay_front(app);
                });
            });
        });
    }

    fn lay_front(&mut self, app: &App) {
        self.far.rows.clear();
        (self.far.cards, self.far.songs, self.far.total) = (vec![], vec![], 0);
        if let Some((_, [lists, liked, albums, artists])) = self.far.home.clone() {
            // What was played last comes first, then playlists until it is full.
            let mut first: Vec<Thing> = self.far_recent();
            for t in &lists {
                if !first.iter().any(|f| f.uri == t.uri) {
                    first.push(t.clone());
                }
            }
            first.truncate(7);
            for (name, tab, all) in [("", "", first), ("Your playlists", "Playlists", lists), ("Your albums", "Albums", albums), ("Artists you follow", "Artists", artists)] {
                let from = self.far.cards.len();
                self.far.cards.extend(all.into_iter().take(ROW));
                self.far.rows.push((name, tab, from, self.far.cards.len()));
            }
            self.far.total = liked.len();
            self.far.songs = liked;
        }
        self.show_far_list(app);
    }

    fn far_recent(&self) -> Vec<Thing> {
        self.store.get("spot-recent").unwrap_or_default().lines().filter_map(Thing::unpin).collect()
    }

    /// Played from this, so it goes to the front of the front page.
    fn far_played(&mut self, t: &Thing) {
        let mut all = self.far_recent();
        all.retain(|r| r.uri != t.uri);
        all.insert(0, t.clone());
        all.truncate(7);
        self.store.set("spot-recent", &all.iter().map(|t| t.pin()).collect::<Vec<_>>().join("\n"));
    }

    /// Lets go of all pictures except those of the player and the sidebar.
    fn far_forget_pics(&mut self) {
        let s = &self.far.state.song;
        let kept: Vec<String> = self.far.next.iter().map(|n| n.small.clone()).chain([s.cover.clone(), s.small.clone()]).chain(self.pins().iter().filter_map(|p| Thing::unpin(p)).map(|t| t.cover)).collect();
        self.far.pics.retain(|k, _| kept.contains(k));
    }

    /// Off the page: its lists and pictures needn't stay around.
    pub fn far_away(&mut self, app: &App) {
        let p = app.global::<Spot>();
        p.set_ready(self.far_step() == 5);
        if self.far.cards.is_empty() && self.far.songs.is_empty() {
            return;
        }
        self.far.ask += 1;
        (self.far.cards, self.far.songs, self.far.more, self.far.total) = (vec![], vec![], None, 0);
        p.set_cards(model(vec![]));
        p.set_songs(model(vec![]));
        p.set_pic(Image::default());
        p.set_jump(model(vec![]));
        p.set_rows(model(vec![]));
        self.far_forget_pics();
    }

    fn far_got(&mut self, app: &App, ask: u64, got: spotify::Res<Part>) {
        if ask != self.far.ask {
            return;
        }
        self.far.loading = false;
        match got {
            Ok(p) => {
                let (songs, cards): (Vec<Thing>, Vec<Thing>) = p.all.into_iter().partition(|t| t.what == What::Song);
                self.far.songs.extend(songs);
                self.far.cards.extend(cards);
                self.far.more = p.next;
                self.far.total = self.far.songs.len();
            }
            Err(why) => {
                let p = app.global::<Spot>();
                p.set_note(why.as_str().into());
                if why.contains("sign in again") {
                    spotify::set_login(None);
                    p.set_step(self.far_step());
                }
            }
        }
        self.show_far_list(app);
    }

    fn far_more(&mut self, app: &App) {
        if self.far.loading {
            return;
        }
        let Some(next) = self.far.more.take() else { return };
        self.far.loading = true;
        app.global::<Spot>().set_loading(true);
        let (ask, home) = (self.far.ask, self.far_open().filter(|t| t.what == What::Album));
        std::thread::spawn(move || {
            let got = spotify::more(&next, home.as_ref());
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, app| s.far_got(app, ask, got));
            });
        });
    }

    fn far_open(&self) -> Option<Thing> {
        if let Place::Spotify(w) = &self.pages.place { w.open.clone() } else { None }
    }

    /// A picture if it is there, and asked for if it isn't.
    pub fn far_pic(&mut self, url: &str, side: u32) -> Image {
        if url.is_empty() {
            return Image::default();
        }
        if let Some(p) = self.far.pics.get(url) {
            return p.clone().unwrap_or_default();
        }
        self.far.pics.insert(url.into(), None);
        self.far.fetch.push((url.into(), side));
        Image::default()
    }

    /// Sends off for the pictures missed while drawing, a few at a time.
    pub fn far_send(&mut self) {
        let all = std::mem::take(&mut self.far.fetch);
        let each = all.len().div_ceil(4).max(1);
        for some in all.chunks(each).map(|c| c.to_vec()) {
            std::thread::spawn(move || {
                for (url, side) in some {
                    let px = spotify::image(&url).and_then(|b| art::whole(&b, side));
                    let _ = slint::invoke_from_event_loop(move || {
                        with(|s, app| {
                            let Some(p) = s.far.pics.get_mut(&url) else { return };
                            let Some(px) = px else { return };
                            *p = Some(Image::from_rgba8(px));
                            s.show_far_list(app);
                            if s.pins().iter().any(|p| p.contains(&url)) {
                                s.fill_pins(app);
                            }
                            if s.far.on && (s.far.state.song.cover == url || s.far.next.iter().any(|n| n.small == url)) {
                                s.far_show(app);
                            }
                        });
                    });
                }
            });
        }
    }

    fn show_far_list(&mut self, app: &App) {
        let Place::Spotify(w) = self.pages.place.clone() else { return };
        let p = app.global::<Spot>();
        let (playing, from) = (self.far.state.song.uri.clone(), self.far.window.0.min(self.far.songs.len()));
        let on = self.far.on;
        let cards = self.far.cards.clone();
        let cards = cards.iter().enumerate().map(|(i, t)| SpotItem {
            id: i as i32,
            title: t.name.as_str().into(),
            sub: match t.what {
                What::Playlist if t.count > 0 => count(t.count, "song"),
                What::Artist => "Artist".into(),
                _ => t.sub.clone(),
            }
            .into(),
            pic: self.far_pic(&t.cover, 300),
            round: t.what == What::Artist,
            live: on && self.far.state.from == t.name,
            ..Default::default()
        });
        let cards: Vec<SpotItem> = cards.collect();
        let rows: Vec<Thing> = self.far.songs.iter().skip(from).take(self.far.window.1).cloned().collect();
        let rows: Vec<SpotItem> = rows
            .iter()
            .enumerate()
            .map(|(i, t)| SpotItem {
                id: (from + i) as i32,
                title: t.name.as_str().into(),
                sub: if t.album.is_empty() || t.album == t.sub { t.sub.clone() } else { format!("{} · {}", t.sub, t.album) }.into(),
                len: clock(t.secs).into(),
                pic: self.far_pic(&t.small, 64),
                explicit: t.explicit,
                live: on && t.uri == playing,
                song: true,
                ..Default::default()
            })
            .collect();
        let mut parts = self.far.rows.iter().map(|(name, tab, a, b)| crate::SpotRow { title: (*name).into(), tab: (*tab).into(), cards: model(cards[*a..*b].to_vec()) });
        p.set_jump(parts.next().map(|r| r.cards).unwrap_or_default());
        p.set_rows(model(parts.filter(|r| r.cards.row_count() > 0).collect()));
        p.set_cards(model(if w.is_home() { vec![] } else { cards }));
        p.set_songs(model(rows));
        p.set_first(from as i32);
        p.set_total(self.far.total as i32);
        p.set_loading(self.far.loading);
        if let Some(t) = &w.open {
            p.set_pic(self.far_pic(&t.cover, 640));
            let n = if t.count > 0 { t.count } else { self.far.total };
            let what = match t.what {
                What::Album => format!("{} · {}", t.sub, count(n, "song")),
                What::Playlist => [t.sub.clone(), count(n, "song")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · "),
                _ => "Artist".into(),
            };
            p.set_sub(what.into());
            p.set_live(on && self.far.state.from == t.name);
        }
        self.far_send();
    }

    // ---- The player ----

    fn far_start(&mut self, app: &App) {
        if self.far.engine.is_some() {
            return;
        }
        let Some(exe) = self.far.exe.clone() else { return };
        let told = Engine::start(&exe, &self.soloist(), |n| {
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, app| s.far_news(app, n));
            });
        });
        match told {
            Ok(e) => {
                self.far.engine = Some(e);
                // Unused for a while? Then it needn't sit in memory.
                self.far.idle.start(TimerMode::Repeated, Duration::from_secs(600), || {
                    with(|s, app| {
                        if !s.far.state.playing && app.global::<Spot>().get_step() == 5 {
                            s.far_stop(app);
                        }
                    });
                });
            }
            Err(why) => app.global::<Spot>().set_note(why.into()),
        }
    }

    pub fn far_stop(&mut self, app: &App) {
        self.far.idle.stop();
        self.far.engine = None;
        self.far.state = Default::default();
        self.far_leave(app);
    }

    fn far_say(&self, what: &str, with: serde_json::Value) {
        if let Some(e) = &self.far.engine {
            e.say(what, with);
        }
    }

    fn far_news(&mut self, app: &App, n: News) {
        let p = app.global::<Spot>();
        // Said after it was let go of.
        if self.far.engine.is_none() {
            return;
        }
        match n {
            News::Known(yes) => {
                if yes {
                    self.far_say("set_volume", json!({"volume": (self.far_volume(app) * 100.0).round() as i32}));
                }
                if yes != self.far.paired {
                    self.far.paired = yes;
                    self.store.set("soloist-paired", if yes { "1" } else { "" });
                    if !yes {
                        self.store.unset("soloist-paired");
                    }
                    self.far_next(app);
                    if let Place::Spotify(w) = self.pages.place.clone() {
                        self.fill_spot(app, &w);
                    }
                }
            }
            News::State(new) => {
                let was = std::mem::replace(&mut self.far.state, new);
                let song = self.far.state.song.uri != was.song.uri;
                if song && self.far.on && self.desk.sleep == deck::Sleep::EndOfSong && !was.song.uri.is_empty() {
                    self.desk.sleep = deck::Sleep::Off;
                    app.global::<Now>().set_sleep("".into());
                    self.far_say("pause", json!({}));
                }
                if self.far.state.here && self.far.state.playing && !self.far.on && !self.far.state.song.name.is_empty() {
                    self.far_take(app);
                }
                if !self.far.state.here && self.far.on {
                    return self.far_leave(app);
                }
                if !self.far.on {
                    return;
                }
                if song {
                    self.far.liked = false;
                    self.far_ask_liked();
                }
                if self.far.state.volume != was.volume {
                    app.set_volume(self.far.state.volume);
                }
                self.far_show(app);
                self.tick(app);
                if song {
                    self.show_far_list(app);
                }
            }
            News::Next(v) => {
                self.far.next = v;
                if self.far.on {
                    self.far_show(app);
                }
            }
            News::Trouble(why) => eprintln!("Spotify’s player: {why}"),
            News::Gone(code) => {
                self.far_stop(app);
                p.set_note(spotify::ended(code).unwrap_or("Spotify’s player stopped. Is its key right?".into()).into());
                if code == Some(10) {
                    self.store.unset("soloist");
                    self.far.exe = None;
                    let now = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
                    self.store.set("soloist-old", &now.to_string());
                    self.far_watch();
                }
                if code == Some(1) && !self.far.paired {
                    self.store.unset("soloist-key");
                    self.far.keyed = false;
                }
                p.set_step(self.far_step());
            }
        }
    }

    fn far_volume(&self, app: &App) -> f32 {
        if app.get_muted() { 0.0 } else { app.get_volume() }
    }

    /// Spotify starts to play: Deadwax's own music makes way.
    fn far_take(&mut self, app: &App) {
        if self.playing {
            self.remember();
            self.playing = false;
            self.player.send(Cmd::Pause(true));
        }
        self.far.on = true;
        self.film(app);
        self.far.liked = false;
        self.far_ask_liked();
    }

    /// And the other way round.
    pub fn far_leave(&mut self, app: &App) {
        if !self.far.on {
            return;
        }
        // Not if it went on to a phone: that would stop the music there.
        if self.far.state.here {
            self.far_say("pause", json!({}));
        }
        self.far.on = false;
        self.far.next.clear();
        app.global::<Now>().set_spotify(false);
        app.set_shuffle(self.shuffle);
        app.set_repeat(self.repeat);
        app.set_note("".into());
        app.set_now_rec(-1);
        self.player.volume(self.far_volume(app));
        self.show_now(app, false);
        self.tick(app);
        self.show_far_list(app);
    }

    fn far_ask_liked(&self) {
        let uri = self.far.state.song.uri.clone();
        if uri.is_empty() {
            return;
        }
        std::thread::spawn(move || {
            let Ok(yes) = spotify::is_saved(&uri) else { return };
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, app| {
                    if s.far.on && s.far.state.song.uri == uri {
                        s.far.liked = yes;
                        s.far_show(app);
                    }
                });
            });
        });
    }

    /// Puts Spotify's song in the player column.
    pub fn far_show(&mut self, app: &App) {
        let n = app.global::<Now>();
        let s = self.far.state.clone();
        n.set_spotify(true);
        n.set_spoken(false);
        n.set_has_video(false);
        n.set_chapter("".into());
        if n.get_full() != "" {
            n.set_full("playing".into());
        }
        app.set_has_now(true);
        if app.get_now_rec() != -1 {
            app.set_now_rec(-1);
            self.mark_live(app);
        }
        app.set_accent(slint::Color::from_rgb_u8(255, 255, 255));
        app.set_now_cover(true);
        app.set_lossless(s.lossless);
        app.set_playing(s.playing);
        app.set_shuffle(s.shuffle);
        app.set_repeat(s.repeat);
        app.set_note(if s.busy { "Getting it from Spotify…" } else { "" }.into());
        let song = |t: &Thing, id: i32, thumb: Image| Song { id, title: t.name.as_str().into(), artist: t.sub.as_str().into(), album: t.album.as_str().into(), len: clock(t.secs).into(), thumb, ..Default::default() };
        let pic = self.far_pic(&s.song.cover, 640);
        app.set_now(Song { liked: self.far.liked, live: true, ..song(&s.song, -1, pic.clone()) });
        app.set_art(pic);
        let next = self.far.next.clone();
        let next: Vec<Song> = next.iter().map(|t| song(t, -1, self.far_pic(&t.small, 64))).collect();
        app.set_queue(model(vec![]));
        app.set_later(model(next));
        app.set_later_from(if s.from.is_empty() { "Spotify" } else { &s.from }.into());
        self.far_time(app);
        self.far_send();
    }

    pub fn far_ready(&self) -> bool {
        self.far_step() == 5
    }

    pub fn far_from(&self) -> &str {
        &self.far.state.from
    }

    pub fn far_secs(&self) -> f64 {
        self.far.state.song.secs
    }

    pub fn far_playing(&self) -> bool {
        self.far.on && self.far.state.playing
    }

    pub fn far_time(&mut self, app: &App) {
        let (at, secs) = (self.far.state.now(), self.far.state.song.secs);
        app.set_pos(if secs > 0.0 { (at / secs) as f32 } else { 0.0 });
        app.set_at(clock(at).into());
        app.set_left(format!("-{}", clock((secs - at.floor()).max(0.0))).into());
        let playing = self.far.state.playing;
        let level = self.far.engine.as_ref().map_or(0.0, |e| {
            e.ear.on.store(playing, std::sync::atomic::Ordering::Relaxed);
            e.ear.level()
        });
        let (of, vol) = (self.far.state.song.uri.clone(), (app.get_volume() * 100.0) as i32);
        self.wave_far(app, &of, if secs > 0.0 { at / secs } else { 0.0 }, if playing { level } else { 0.0 }, vol);
        self.follow(app, at);
    }

    /// A button of the player while Spotify is on.
    pub fn far_press(&mut self, app: &App, what: &str, v: f64) {
        let s = &self.far.state;
        match what {
            "toggle" => self.far_say(if s.playing { "pause" } else { "play" }, json!({})),
            "pause" => self.far_say("pause", json!({})),
            "next" => self.far_say("skip_next", json!({})),
            "jump" => (0..=v as usize).for_each(|_| self.far_say("skip_next", json!({}))),
            "prev" if s.now() > 3.0 => self.far_say("seek", json!({"position_ms": 0})),
            "prev" => self.far_say("skip_prev", json!({})),
            "seek" => self.far_say("seek", json!({"position_ms": (v.clamp(0.0, s.song.secs) * 1000.0) as u64})),
            "volume" => self.far_say("set_volume", json!({"volume": (v * 100.0).round() as i32})),
            "shuffle" => self.far_say("set_shuffle", json!({"enabled": !s.shuffle})),
            "repeat" => {
                self.far_say("set_repeat_track", json!({"enabled": false}));
                self.far_say("set_repeat_context", json!({"enabled": !s.repeat}));
            }
            "like" => {
                let (uri, on) = (s.song.uri.clone(), !self.far.liked);
                self.far.liked = on;
                self.far_show(app);
                std::thread::spawn(move || {
                    let done = spotify::save(&uri, on);
                    let _ = slint::invoke_from_event_loop(move || {
                        with(|s, app| {
                            if let (Err(why), true) = (done, s.far.state.song.uri == uri) {
                                s.far.liked = !on;
                                s.far_show(app);
                                s.say(app, why, None);
                            }
                        });
                    });
                });
            }
            _ => {}
        }
    }

    fn far_play(&mut self, app: &App, what: Play) {
        self.far_start(app);
        let p = app.global::<Spot>();
        p.set_note("Starting…".into());
        std::thread::spawn(move || {
            let done = spotify::play(&what);
            let _ = slint::invoke_from_event_loop(move || {
                with(|_, app| app.global::<Spot>().set_note(done.err().unwrap_or_default().into()));
            });
        });
    }

    fn far_play_song(&mut self, app: &App, i: usize) {
        let Some(t) = self.far.songs.get(i).cloned() else { return };
        if self.far.on && self.far.state.song.uri == t.uri {
            return self.far_press(app, "toggle", 0.0);
        }
        let Place::Spotify(w) = self.pages.place.clone() else { return };
        let what = match w.open {
            Some(h) if h.what != What::Artist => {
                self.far_played(&h);
                Play::From { home: h.uri, song: Some(t.uri) }
            }
            _ if w.query.is_empty() => Play::Songs(self.far.songs[i..].iter().take(50).map(|t| t.uri.clone()).collect()),
            _ => Play::Songs(vec![t.uri]),
        };
        self.far_play(app, what);
    }

    /// Forgets the sign-in, the key and everything Spotify's player kept.
    fn far_forget(&mut self, app: &App) {
        self.far.stop.store(true, Relaxed);
        self.far_stop(app);
        spotify::set_login(None);
        self.far.home = None;
        (self.far.going, self.far.opened) = (false, -1);
        spotify::drop_covers();
        app.global::<Spot>().set_going(false);
        for k in ["spot-home", "spot-recent", "spotify", "spotify-app", "soloist-key", "soloist-paired"] {
            self.store.unset(k);
        }
        let dir = self.soloist();
        // It needs a moment to let go of its files.
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            let _ = std::fs::remove_dir_all(dir);
        });
        self.far.pics.clear();
        app.global::<Spot>().set_ready(false);
        (self.far.keyed, self.far.paired, self.far.waiting) = (false, false, false);
        let p = app.global::<Spot>();
        p.set_note("".into());
        if let Place::Spotify(w) = self.pages.place.clone() {
            self.fill_spot(app, &w);
        }
    }

    #[cfg(feature = "drive")]
    pub fn far_told(&self) -> String {
        format!("step={} on={} known={} song={:?} by {:?} playing={} at={:.1} next={} liked={} cards={:?} songs={} pics={}", self.far_step(), self.far.on, self.far.paired, self.far.state.song.name, self.far.state.song.sub, self.far.state.playing, self.far.state.now(), self.far.next.len(), self.far.liked, self.far.cards.iter().take(4).map(|c| &c.name).collect::<Vec<_>>(), self.far.total, self.far.pics.values().filter(|p| p.is_some()).count())
    }
}

/// Another part of the page. Back comes back from it.
fn turn(f: impl FnOnce(&mut Where, &State)) {
    let w = with(|s, _| {
        let mut w = if let Place::Spotify(w) = &s.pages.place { w.clone() } else { Where::default() };
        f(&mut w, s);
        w
    });
    if let Some(w) = w {
        go(Place::Spotify(w), true);
    }
}

/// Gives the key to Spotify's player.
fn set_key(key: String) {
    let to = with(|s, _| (s.far.exe.clone(), s.soloist()));
    let Some((Some(exe), dir)) = to else { return };
    with(|_, app| app.global::<Spot>().set_note("One moment…".into()));
    std::thread::spawn(move || {
        let done = spotify::set_key(&exe, &dir, &key);
        let _ = slint::invoke_from_event_loop(move || {
            with(|s, app| {
                if let Err(why) = done {
                    return app.global::<Spot>().set_note(why.into());
                }
                app.global::<Spot>().set_note("".into());
                s.store.set("soloist-key", "1");
                s.far.keyed = true;
                s.far_refill(app);
            });
        });
    });
}

pub fn wire(app: &App) {
    spotify::on_change(|_| {
        let _ = slint::invoke_from_event_loop(|| {
            with(|s, _| s.keep_login());
        });
    });
    let p = app.global::<Spot>();
    p.on_page(|what| {
        spotify::browse(match what.as_str() {
            "app" => spotify::DASHBOARD,
            "key" => spotify::KEY_PAGE,
            _ => spotify::PLAYER_PAGE,
        })
    });
    p.on_set_client(|id| {
        with(|s, app| {
            let good = spotify::is_client(id.trim());
            app.global::<Spot>().set_note(if good { "" } else { "A Client ID is 32 letters and digits." }.into());
            if good {
                s.far_client(app, id.trim());
            }
        });
    });
    p.on_begin(|| {
        with(|s, app| {
            s.far.going = true;
            s.far.opened = -1;
            s.far.copied = spotify::copied();
            app.global::<Spot>().set_going(true);
            s.far_next(app);
        });
    });
    p.on_sign_in(|| {
        with(|s, app| s.far_sign_in(app));
    });
    p.on_choose_player(|| {
        let Some(f) = rfd::FileDialog::new().add_filter("Spotify’s player", &["exe"]).set_title("Where is soloist.exe?").pick_file() else { return };
        with(|s, app| {
            let good = f.file_stem().is_some_and(|n| n.to_string_lossy().to_lowercase().starts_with("soloist"));
            app.global::<Spot>().set_note(if good { "" } else { "That isn’t soloist.exe." }.into());
            if good {
                s.store.set("soloist", &f.to_string_lossy());
                s.far.exe = Some(f);
                s.far_refill(app);
            }
        });
    });
    p.on_set_key(|key| set_key(key.trim().into()));
    p.on_paste_key(|| {
        let t = spotify::clipboard().map(|t| t.trim().to_string()).filter(|t| t.len() >= 16 && !t.contains(char::is_whitespace) && !t.contains("://") && !spotify::is_client(t));
        match t {
            Some(t) => set_key(t),
            None => drop(with(|_, app| app.global::<Spot>().set_note("That isn’t a key. Copy it on Spotify’s page first.".into()))),
        }
    });
    p.on_leave(|| {
        with(|s, app| s.far_forget(app));
    });
    p.on_pick_tab(|t| turn(|w, _| *w = Where { tab: t.to_string(), ..Default::default() }));
    p.on_search(|q| turn(|w, _| *w = Where { tab: w.tab.clone(), query: q.trim().into(), open: None }));
    p.on_open(|i| turn(|w, s| w.open = s.far.cards.get(i as usize).cloned()));
    p.on_play(|i| {
        with(|s, app| s.far_play_song(app, i as usize));
    });
    p.on_menu(|i, x, y| {
        with(|s, app| {
            let Some(id) = s.far.cards.get(i as usize).map(|t| t.pin()) else { return };
            s.side_menu(app, &id, (x, y));
        });
    });
    p.on_play_all(|| {
        with(|s, app| {
            let Some(t) = s.far_open() else { return };
            if s.far.on && s.far.state.from == t.name { s.far_press(app, "toggle", 0.0) } else {
                s.far_played(&t);
                s.far_play(app, Play::From { home: t.uri, song: None })
            }
        });
    });
    p.on_play_card(|i| {
        with(|s, app| {
            let Some(t) = s.far.cards.get(i as usize).cloned() else { return };
            if s.far.on && s.far.state.from == t.name {
                return s.far_press(app, "toggle", 0.0);
            }
            s.far_played(&t);
            s.far_play(app, Play::From { home: t.uri, song: None });
        });
    });
    p.on_to_shelf(|| {
        with(|s, _| s.store.set("home", "shelf"));
        go(Place::Home, true);
    });
    p.on_queue(|i| {
        with(|s, app| {
            let Some(t) = s.far.songs.get(i as usize).cloned() else { return };
            if !s.far.on {
                return s.say(app, "Play something from Spotify first".into(), None);
            }
            s.far_say("add_to_queue", json!({"uri": t.uri}));
            s.far_say("get_queue", json!({"limit": 10}));
            s.say(app, format!("Plays next: {}", t.name), None);
        });
    });
    p.on_window(|a, n| {
        with(|s, app| {
            s.far.window = (a.max(0) as usize, n.clamp(1, 80) as usize);
            s.show_far_list(app);
        });
    });
    p.on_more(|| {
        with(|s, app| s.far_more(app));
    });
    p.on_link(|| {
        with(|s, app| {
            // From the page, what is open there; from the player, what is playing.
            let t = s.far_open().filter(|_| app.get_view() == "spotify" && app.global::<Now>().get_full() == "");
            spotify::browse(&t.map_or_else(|| s.far.state.song.link.clone(), |t| t.link));
        });
    });
    app.global::<Now>().on_open_spotify(|| {
        with(|s, _| spotify::browse(&s.far.state.song.link));
    });
}
