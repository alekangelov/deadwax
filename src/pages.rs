//! Library, playlists, artists, history, and the menus. Everything that isn't the shelf or the player.
use crate::{App, Card, Cast, Day, Item, Lib, Order, Pic, Song, State, art, count, library::{self, Kind}, model, tint, with};
use slint::{ComponentHandle, Image, Model, SharedString, Timer, TimerMode};
use std::{path::PathBuf, time::Duration};

#[derive(Clone, PartialEq, Debug)]
pub enum Place {
    Home,
    Record(String),
    Tab(String),
    List(i64),
    Artist(String),
    Settings,
    Spotify(crate::remote::Where),
}

impl Place {
    pub fn id(&self) -> String {
        match self {
            Place::Home => "home".into(),
            Place::Settings => "settings".into(),
            Place::Spotify(w) => w.open.as_ref().map_or_else(|| "spotify".into(), |t| t.pin()),
            Place::Tab(t) => format!("tab:{t}"),
            Place::Record(k) => format!("r:{k}"),
            Place::List(i) => format!("l:{i}"),
            Place::Artist(a) => format!("a:{a}"),
        }
    }
}

/// What a menu was opened on.
#[derive(Clone, Copy)]
pub enum Target {
    Song(usize, Option<usize>),
    Record(usize),
    List(i64),
    /// A small menu of the player.
    Desk,
    /// Something on the sidebar without songs of its own here: its name is in `side`.
    Side,
}

/// How to put a playlist back the way it was.
pub struct Undo {
    pub id: i64,
    pub name: String,
    pub songs: Vec<i64>,
}

pub const LIKED: i64 = -1;
const TOP: i64 = -2;
const FRESH: i64 = -3;
const TABS: [&str; 9] = ["Playlists", "Songs", "Records", "Artists", "Videos", "Podcasts", "Books", "History", "Spotify"];

/// Everything the library pages remember.
pub struct Pages {
    pub place: Place,
    pub trail: Vec<Place>,
    pub filter: String,
    pub sort: String,
    pub down: bool,
    /// Songs of the page in order, and the part of it on screen.
    pub table: Vec<usize>,
    pub window: (usize, usize),
    pub grid: Vec<String>,
    pub grid_window: (usize, usize),
    pub most: Vec<usize>,
    pub lately: Vec<usize>,
    pub cards: Vec<(String, Image)>,
    pub menu: Option<Target>,
    pub adding: bool,
    /// What the menu of a pin is about.
    side: String,
    pub undo: Option<Undo>,
    pub toast: Timer,
    pub visits: i32,
}

impl Default for Pages {
    fn default() -> Self {
        Pages {
            place: Place::Home,
            trail: vec![],
            filter: String::new(),
            sort: "title".into(),
            down: false,
            table: vec![],
            window: (0, 30),
            grid: vec![],
            grid_window: (0, 30),
            most: vec![],
            lately: vec![],
            cards: vec![],
            menu: None,
            adding: false,
            side: String::new(),
            undo: None,
            toast: Timer::default(),
            visits: 0,
        }
    }
}

/// Goes somewhere. `keep` remembers where from, for Back.
pub fn go(p: Place, keep: bool) {
    // An empty shelf is no front page when there is Spotify.
    let p = if p == Place::Home && with(|s, _| s.lib.albums.is_empty()) == Some(true) { home() } else { p };
    let done = with(|s, app| {
        let was = s.here(app);
        if keep && was != p {
            s.pages.trail.push(was);
            if s.pages.trail.len() > 40 {
                s.pages.trail.remove(0);
            }
        }
        let record = match &p {
            Place::Record(k) => s.lib.albums.iter().position(|a| a.key == *k),
            _ => None,
        };
        s.pages.place = p.clone();
        s.pages.filter.clear();
        s.pages.cards.clear();
        s.pages.visits += 1;
        let l = app.global::<Lib>();
        l.set_visit_no(s.pages.visits);
        l.set_naming(false);
        l.set_menu_open(false);
        app.set_can_back(!s.pages.trail.is_empty());
        if !matches!(p, Place::Spotify(_)) {
            s.far_away(app);
        }
        s.fill(app);
        let shown = record.map(|i| s.lib.albums[i].kind);
        (app.clone_strong(), record, shown)
    });
    let Some((app, record, shown)) = done else { return };
    match (&p, record) {
        (Place::Record(_), Some(_)) if matches!(shown, Some(Kind::Show | Kind::Book)) => app.set_view(if shown == Some(Kind::Book) { "book" } else { "show" }.into()),
        (Place::Record(_), Some(i)) => app.invoke_show_page(i as i32),
        (Place::Home | Place::Record(_), _) => app.invoke_go_home(),
        (Place::Tab(_), _) => app.set_view("library".into()),
        (Place::List(_), _) => app.set_view("list".into()),
        (Place::Artist(_), _) => app.set_view("artist".into()),
        (Place::Settings, _) => app.set_view("settings".into()),
        (Place::Spotify(_), _) => app.set_view("spotify".into()),
    }
}

/// The front page: Spotify's once that is set up, unless the shelf was asked for.
pub fn home() -> Place {
    let far = with(|s, _| s.far_ready() && (s.lib.albums.is_empty() || s.store.get("home").is_none_or(|h| h != "shelf")));
    if far == Some(true) { Place::Spotify(crate::remote::Where::home()) } else { Place::Home }
}

pub fn back() {
    let p = with(|s, _| s.pages.trail.pop()).flatten().unwrap_or_else(home);
    go(p, false);
}

/// Turns a card's id into a place.
fn place(id: &str) -> Option<Place> {
    let (kind, rest) = id.split_once(':')?;
    Some(match kind {
        "r" => Place::Record(rest.into()),
        "l" => Place::List(rest.parse().ok()?),
        "a" => Place::Artist(rest.into()),
        "tab" => Place::Tab(rest.into()),
        "t" => {
            let n: i64 = rest.parse().ok()?;
            with(|s, _| s.lib.tracks.iter().find(|t| t.id == n).map(|t| Place::Record(s.lib.albums[t.album].key.clone()))).flatten()?
        }
        _ => return None,
    })
}

pub fn visit(id: &str) {
    if id == "home" {
        return go(home(), true);
    }
    if id == "spot-home" {
        with(|s, _| s.store.set("home", "spotify"));
        return go(home(), true);
    }
    if id == "settings" {
        return go(Place::Settings, true);
    }
    if let Some(t) = crate::spotify::Thing::unpin(id) {
        return go(Place::Spotify(crate::remote::Where { open: Some(t), ..Default::default() }), true);
    }
    // What plays from Spotify has its page there.
    if id == "spotify" || id == "tab:Spotify" || id.starts_with("t:-") {
        return go(Place::Spotify(Default::default()), true);
    }
    if let Some(p) = place(id) {
        go(p, true);
    }
}

fn long(secs: f64) -> String {
    let m = (secs / 60.0).round() as i64;
    if m >= 60 { format!("{} hr {} min", m / 60, m % 60) } else { format!("{} min", m.max(1)) }
}

impl State {
    fn here(&self, app: &App) -> Place {
        if app.get_view() != "home" {
            return self.pages.place.clone();
        }
        match self.lib.albums.get(app.get_sel() as usize) {
            Some(a) if app.get_page() => Place::Record(a.key.clone()),
            _ => Place::Home,
        }
    }

    pub fn list_songs(&self, id: i64) -> Vec<usize> {
        let t = &self.lib.tracks;
        let mut all: Vec<usize> = (0..t.len()).filter(|i| !self.spoken(*i)).collect();
        match id {
            LIKED => all.retain(|i| t[*i].liked),
            TOP => {
                all.retain(|i| t[*i].plays > 0);
                all.sort_by_key(|i| std::cmp::Reverse(t[*i].plays));
                all.truncate(50);
            }
            FRESH => {
                all.sort_by_key(|i| std::cmp::Reverse(t[*i].id));
                all.truncate(50);
            }
            _ => return self.lib.lists.iter().find(|l| l.id == id).map(|l| l.tracks.clone()).unwrap_or_default(),
        }
        all
    }

    pub fn list_name(&self, id: i64) -> String {
        match id {
            LIKED => "Liked songs".into(),
            TOP => "Can’t stop playing".into(),
            FRESH => "Just added".into(),
            _ => self.lib.lists.iter().find(|l| l.id == id).map(|l| l.name.clone()).unwrap_or_default(),
        }
    }

    /// The songs behind anything with a play button.
    pub fn songs_of(&self, id: &str) -> (Vec<usize>, String) {
        let (kind, rest) = id.split_once(':').unwrap_or_default();
        match kind {
            "r" => self.lib.albums.iter().find(|a| a.key == rest).map(|a| (a.tracks.clone(), a.title.clone())).unwrap_or_default(),
            "l" => {
                let n = rest.parse().unwrap_or(0);
                (self.list_songs(n), self.list_name(n))
            }
            "a" => (self.lib.albums.iter().filter(|a| a.artist == rest && matches!(a.kind, Kind::Music | Kind::Video)).flat_map(|a| a.tracks.clone()).collect(), rest.to_string()),
            _ => Default::default(),
        }
    }

    pub fn is_live(&self, id: &str) -> bool {
        if let Some(t) = crate::spotify::Thing::unpin(id) {
            return self.far.on && self.far_from() == t.name;
        }
        !self.far.on && self.cur.is_some_and(|c| match id.split_once(':') {
            Some(("r", k)) => self.lib.albums[self.lib.tracks[c].album].key == k,
            _ => self.ctx_id == id,
        })
    }

    /// Plays a whole thing, or pauses it if it is what's playing.
    pub fn play_id(&mut self, app: &App, id: &str) {
        if self.is_live(id) {
            return self.toggle(app);
        }
        let (songs, name) = self.songs_of(id);
        let album = id.strip_prefix("r:").and_then(|k| self.lib.albums.iter().position(|a| a.key == k));
        let n = album.map_or(0, |a| self.first_of(a));
        self.play_these(app, songs, n, &name, id);
    }

    pub fn play_these(&mut self, app: &App, songs: Vec<usize>, n: usize, name: &str, id: &str) {
        let Some(&t) = songs.get(n) else { return };
        if self.cur == Some(t) && self.cold.is_none() && self.ctx_id == id {
            return self.toggle(app);
        }
        self.place_ctx(songs, n, name, id);
        self.start(app, t, 0.0);
    }

    fn mix_id(&mut self, app: &App, id: &str) {
        let (songs, name) = self.songs_of(id);
        if songs.is_empty() {
            return;
        }
        self.shuffle = true;
        app.set_shuffle(true);
        let n = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.subsec_nanos() as usize) % songs.len();
        self.ctx_id.clear();
        self.play_these(app, songs, n, &name, id);
    }

    // ---- Filling pages ----

    /// Builds whatever the current page shows.
    pub fn fill(&mut self, app: &App) {
        let l = app.global::<Lib>();
        l.set_empty("".into());
        l.set_here(self.pages.place.id().into());
        match self.pages.place.clone() {
            Place::Tab(t) => self.fill_tab(app, &t),
            Place::List(id) => self.fill_list(app, id),
            Place::Artist(a) => self.fill_artist(app, &a),
            Place::Spotify(w) => self.fill_spot(app, &w),
            Place::Record(k) if self.lib.albums.iter().any(|a| a.key == k && matches!(a.kind, Kind::Show | Kind::Book)) => {
                let i = self.lib.albums.iter().position(|a| a.key == k).unwrap_or(0);
                self.fill_show(app, i);
            }
            _ => {
                self.pages.table.clear();
                self.pages.grid.clear();
                l.set_rows(model(vec![]));
                l.set_grid(model(vec![]));
                l.set_head(Image::default());
            }
        }
        self.fill_pins(app);
    }

    fn fill_tab(&mut self, app: &App, tab: &str) {
        let l = app.global::<Lib>();
        l.set_tabs(model(TABS.map(SharedString::from).to_vec()));
        l.set_tab(tab.into());
        l.set_can_filter(tab != "History");
        l.set_head(Image::default());
        let f = self.pages.filter.to_lowercase();
        let has = |s: &str| f.is_empty() || s.to_lowercase().contains(&f);
        self.pages.table.clear();
        self.pages.grid.clear();
        let mut nothing = false;
        match tab {
            "Songs" => {
                let t = &self.lib.tracks;
                let mut all: Vec<usize> = (0..t.len()).filter(|i| !self.spoken(*i)).filter(|i| has(&t[*i].title) || has(&t[*i].artist)).collect();
                let title = |i: &usize| library::plain(&t[*i].title);
                match self.pages.sort.as_str() {
                    "album" => all.sort_by_cached_key(|i| library::plain(&self.lib.albums[t[*i].album].title)),
                    "plays" => all.sort_by_key(|i| std::cmp::Reverse(t[*i].plays)),
                    "len" => all.sort_by(|a, b| t[*a].secs.total_cmp(&t[*b].secs)),
                    _ => all.sort_by_cached_key(title),
                }
                if self.pages.down {
                    all.reverse();
                }
                l.set_sort(self.pages.sort.as_str().into());
                l.set_down(self.pages.down);
                nothing = all.is_empty();
                self.pages.table = all;
            }
            "Videos" => {
                let all = self.lib.albums.iter().filter(|a| a.kind == Kind::Video && (has(&a.title) || has(&a.artist)));
                self.pages.grid = all.map(|a| format!("r:{}", a.key)).collect();
                // A handful stands on a shelf of its own; more than that is a grid.
                let few: Vec<String> = if self.pages.grid.len() <= 14 { self.pages.grid.clone() } else { vec![] };
                let cards: Vec<Card> = few.iter().map(|k| self.card(app, k)).collect();
                if self.pages.grid.is_empty() && f.is_empty() {
                    l.set_empty("No videos yet. Add a folder with some in Settings and they show up here.".into());
                }
                l.set_strip(model(cards));
            }
            "Podcasts" => self.fill_podcasts(app),
            "Books" => self.fill_books(app),
            "Records" => {
                let mut all: Vec<&library::Album> = self.lib.albums.iter().filter(|a| a.kind == Kind::Music && (has(&a.title) || has(&a.artist))).collect();
                all.sort_by_cached_key(|a| library::plain(&a.title));
                self.pages.grid = all.iter().map(|a| format!("r:{}", a.key)).collect();
                nothing = self.pages.grid.is_empty();
            }
            "Artists" => {
                let mut all: Vec<&str> = self.lib.albums.iter().filter(|a| matches!(a.kind, Kind::Music | Kind::Video)).map(|a| a.artist.as_str()).filter(|a| has(a)).collect();
                all.sort_by_cached_key(|a| library::plain(a));
                all.dedup();
                self.pages.grid = all.iter().map(|a| format!("a:{a}")).collect();
                nothing = self.pages.grid.is_empty();
            }
            "History" => self.fill_history(app),
            _ => {
                let mine: Vec<i64> = self.lib.lists.iter().filter(|l| has(&l.name)).map(|l| l.id).collect();
                let auto: Vec<i64> = [LIKED, TOP, FRESH].into_iter().filter(|i| has(&self.list_name(*i))).collect();
                nothing = mine.is_empty() && auto.is_empty();
                let cards = |s: &mut Self, v: Vec<i64>| v.into_iter().map(|i| s.card(app, &format!("l:{i}"))).collect::<Vec<_>>();
                let (mine, auto) = (cards(self, mine), cards(self, auto));
                l.set_mine(model(mine));
                l.set_auto(model(auto));
            }
        }
        if nothing {
            l.set_empty(if f.is_empty() { "Nothing here yet. Add a folder of music in Settings, or find something on YouTube." } else { "Nothing matches that filter." }.into());
        }
        self.show_rows(app);
        self.show_grid(app);
    }

    fn fill_list(&mut self, app: &App, id: i64) {
        let l = app.global::<Lib>();
        let (songs, name) = (self.list_songs(id), self.list_name(id));
        let lay = self.titles.lay(if name.is_empty() { "Untitled" } else { &name }, "");
        l.set_lines(model(lay.lines.into_iter().map(SharedString::from).collect()));
        l.set_k(lay.k);
        l.set_name(name.as_str().into());
        l.set_own(id > 0);
        let secs: f64 = songs.iter().map(|t| self.lib.tracks[*t].secs).sum();
        let rule = match id {
            LIKED => " · every song you give a heart",
            TOP => " · your 50 most played",
            FRESH => " · the newest 50",
            _ => "",
        };
        l.set_meta(if songs.is_empty() { format!("0 songs{rule}") } else { format!("{} · {}{rule}", count(songs.len(), "song"), long(secs)) }.into());
        self.pages.table = songs;
        l.set_here_live(self.is_live(&format!("l:{id}")));
        let head = self.reel(app, id, 7, (1100, 372));
        l.set_head(head);
        self.show_rows(app);
    }

    fn fill_artist(&mut self, app: &App, name: &str) {
        let l = app.global::<Lib>();
        let mut albums: Vec<usize> = (0..self.lib.albums.len()).filter(|i| self.lib.albums[*i].artist == name && matches!(self.lib.albums[*i].kind, Kind::Music | Kind::Video)).collect();
        albums.sort_by_key(|i| std::cmp::Reverse(self.lib.albums[*i].year));
        let mut songs: Vec<usize> = albums.iter().flat_map(|a| self.lib.albums[*a].tracks.clone()).collect();
        let plays: i64 = songs.iter().map(|t| self.lib.tracks[*t].plays).sum();
        let lay = self.titles.lay(name, "");
        l.set_lines(model(lay.lines.into_iter().map(SharedString::from).collect()));
        l.set_k(lay.k);
        l.set_name(name.into());
        let heard = if plays > 0 { format!(" · you’ve played them {}", if plays == 1 { "once".into() } else { format!("{plays} times") }) } else { String::new() };
        l.set_meta(format!("{}{heard}", count(albums.len(), "record")).into());
        l.set_here_live(self.is_live(&format!("a:{name}")));
        songs.retain(|t| self.lib.tracks[*t].plays > 0);
        songs.sort_by_key(|t| std::cmp::Reverse(self.lib.tracks[*t].plays));
        songs.truncate(5);
        let rows: Vec<Song> = songs.iter().map(|t| self.song(*t, 0, true)).collect();
        l.set_most(model(rows));
        self.pages.most = songs;
        let front = albums.iter().copied().max_by_key(|a| (self.lib.albums[*a].cover, self.lib.albums[*a].tracks.iter().map(|t| self.lib.tracks[*t].plays).sum::<i64>()));
        let head = front.map(|a| self.big_card(a)).unwrap_or_default();
        l.set_head(head);
        let keys: Vec<String> = albums.iter().take(24).map(|a| format!("r:{}", self.lib.albums[*a].key)).collect();
        let cards: Vec<Card> = keys.iter().map(|k| self.card(app, k)).collect();
        l.set_strip(model(cards));
    }

    fn fill_history(&mut self, app: &App) {
        let l = app.global::<Lib>();
        let h = self.store.history();
        let top = h.days.iter().map(|d| d.2).fold(3600.0, f64::max);
        let total: f64 = h.days.iter().map(|d| d.2).sum();
        let mins = (total / 60.0).round() as i64;
        l.set_month(h.month.as_str().into());
        l.set_month_h((mins / 60).to_string().into());
        l.set_month_m((mins % 60).to_string().into());
        let days = h.days.iter().map(|(n, label, secs)| Day {
            share: (secs / top) as f32,
            label: label.as_str().into(),
            val: if *secs > 0.0 { long(*secs) } else { "Nothing".into() }.into(),
            tick: if n % 7 == 1 { n.to_string().into() } else { "".into() },
        });
        l.set_days(model(days.collect()));
        let find = |s: &Self, id: i64| s.lib.tracks.iter().position(|t| t.id == id);
        let most: Vec<usize> = self.list_songs(TOP).into_iter().take(6).collect();
        let best = most.first().map_or(1, |t| self.lib.tracks[*t].plays).max(1) as f32;
        let rows: Vec<Song> = most.iter().map(|t| Song { share: self.lib.tracks[*t].plays as f32 / best, ..self.song(*t, 0, true) }).collect();
        l.set_most(model(rows));
        self.pages.most = most;
        let lately: Vec<(usize, String)> = h.lately.into_iter().filter_map(|(id, when)| Some((find(self, id)?, when))).collect();
        let rows: Vec<Song> = lately.iter().map(|(t, w)| Song { no: w.as_str().into(), ..self.song(*t, 0, true) }).collect();
        l.set_lately(model(rows));
        self.pages.lately = lately.into_iter().map(|x| x.0).collect();
    }

    pub fn fill_pins(&mut self, app: &App) {
        let ids: Vec<String> = self.pins().into_iter().filter(|id| if id.starts_with("s:") { self.far_ready() } else { !self.songs_of(id).1.is_empty() }).collect();
        let cards: Vec<Card> = ids.iter().map(|id| self.pin_card(id)).collect();
        app.global::<Lib>().set_pins(model(cards));
        self.far_send();
        self.show_can_pin(app);
    }

    /// Is this a page that can go on the sidebar, and is it there?
    fn show_can_pin(&self, app: &App) {
        let (l, id) = (app.global::<Lib>(), self.pages.place.id());
        let can = ["r:", "l:", "a:", "s:"].iter().any(|k| id.starts_with(k));
        l.set_can_pin(can);
        l.set_pinned(can && self.pins().contains(&id));
    }

    fn flip_pin(&mut self, app: &App, id: String) {
        let mut pins = self.pins();
        let at = pins.iter().position(|p| *p == id);
        match at {
            Some(i) => drop(pins.remove(i)),
            None => pins.push(id),
        }
        self.store.set("pins", &pins.join("\n"));
        self.fill_pins(app);
        self.say(app, if at.is_some() { "Off the sidebar" } else { "On the sidebar" }.into(), None);
    }

    /// For what has no other menu: artists, and things from Spotify.
    pub fn side_menu(&mut self, app: &App, id: &str, at: (f32, f32)) {
        let t = crate::spotify::Thing::unpin(id);
        let (title, sub) = match &t {
            Some(t) => (t.name.clone(), "Spotify".to_string()),
            None => (id.split_once(':').map_or("", |x| x.1).to_string(), "Artist".into()),
        };
        let item = |id: &str, text: &str| Item { id: id.into(), text: text.into(), ..Default::default() };
        let mut items = vec![item("open", "Open"), item("pin", if self.pins().iter().any(|p| p == id) { "Unpin from sidebar" } else { "Pin to sidebar" })];
        if t.is_some() {
            items.push(item("link", "Open in Spotify"));
        }
        self.pages.menu = Some(Target::Side);
        self.pages.side = id.into();
        self.menu_at(app, &title, &sub, items, at);
    }

    pub fn pins(&self) -> Vec<String> {
        self.store.get("pins").unwrap_or_default().lines().map(String::from).collect()
    }

    fn pin_card(&mut self, id: &str) -> Card {
        if let Some(t) = crate::spotify::Thing::unpin(id) {
            let pic = self.far_pic(&t.cover, 300);
            return Card { id: id.into(), title: t.name.as_str().into(), pic, tint: tint(&t.uri), live: self.is_live(id), ..Default::default() };
        }
        let album = match id.split_once(':') {
            Some(("r", k)) => self.lib.albums.iter().position(|a| a.key == k),
            _ => self.songs_of(id).0.first().map(|t| self.lib.tracks[*t].album),
        };
        let pic = album.map(|a| self.thumb(a)).unwrap_or_default();
        Card { id: id.into(), title: self.songs_of(id).1.into(), pic, tint: tint(id), live: self.is_live(id), ..Default::default() }
    }

    pub fn card(&mut self, app: &App, id: &str) -> Card {
        let (kind, rest) = id.split_once(':').unwrap_or_default();
        let mut c = Card { id: id.into(), live: self.is_live(id), tint: tint(rest), ..Default::default() };
        match kind {
            "r" => {
                let Some(i) = self.lib.albums.iter().position(|a| a.key == rest) else { return c };
                let a = self.lib.albums[i].clone();
                let lay = self.titles.lay(&a.title, &a.artist);
                c.title = a.title.as_str().into();
                c.sub = match self.pages.place {
                    Place::Artist(_) => format!("{}{}", if a.year > 0 { format!("{} · ", a.year) } else { String::new() }, count(a.tracks.len(), "song")).into(),
                    _ => a.artist.as_str().into(),
                };
                c.lines = model(lay.lines.into_iter().map(SharedString::from).collect());
                (c.k, c.title_len) = (lay.k, lay.title);
                c.pic = self.small_card(i);
            }
            "a" => {
                let mine: Vec<usize> = (0..self.lib.albums.len()).filter(|i| self.lib.albums[*i].artist == rest).collect();
                c.title = rest.into();
                c.sub = count(mine.len(), "record").into();
                if let Some(i) = mine.iter().copied().max_by_key(|i| self.lib.albums[*i].cover) {
                    c.pic = self.small_card(i);
                }
            }
            _ => {
                let n = rest.parse().unwrap_or(0);
                c.title = self.list_name(n).into();
                c.sub = count(self.list_songs(n).len(), "song").into();
                c.pic = self.reel(app, n, 3, (460, 248));
                c.tint = slint::Color::from_rgb_u8(0x14, 0x14, 0x16);
            }
        }
        c
    }

    /// A picture for a page, from memory or on its way.
    fn picture_for(&mut self, key: String, order: impl FnOnce(String) -> Order) -> Image {
        if let Some(c) = self.pages.cards.iter().find(|c| c.0 == key) {
            return c.1.clone();
        }
        if self.asked.insert(key.clone()) {
            let _ = self.pics.send(order(key));
        }
        Image::default()
    }

    fn small_card(&mut self, i: usize) -> Image {
        let a = &self.lib.albums[i];
        if !a.cover {
            return Image::default();
        }
        let path = self.picture(&a.key, "b");
        self.picture_for(format!("card r:{}", a.key.clone()), |key| Order::Card { key, path, side: 380 })
    }

    pub fn big_card(&mut self, i: usize) -> Image {
        let a = &self.lib.albums[i];
        if !a.cover {
            return Image::default();
        }
        let path = self.picture(&a.key, "b");
        self.picture_for("head".into(), |key| Order::Card { key, path, side: 1000 })
    }

    /// Slices of the records in a playlist, side by side.
    fn reel(&mut self, _app: &App, id: i64, n: usize, size: (u32, u32)) -> Image {
        let mut albums: Vec<usize> = Vec::new();
        for t in self.list_songs(id) {
            let a = self.lib.tracks[t].album;
            if !albums.contains(&a) && self.lib.albums[a].cover {
                albums.push(a);
            }
            if albums.len() == n {
                break;
            }
        }
        if albums.is_empty() {
            return Image::default();
        }
        let parts: Vec<(PathBuf, f32)> = albums.iter().map(|a| (self.picture(&self.lib.albums[*a].key, "b"), self.lib.albums[*a].cut)).collect();
        let key = if n == 7 { "head".to_string() } else { format!("card l:{id}") };
        self.picture_for(key, |key| Order::Reel { key, parts, size })
    }

    /// A page picture has arrived: put it wherever it belongs.
    pub fn got_card(&mut self, app: &App, key: String, px: Option<crate::Pixels>) {
        self.asked.remove(&key);
        let Some(px) = px else { return };
        let img = Image::from_rgba8(px);
        let l = app.global::<Lib>();
        if key == "head" {
            if matches!(self.pages.place, Place::List(_) | Place::Artist(_) | Place::Record(_)) {
                l.set_head(img);
            }
            return;
        }
        let album = key.strip_prefix("card r:").and_then(|k| self.lib.albums.iter().find(|a| a.key == k)).map(|a| format!("a:{}", a.artist));
        let id = key.trim_start_matches("card ").to_string();
        let c = app.global::<Cast>();
        let mut lead = c.get_lead();
        if lead.id == id.as_str() {
            lead.pic = img.clone();
            c.set_lead(lead);
        }
        for m in [l.get_grid(), l.get_strip(), l.get_mine(), l.get_auto(), c.get_shows(), c.get_books()] {
            for i in 0..m.row_count() {
                let Some(mut c) = m.row_data(i) else { continue };
                if c.id == id.as_str() || (c.pic.size().width == 0 && Some(c.id.as_str()) == album.as_deref()) {
                    c.pic = img.clone();
                    m.set_row_data(i, c);
                }
            }
        }
        self.pages.cards.push((key, img));
        if self.pages.cards.len() > if self.light { 40 } else { 90 } {
            self.pages.cards.remove(0);
        }
    }

    pub fn show_rows(&mut self, app: &App) {
        let (first, n) = self.pages.window;
        let first = first.min(self.pages.table.len().saturating_sub(1));
        let end = (first + n).min(self.pages.table.len());
        let songs = matches!(self.pages.place, Place::Tab(_));
        let letter = |s: &Self, i: usize| -> String {
            library::plain(&s.lib.tracks[s.pages.table[i]].title).chars().next().map(|c| if c.is_alphabetic() { c.to_uppercase().collect() } else { "#".into() }).unwrap_or_default()
        };
        let rows: Vec<Song> = (first..end)
            .map(|i| {
                let mut r = self.song(self.pages.table[i], i + 1, true);
                if songs {
                    let show = self.pages.sort == "title" && (i == 0 || letter(self, i) != letter(self, i - 1));
                    r.no = if show { letter(self, i).into() } else { "".into() };
                }
                r
            })
            .collect();
        let l = app.global::<Lib>();
        l.set_rows_first(first as i32);
        l.set_rows(model(rows));
        l.set_total(self.pages.table.len() as i32);
    }

    fn show_grid(&mut self, app: &App) {
        let (first, n) = self.pages.grid_window;
        let first = if first < self.pages.grid.len() { first } else { 0 };
        let ids: Vec<String> = self.pages.grid.iter().skip(first).take(n).cloned().collect();
        let cards: Vec<Card> = ids.iter().map(|id| self.card(app, id)).collect();
        let l = app.global::<Lib>();
        l.set_grid_first(first as i32);
        l.set_grid(model(cards));
        l.set_grid_total(self.pages.grid.len() as i32);
    }

    /// The song or the play button changed: refresh what is marked as playing.
    pub fn mark_live(&mut self, app: &App) {
        let l = app.global::<Lib>();
        for m in [l.get_grid(), l.get_strip(), l.get_mine(), l.get_auto(), l.get_pins()] {
            for i in 0..m.row_count() {
                let Some(mut c) = m.row_data(i) else { continue };
                let live = self.is_live(&c.id);
                if c.live != live {
                    c.live = live;
                    m.set_row_data(i, c);
                }
            }
        }
        for m in [l.get_rows(), l.get_most(), l.get_lately()] {
            for i in 0..m.row_count() {
                let Some(mut r) = m.row_data(i) else { continue };
                let live = self.cur.is_some_and(|c| self.lib.tracks[c].id as i32 == r.id);
                if r.live != live {
                    r.live = live;
                    m.set_row_data(i, r);
                }
            }
        }
        l.set_here_live(self.is_live(&self.pages.place.id()));
    }

    // ---- Changing things ----

    pub fn say(&mut self, app: &App, text: String, undo: Option<Undo>) {
        let l = app.global::<Lib>();
        l.set_can_undo(undo.is_some());
        l.set_toast(text.into());
        self.pages.undo = undo;
        self.pages.toast.start(TimerMode::SingleShot, Duration::from_millis(4500), || {
            with(|s, app| {
                app.global::<Lib>().set_toast("".into());
                s.pages.undo = None;
            });
        });
    }

    fn keep_list(&self, id: i64) -> Undo {
        Undo { id, name: self.list_name(id), songs: self.list_songs(id).iter().map(|t| self.lib.tracks[*t].id).collect() }
    }

    fn write_list(&mut self, app: &App, id: i64, songs: Vec<usize>) {
        let ids: Vec<i64> = songs.iter().map(|t| self.lib.tracks[*t].id).collect();
        self.store.set_list(id, &ids);
        if let Some(l) = self.lib.lists.iter_mut().find(|l| l.id == id) {
            l.tracks = songs;
        }
        self.pages.cards.retain(|c| c.0 != format!("card l:{id}") && c.0 != "head");
        if app.get_view() != "home" {
            self.fill(app);
        }
    }

    pub fn new_list(&mut self, songs: Vec<usize>, name: &str) -> i64 {
        let ids: Vec<i64> = songs.iter().map(|t| self.lib.tracks[*t].id).collect();
        let id = self.store.new_list(name, None);
        self.store.set_list(id, &ids);
        self.lib.lists.insert(0, library::List { id, name: name.into(), tracks: songs });
        id
    }

    fn add_to(&mut self, app: &App, id: i64, songs: Vec<usize>) {
        let undo = self.keep_list(id);
        let mut all = self.list_songs(id);
        let new: Vec<usize> = songs.into_iter().filter(|t| !all.contains(t)).collect();
        let name = self.list_name(id);
        if new.is_empty() {
            return self.say(app, format!("Already in {name}"), None);
        }
        all.extend(new);
        self.write_list(app, id, all);
        self.say(app, format!("Added to {name}"), Some(undo));
    }

    pub fn like(&mut self, app: &App, id: i64) {
        let Some(t) = self.lib.tracks.iter().position(|t| t.id == id).filter(|t| !self.spoken(*t)) else { return };
        let on = !self.lib.tracks[t].liked;
        self.lib.tracks[t].liked = on;
        self.store.like(id, on);
        self.refresh_song(app, t);
        let l = app.global::<Lib>();
        for m in [l.get_rows(), l.get_most(), l.get_lately()] {
            for i in 0..m.row_count() {
                if let Some(mut r) = m.row_data(i).filter(|r| r.id as i64 == id) {
                    r.liked = on;
                    m.set_row_data(i, r);
                }
            }
        }
    }

    // ---- Menus ----

    fn open_menu(&mut self, app: &App, t: Target, at: Option<(f32, f32)>) {
        self.pages.menu = Some(t);
        let mut items: Vec<Item> = Vec::new();
        let mut add = |id: &str, text: &str| items.push(Item { id: id.into(), text: text.into(), ..Default::default() });
        add("next", "Play next");
        add("queue", "Add to queue");
        let pin = |s: &Self, id: String| if s.pins().contains(&id) { "Unpin from sidebar" } else { "Pin to sidebar" };
        let (title, sub, album) = match t {
            Target::Song(i, _) => {
                let x = &self.lib.tracks[i];
                match self.kind(i) {
                    Kind::Show => {
                        add("done", if self.is_done(i) { "Mark as not finished" } else { "Mark as finished" });
                        add("save", if self.is_saved(i) { "Delete the download" } else { "Download" });
                    }
                    Kind::Book => {}
                    _ => add("like", if x.liked { "Unlike" } else { "Like" }),
                }
                (x.title.clone(), x.artist.clone(), Some(x.album))
            }
            Target::Record(i) => {
                let a = &self.lib.albums[i];
                if matches!(a.kind, Kind::Music | Kind::Video) {
                    add("shuffle", "Shuffle");
                }
                (a.title.clone(), a.artist.clone(), Some(i))
            }
            Target::List(id) => {
                add("shuffle", "Shuffle");
                add("pin", pin(self, format!("l:{id}")));
                if id > 0 {
                    add("rename", "Rename");
                    add("erase", "Delete");
                }
                (self.list_name(id), count(self.list_songs(id).len(), "song"), None)
            }
            Target::Desk | Target::Side => return,
        };
        if !matches!(t, Target::List(_)) {
            items.push(Item { id: "add".into(), text: "Add to playlist".into(), chev: true, open: self.pages.adding, ..Default::default() });
            if self.pages.adding {
                items.push(Item { id: "new".into(), text: "New playlist".into(), inner: true, ..Default::default() });
                items.extend(self.lib.lists.iter().map(|l| Item { id: format!("to:{}", l.id).into(), text: l.name.as_str().into(), inner: true, ..Default::default() }));
            }
        }
        let mut add = |id: &str, text: &str, rule: bool| items.push(Item { id: id.into(), text: text.into(), rule, ..Default::default() });
        match t {
            Target::Song(i, row) => {
                match self.kind(i) {
                    Kind::Show => add("record", "Go to show", false),
                    Kind::Book => add("record", "Go to book", false),
                    k => {
                        add("artist", "Go to artist", false);
                        add("record", if k == Kind::Video { "Go to video" } else { "Go to record" }, false);
                        add("mix", "Start a mix from this", false);
                    }
                }
                if self.lib.tracks[i].path.to_str().is_some_and(|p| p.contains(':') && !p.starts_with("youtube:") && !p.starts_with("http")) {
                    add("folder", "Show in folder", false);
                }
                if let Some(r) = row {
                    if r > 0 {
                        add("up", "Move up", true);
                    }
                    if r + 1 < self.pages.table.len() {
                        add("down", "Move down", r == 0);
                    }
                    add("out", "Take out of playlist", false);
                }
            }
            Target::Record(i) => {
                let a = &self.lib.albums[i];
                if matches!(a.kind, Kind::Music | Kind::Video) {
                    add("artist", "Go to artist", false);
                }
                if a.kind == Kind::Book {
                    add("finish", "Mark as finished", false);
                    add("again", "Start from the beginning", false);
                }
                if a.kind == Kind::Show {
                    add("unfollow", "Unfollow", true);
                }
                add("pin", pin(self, format!("r:{}", a.key)), false);
                if a.key.starts_with("yt") {
                    add("remove", "Remove from shelf", true);
                }
            }
            Target::List(_) | Target::Desk | Target::Side => {}
        }
        let l = app.global::<Lib>();
        l.set_menu(model(items));
        l.set_menu_title(title.into());
        l.set_menu_sub(sub.into());
        l.set_menu_pic(album.is_some());
        let thumb = album.map(|a| self.thumb(a)).unwrap_or_default();
        l.set_menu_thumb(thumb);
        if let Some(a) = album {
            l.set_menu_tint(tint(&self.lib.albums[a].key));
        }
        if let Some((x, y)) = at {
            l.set_menu_x(x);
            l.set_menu_y(y);
        }
        l.set_menu_open(true);
    }

    /// A plain menu: a heading and a few choices.
    pub fn menu_at(&mut self, app: &App, title: &str, sub: &str, items: Vec<Item>, at: (f32, f32)) {
        let l = app.global::<Lib>();
        l.set_menu(model(items));
        l.set_menu_title(title.into());
        l.set_menu_sub(sub.into());
        l.set_menu_pic(false);
        l.set_menu_x(at.0);
        l.set_menu_y(at.1);
        l.set_menu_open(true);
    }

    /// Does what was picked. Some choices lead to another page, which has to wait until this is over.
    fn pick(&mut self, app: &App, what: &str) -> Option<Place> {
        let t = self.pages.menu?;
        let l = app.global::<Lib>();
        if what == "add" {
            self.pages.adding = !self.pages.adding;
            self.open_menu(app, t, None);
            return None;
        }
        l.set_menu_open(false);
        if matches!(t, Target::Desk) {
            self.deck_pick(app, what);
            return None;
        }
        if matches!(t, Target::Side) {
            let id = self.pages.side.clone();
            match (what, crate::spotify::Thing::unpin(&id)) {
                ("pin", _) => self.flip_pin(app, id),
                ("link", Some(t)) => crate::spotify::browse(&t.link),
                ("open", Some(t)) => return Some(Place::Spotify(crate::remote::Where { open: Some(t), ..Default::default() })),
                ("open", None) => return place(&id),
                _ => {}
            }
            return None;
        }
        self.pages.adding = false;
        let (songs, id) = match t {
            Target::Song(i, _) => (vec![i], format!("t:{i}")),
            Target::Record(i) => (self.lib.albums[i].tracks.clone(), format!("r:{}", self.lib.albums[i].key)),
            Target::List(n) => (self.list_songs(n), format!("l:{n}")),
            Target::Desk | Target::Side => return None,
        };
        let album = match t {
            Target::Song(i, _) => Some(self.lib.tracks[i].album),
            Target::Record(i) => Some(i),
            _ => None,
        };
        match what {
            "next" => {
                self.queue.splice(0..0, songs);
                self.line_up();
                self.show_queue(app);
                self.say(app, "Playing next".into(), None);
            }
            "queue" => {
                self.queue.extend(songs);
                self.line_up();
                self.show_queue(app);
                self.say(app, "Added to queue".into(), None);
            }
            "like" => self.like(app, self.lib.tracks[songs[0]].id),
            "shuffle" => self.mix_id(app, &id),
            "done" => self.mark_done(app, songs[0], !self.is_done(songs[0])),
            "save" => self.save_ep(app, self.lib.tracks[songs[0]].id - library::EPISODE),
            "finish" | "again" => self.mark_done(app, songs[0], what == "finish"),
            "unfollow" => {
                if let Target::Record(i) = t {
                    let here = self.pages.place == Place::Record(self.lib.albums[i].key.clone());
                    self.unfollow(app, i);
                    if here {
                        return Some(Place::Tab("Podcasts".into()));
                    }
                }
            }
            "new" => {
                let name = if songs.len() > 1 { self.songs_of(&id).1 } else { "New playlist".into() };
                let n = self.new_list(songs, &name);
                self.say(app, format!("Made {name}"), None);
                return Some(Place::List(n));
            }
            "artist" => return album.map(|a| Place::Artist(self.lib.albums[a].artist.clone())),
            "record" => return album.map(|a| Place::Record(self.lib.albums[a].key.clone())),
            "mix" => {
                let mix = self.mix_from(songs[0], 50);
                let name = format!("a mix from {}", self.lib.tracks[songs[0]].title);
                self.play_these(app, mix, 0, &name, "mix");
            }
            "folder" => {
                let _ = std::process::Command::new("explorer").arg("/select,").arg(&self.lib.tracks[songs[0]].path).spawn();
            }
            "pin" => {
                self.flip_pin(app, id);
            }
            "rename" => {
                if let Target::List(n) = t {
                    // The name is edited on the playlist's own page.
                    let app = app.as_weak();
                    Timer::single_shot(Duration::from_millis(30), move || {
                        if let Some(app) = app.upgrade() {
                            app.global::<Lib>().set_naming(true);
                        }
                    });
                    return Some(Place::List(n));
                }
            }
            "erase" => {
                if let Target::List(n) = t {
                    return self.erase(app, n);
                }
            }
            "remove" => {
                if let Target::Record(i) = t {
                    let app = app.as_weak();
                    Timer::single_shot(Duration::ZERO, move || {
                        if let Some(app) = app.upgrade() {
                            app.invoke_remove(i as i32);
                        }
                    });
                }
            }
            "up" | "down" | "out" => {
                if let (Target::Song(_, Some(r)), Place::List(n)) = (t, self.pages.place.clone()) {
                    let undo = self.keep_list(n);
                    let mut all = self.list_songs(n);
                    match what {
                        "up" if r > 0 => all.swap(r, r - 1),
                        "down" if r + 1 < all.len() => all.swap(r, r + 1),
                        "out" if r < all.len() => {
                            all.remove(r);
                        }
                        _ => {}
                    }
                    self.write_list(app, n, all);
                    if what == "out" {
                        self.say(app, "Taken out".into(), Some(undo));
                    }
                }
            }
            _ => {
                if let Some(n) = what.strip_prefix("to:").and_then(|n| n.parse().ok()) {
                    self.add_to(app, n, songs);
                }
            }
        }
        None
    }

    fn erase(&mut self, app: &App, id: i64) -> Option<Place> {
        let undo = self.keep_list(id);
        self.store.drop_list(id);
        self.lib.lists.retain(|l| l.id != id);
        self.pages.trail.retain(|p| *p != Place::List(id));
        self.say(app, format!("Deleted {}", undo.name), Some(undo));
        self.fill_pins(app);
        Some(Place::Tab("Playlists".into()))
    }

    /// Songs that go with this one: the same artist first, then the rest of the library, shuffled.
    pub fn mix_from(&self, t: usize, n: usize) -> Vec<usize> {
        let who = &self.lib.tracks[t].artist;
        let mut seed = std::time::UNIX_EPOCH.elapsed().map_or(1, |d| d.as_nanos() as u64) | 1;
        let mut dice = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed >> 11
        };
        let mut all: Vec<(u64, usize)> = (0..self.lib.tracks.len())
            .filter(|i| *i != t && self.kind(*i) == Kind::Music && self.lib.tracks[*i].secs < 1200.0)
            .map(|i| {
                let x = &self.lib.tracks[i];
                // A third of the luck for strangers; hearts and the same artist come sooner.
                let pull = 1 + if x.artist == *who { 5 } else { 0 } + if x.liked { 2 } else { 0 };
                (dice() / pull, i)
            })
            .collect();
        all.sort();
        std::iter::once(t).chain(all.into_iter().map(|x| x.1)).take(n).collect()
    }
}

pub fn wire(app: &App) {
    let l = app.global::<Lib>();
    l.on_visit(|id| visit(&id));
    l.on_back(back);
    l.on_pick_tab(|t| if t == "Spotify" { go(Place::Spotify(Default::default()), true) } else { go(Place::Tab(t.to_string()), false) });
    l.on_filter(|f| {
        with(|s, app| {
            s.pages.filter = f.trim().to_string();
            s.fill(app);
        });
    });
    l.on_sort_by(|k| {
        with(|s, app| {
            s.pages.down = s.pages.sort == k.as_str() && !s.pages.down;
            s.pages.sort = k.to_string();
            s.fill(app);
        });
    });
    l.on_window(|a, n| {
        with(|s, app| {
            s.pages.window = (a.max(0) as usize, n.max(1) as usize);
            s.show_rows(app);
        });
    });
    l.on_grid_window(|a, n| {
        with(|s, app| {
            s.pages.grid_window = (a.max(0) as usize, n.max(1) as usize);
            s.show_grid(app);
        });
    });
    l.on_play(|id| {
        with(|s, app| s.play_id(app, &id));
    });
    l.on_mix(|id| {
        with(|s, app| s.mix_id(app, &id));
    });
    l.on_play_row(|i| {
        with(|s, app| {
            let (id, name) = match &s.pages.place {
                Place::List(n) => (s.pages.place.id(), s.list_name(*n)),
                p => (p.id(), "your songs".into()),
            };
            s.play_these(app, s.pages.table.clone(), i as usize, &name, &id);
        });
    });
    l.on_play_most(|i| {
        with(|s, app| {
            let name = if matches!(s.pages.place, Place::Artist(_)) { app.global::<Lib>().get_name().to_string() } else { "most played".into() };
            s.play_these(app, s.pages.most.clone(), i as usize, &name, "most");
        });
    });
    l.on_play_lately(|i| {
        with(|s, app| s.play_these(app, s.pages.lately.clone(), i as usize, "what you played lately", "lately"));
    });
    l.on_move_row(|a, b| {
        with(|s, app| {
            let (Place::List(id), a, b) = (s.pages.place.clone(), a as usize, b as usize) else { return };
            let mut all = s.list_songs(id);
            if id > 0 && a != b && a < all.len() && b < all.len() {
                let t = all.remove(a);
                all.insert(b, t);
                s.write_list(app, id, all);
            }
        });
    });
    l.on_like(|id| {
        with(|s, app| s.like(app, id as i64));
    });
    l.on_new_list(|| {
        if let Some(id) = with(|s, _| s.new_list(vec![], "New playlist")) {
            go(Place::List(id), true);
            with(|_, app| app.global::<Lib>().set_naming(true));
        }
    });
    l.on_rename(|name| {
        with(|s, app| {
            app.global::<Lib>().set_naming(false);
            let name = name.trim();
            if let (Place::List(id), false) = (s.pages.place.clone(), name.is_empty()) {
                s.store.rename_list(id, name);
                if let Some(l) = s.lib.lists.iter_mut().find(|l| l.id == id) {
                    l.name = name.into();
                }
                s.fill(app);
            }
        });
    });
    l.on_erase(|| {
        let p = with(|s, app| match s.pages.place {
            Place::List(id) if id > 0 => s.erase(app, id),
            _ => None,
        });
        if let Some(p) = p.flatten() {
            go(p, false);
        }
    });
    l.on_song_menu(|id, row, x, y| {
        with(|s, app| {
            let Some(t) = s.lib.tracks.iter().position(|t| t.id == id as i64) else { return };
            s.pages.adding = false;
            s.open_menu(app, Target::Song(t, usize::try_from(row).ok()), Some((x, y)));
        });
    });
    l.on_card_menu(|id, x, y| {
        with(|s, app| {
            let t = match id.split_once(':') {
                Some(("r", k)) => s.lib.albums.iter().position(|a| a.key == k).map(Target::Record),
                Some(("l", n)) => n.parse().ok().map(Target::List),
                _ => None,
            };
            if let Some(t) = t {
                s.pages.adding = false;
                s.open_menu(app, t, Some((x, y)));
            } else {
                s.side_menu(app, &id, (x, y));
            }
        });
    });
    l.on_pin_here(|| {
        with(|s, app| {
            let id = s.pages.place.id();
            s.flip_pin(app, id);
        });
    });
    l.on_menu_pick(|what| {
        if let Some(p) = with(|s, app| s.pick(app, &what)).flatten() {
            go(p, true);
        }
        with(|_, app| app.invoke_take_keys());
    });
    l.on_undo(|| {
        with(|s, app| {
            app.global::<Lib>().set_toast("".into());
            let Some(u) = s.pages.undo.take() else { return };
            let songs: Vec<usize> = u.songs.iter().filter_map(|id| s.lib.tracks.iter().position(|t| t.id == *id)).collect();
            if !s.lib.lists.iter().any(|l| l.id == u.id) {
                s.store.new_list(&u.name, Some(u.id));
                s.lib.lists.insert(0, library::List { id: u.id, name: u.name, tracks: vec![] });
            }
            s.write_list(app, u.id, songs);
        });
    });
}

/// Paints page pictures on the picture thread.
pub fn paint(order: Order) -> Option<(Pic, String, Option<crate::Pixels>)> {
    Some(match order {
        Order::Card { key, path, side } => (Pic::Card, key, art::card(&path, side)),
        Order::Reel { key, parts, size } => (Pic::Card, key, art::reel(&parts, size)),
        _ => return None,
    })
}
