//! Podcasts and audiobooks on the pages, where the listener is in them, downloads, and video.
use crate::{
    App, Card, Cast, Chapter, Ep, Lib, Now, State, art, count,
    library::{EPISODE, Kind, Store},
    model,
    pages::{self, Place, go},
    shows::{self, Item},
    tint, video, with,
    youtube::Stop,
};
use slint::{ComponentHandle, Image, Model, SharedString};
use std::{collections::HashMap, path::PathBuf, sync::atomic::Ordering::Relaxed};

#[derive(Default)]
pub struct Casts {
    /// Chapters inside the track being played, and which track that is.
    marks: Vec<shows::Chapter>,
    marks_of: Option<i64>,
    mark: usize,
    /// Where the place was last written down.
    kept: f64,
    /// Downloads on their way, with how far they are.
    loads: HashMap<i64, (Stop, f32)>,
    /// Shows found on the web.
    pub found: Vec<shows::Found>,
    window: (usize, usize),
    /// Chapters of the last book looked at.
    book: Option<(String, Vec<shows::Chapter>)>,
    film: Option<(i64, video::Video)>,
    /// A video Windows can't show, so it isn't tried over and over.
    dark: Option<i64>,
}

/// "27 Dec", with the year if it isn't this one.
fn day(secs: i64) -> String {
    let civil = |s: i64| {
        let z = s.div_euclid(86400) + 719468;
        let (era, doe) = (z.div_euclid(146097), z.rem_euclid(146097));
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        (yoe + era * 400 + (m <= 2) as i64, m, doy - (153 * mp + 2) / 5 + 1)
    };
    if secs <= 0 {
        return String::new();
    }
    let (y, m, d) = civil(secs);
    let now = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs() as i64);
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][m as usize - 1];
    if y == civil(now).0 { format!("{d} {month}") } else { format!("{d} {month} {y}") }
}

pub fn span(secs: f64) -> String {
    let m = (secs / 60.0).round() as i64;
    if m >= 60 { format!("{} h {} min", m / 60, m % 60) } else { format!("{} min", m.max(1)) }
}

impl State {
    pub fn kind(&self, t: usize) -> Kind {
        self.lib.albums[self.lib.tracks[t].album].kind
    }

    pub fn spoken(&self, t: usize) -> bool {
        matches!(self.kind(t), Kind::Show | Kind::Book)
    }

    /// Seconds of a book before this part of it.
    fn before(&self, t: usize) -> f64 {
        let a = &self.lib.albums[self.lib.tracks[t].album];
        a.tracks.iter().take_while(|x| **x != t).map(|x| self.lib.tracks[*x].secs).sum()
    }

    fn whole(&self, album: usize) -> f64 {
        self.lib.albums[album].tracks.iter().map(|t| self.lib.tracks[*t].secs).sum()
    }

    fn item(&self, t: usize) -> Item {
        let x = &self.lib.tracks[t];
        match self.kind(t) {
            Kind::Show => Item::Episode(x.id - EPISODE),
            _ => book_item(&self.lib.albums[x.album].key),
        }
    }

    /// Writes down where the listener is.
    pub fn remember(&mut self) {
        let Some(c) = self.cur.filter(|c| self.spoken(*c)) else { return };
        let at = self.at();
        if at < 3.0 {
            return;
        }
        self.casts.kept = at;
        let (at, secs) = match self.kind(c) {
            Kind::Book => (self.before(c) + at, self.whole(self.lib.tracks[c].album)),
            _ => (at, self.lib.tracks[c].secs),
        };
        let _ = shows::save_position(&self.store.db, &self.item(c), at, secs);
    }

    /// A track was heard to its end.
    pub fn finish(&mut self, t: usize) {
        if !self.spoken(t) {
            return;
        }
        let item = self.item(t);
        if self.kind(t) == Kind::Show {
            let _ = shows::mark_finished(&self.store.db, &item, true);
        } else {
            let (at, all) = (self.before(t) + self.lib.tracks[t].secs, self.whole(self.lib.tracks[t].album));
            let _ = shows::save_position(&self.store.db, &item, at, all);
        }
    }

    /// Where to go on in a track.
    pub fn resume(&self, t: usize) -> f64 {
        if !self.spoken(t) {
            return 0.0;
        }
        let (at, _) = shows::position(&self.store.db, &self.item(t)).unwrap_or_default();
        let secs = self.lib.tracks[t].secs;
        let at = if self.kind(t) == Kind::Book { at - self.before(t) } else { at };
        if at > 0.0 && (secs <= 0.0 || at < secs) { at } else { 0.0 }
    }

    /// Which track the big play button of a show or book starts.
    pub fn first_of(&self, album: usize) -> usize {
        let a = &self.lib.albums[album];
        match a.kind {
            Kind::Book => {
                let at = shows::position(&self.store.db, &book_item(&a.key)).unwrap_or_default().0;
                let mut sum = 0.0;
                a.tracks
                    .iter()
                    .position(|t| {
                        sum += self.lib.tracks[*t].secs;
                        at < sum
                    })
                    .unwrap_or(0)
            }
            Kind::Show => {
                let on = shows::in_progress(&self.store.db, 100).unwrap_or_default();
                let find = |id: i64| a.tracks.iter().position(|t| self.lib.tracks[*t].id == id + EPISODE);
                let going = on.iter().find_map(|p| if let Item::Episode(id) = p.item { find(id) } else { None });
                going
                    .or_else(|| {
                        let all = shows::episodes(&self.store.db, show_id(&a.key)?, 0, 200).ok()?;
                        find(all.iter().find(|e| !e.finished)?.id)
                    })
                    .unwrap_or(0)
            }
            _ => 0,
        }
    }

    // ---- Chapters ----

    /// Finds the chapters of what is playing, off to the side.
    pub fn show_marks(&mut self, app: &App) {
        let n = app.global::<Now>();
        let Some(c) = self.cur else { return };
        n.set_spoken(self.spoken(c));
        n.set_has_video(self.kind(c) == Kind::Video && self.casts.dark != Some(self.lib.tracks[c].id));
        let id = self.lib.tracks[c].id;
        if self.casts.marks_of == Some(id) {
            return;
        }
        self.casts.marks_of = Some(id);
        self.casts.marks.clear();
        self.casts.mark = usize::MAX;
        self.casts.kept = 0.0;
        n.set_chapter("".into());
        if !self.spoken(c) {
            return;
        }
        let path = self.lib.tracks[c].path.clone();
        std::thread::spawn(move || {
            let found = match shows::of(&path) {
                Some(url) => shows::chapters_web(url, Stop::default()),
                None => shows::chapters(&path),
            };
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, app| {
                    if s.casts.marks_of == Some(id) {
                        s.casts.marks = found;
                        let at = s.at();
                        s.cast_tick(app, at);
                    }
                });
            });
        });
    }

    /// Every tick: the chapter's name, and the place written down now and then.
    pub fn cast_tick(&mut self, app: &App, at: f64) {
        let Some(c) = self.cur.filter(|c| self.spoken(*c)) else { return };
        let i = self.casts.marks.partition_point(|m| m.0 <= at + 0.2).saturating_sub(1);
        let turned = i != self.casts.mark;
        if turned {
            self.casts.mark = i;
            let name = if self.casts.marks.len() > 1 { self.casts.marks[i].1.clone() } else { String::new() };
            app.global::<Now>().set_chapter(name.into());
        }
        if self.playing && (at - self.casts.kept).abs() > 10.0 && self.lib.tracks[c].id == self.casts.marks_of.unwrap_or(0) {
            self.remember();
            self.fill_cast(app);
        } else if turned {
            self.fill_cast(app);
        }
    }

    /// The next or previous chapter in the current track, if it has any.
    pub fn chapter_step(&self, by: i32) -> Option<f64> {
        let m = &self.casts.marks;
        self.cur.filter(|c| self.spoken(*c) && m.len() > 1)?;
        let at = self.at();
        let i = m.partition_point(|m| m.0 <= at + 0.2).saturating_sub(1);
        if by > 0 {
            m.get(i + 1).map(|m| m.0)
        } else if at > m[i].0 + 3.0 {
            Some(m[i].0)
        } else {
            i.checked_sub(1).map(|i| m[i].0)
        }
    }

    // ---- Pages ----

    fn track_of(&self, id: i64) -> Option<usize> {
        self.lib.tracks.iter().position(|t| t.id == id + EPISODE)
    }

    fn ep(&mut self, e: &shows::Episode, with_show: bool) -> Ep {
        let t = self.track_of(e.id);
        let live = t.is_some() && self.cur == t;
        let at = if live { self.at() } else { e.at };
        let secs = if e.secs > 0.0 { e.secs } else { t.map_or(0.0, |t| self.lib.tracks[t].secs) };
        let started = at > 0.0 && !e.finished;
        let mut line = Vec::new();
        if with_show {
            line.push(e.show_title.clone());
        }
        line.push(day(e.date));
        line.push(if e.finished && !live {
            "Finished".into()
        } else if started && secs > 0.0 {
            format!("{} left", span(secs - at))
        } else if secs > 0.0 {
            span(secs)
        } else {
            String::new()
        });
        line.retain(|l| !l.is_empty());
        let album = t.map(|t| self.lib.tracks[t].album);
        Ep {
            id: e.id as i32,
            title: e.title.as_str().into(),
            about: e.about.split_whitespace().take(40).collect::<Vec<_>>().join(" ").into(),
            line: line.join(" · ").into(),
            share: if started && secs > 0.0 { (at / secs) as f32 } else { -1.0 },
            live,
            done: e.finished && !live,
            thumb: album.map(|a| self.thumb(a)).unwrap_or_default(),
            tint: tint(&format!("pod{}", e.show)),
            saved: if e.file.is_some() { 1.0 } else { self.casts.loads.get(&e.id).map_or(0.0, |l| l.1.clamp(0.02, 0.99)) },
        }
    }

    /// Redraws whichever of the spoken pages is open.
    pub fn fill_cast(&mut self, app: &App) {
        match self.pages.place.clone() {
            Place::Tab(t) if t == "Podcasts" => self.fill_podcasts(app),
            Place::Tab(t) if t == "Books" => self.fill_books(app),
            Place::Record(k) => {
                if let Some(i) = self.lib.albums.iter().position(|a| a.key == k) {
                    match self.lib.albums[i].kind {
                        Kind::Show => self.fill_eps(app),
                        Kind::Book => self.fill_chapters(app, i),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    pub fn fill_podcasts(&mut self, app: &App) {
        let c = app.global::<Cast>();
        let f = self.pages.filter.to_lowercase();
        let has = |s: &str| f.is_empty() || s.to_lowercase().contains(&f);
        let on = shows::in_progress(&self.store.db, 40).unwrap_or_default();
        let mut keep = Vec::new();
        for p in on {
            if let Item::Episode(id) = p.item {
                if let Some(e) = shows::episode(&self.store.db, id).ok().flatten().filter(|e| has(&e.title) || has(&e.show_title)) {
                    keep.push(self.ep(&e, true));
                }
            }
            if keep.len() == 3 {
                break;
            }
        }
        c.set_keep(model(keep));
        let ids: Vec<String> = self.lib.albums.iter().filter(|a| a.kind == Kind::Show && (has(&a.title) || has(&a.artist))).map(|a| format!("r:{}", a.key)).collect();
        let cards: Vec<Card> = ids.iter().map(|k| self.card(app, k)).collect();
        c.set_shows(model(cards));
        let fresh = shows::new_episodes(&self.store.db, 30).unwrap_or_default();
        let fresh: Vec<Ep> = fresh.iter().filter(|e| has(&e.title) || has(&e.show_title)).map(|e| self.ep(e, true)).collect();
        c.set_fresh(model(fresh));
    }

    /// Chapters of a book from its beginning, and the length of the whole.
    fn chapters_of(&mut self, album: usize) -> Vec<shows::Chapter> {
        let a = &self.lib.albums[album];
        if let Some(b) = self.casts.book.as_ref().filter(|b| b.0 == a.key) {
            return b.1.clone();
        }
        let mut out = Vec::new();
        let mut from = 0.0;
        for t in &a.tracks {
            let x = &self.lib.tracks[*t];
            let own = shows::chapters(&x.path);
            if own.len() > 1 {
                out.extend(own.into_iter().map(|c| (c.0 + from, c.1)));
            } else {
                out.push((from, x.title.clone()));
            }
            from += x.secs;
        }
        self.casts.book = Some((a.key.clone(), out.clone()));
        out
    }

    /// Seconds into a book, and whether it is finished.
    fn book_at(&self, album: usize) -> (f64, bool) {
        match self.cur.filter(|c| self.lib.tracks[*c].album == album) {
            Some(c) => (self.before(c) + self.at(), false),
            None => shows::position(&self.store.db, &book_item(&self.lib.albums[album].key)).unwrap_or_default(),
        }
    }

    pub fn fill_books(&mut self, app: &App) {
        let c = app.global::<Cast>();
        let f = self.pages.filter.to_lowercase();
        let has = |s: &str| f.is_empty() || s.to_lowercase().contains(&f);
        let mut all: Vec<usize> = (0..self.lib.albums.len()).filter(|i| self.lib.albums[*i].kind == Kind::Book && (has(&self.lib.albums[*i].title) || has(&self.lib.albums[*i].artist))).collect();
        if all.is_empty() {
            c.set_lead(Card::default());
            c.set_books(model(vec![]));
            let why = if f.is_empty() { "No books yet. Deadwax knows .m4b files, folders called Audiobooks, and folders of numbered chapters." } else { "Nothing matches that filter." };
            app.global::<Lib>().set_empty(why.into());
            return;
        }
        // The one last read leads.
        let on = shows::in_progress(&self.store.db, 100).unwrap_or_default();
        let live = self.cur.map(|c| self.lib.tracks[c].album);
        let rank = |i: &usize| if live == Some(*i) { 0 } else { on.iter().position(|p| p.item == book_item(&self.lib.albums[*i].key)).map_or(usize::MAX, |p| p + 1) };
        all.sort_by_key(rank);
        let lead = all.remove(0);
        let marks = self.chapters_of(lead);
        let (at, whole) = (self.book_at(lead).0, self.whole(lead));
        let ends = |i: usize| marks.get(i + 1).map_or(whole, |m| m.0);
        c.set_slices(model((0..marks.len()).map(|i| ((at - marks[i].0) / (ends(i) - marks[i].0).max(1.0)).clamp(0.0, 1.0) as f32).collect()));
        let now = marks.partition_point(|m| m.0 <= at + 0.2).saturating_sub(1);
        let id = format!("r:{}", self.lib.albums[lead].key);
        let mut card = self.card(app, &id);
        card.sub = if at > 0.0 { format!("Chapter {} · {} · {} left", now + 1, marks[now].1, span(whole - at)) } else { format!("{} · {}", self.lib.albums[lead].artist, span(whole)) }.into();
        c.set_lead(card);
        let (mut cards, mut info) = (Vec::new(), Vec::new());
        for i in all.into_iter().take(60) {
            let id = format!("r:{}", self.lib.albums[i].key);
            cards.push(self.card(app, &id));
            let ((at, done), whole) = (self.book_at(i), self.whole(i));
            info.push(Ep {
                about: self.lib.albums[i].artist.as_str().into(),
                share: if at > 0.0 { (at / whole.max(1.0)) as f32 } else { -1.0 },
                line: if done { "Finished".into() } else if at > 0.0 { format!("{} left", span(whole - at)).into() } else { span(whole).into() },
                ..Default::default()
            });
        }
        c.set_book_info(model(info));
        c.set_books(model(cards));
    }

    /// The page of a show or a book.
    pub fn fill_show(&mut self, app: &App, album: usize) {
        let (l, c) = (app.global::<Lib>(), app.global::<Cast>());
        let a = self.lib.albums[album].clone();
        let lay = self.titles.lay(&a.title, "");
        l.set_lines(model(lay.lines.into_iter().map(SharedString::from).collect()));
        l.set_k(lay.k);
        l.set_name(a.title.as_str().into());
        l.set_here_live(self.is_live(&format!("r:{}", a.key)));
        let head = self.big_card(album);
        l.set_head(head);
        if a.kind == Kind::Show {
            let show = show_id(&a.key).and_then(|id| shows::shows(&self.store.db).ok()?.into_iter().find(|s| s.id == id));
            let (about, problem) = show.map(|s| (s.about, s.problem)).unwrap_or_default();
            c.set_about(if problem.is_empty() { about } else { format!("{problem} {about}") }.into());
            c.set_following(true);
            l.set_meta(format!("{} · {}", a.artist, count(a.tracks.len(), "episode")).into());
            self.fill_eps(app);
        } else {
            c.set_about("".into());
            let n = self.chapters_of(album).len();
            l.set_meta(format!("{} · {} · {}", a.artist, count(n, "chapter"), span(self.whole(album))).into());
            self.fill_chapters(app, album);
        }
    }

    fn fill_eps(&mut self, app: &App) {
        let Place::Record(k) = self.pages.place.clone() else { return };
        let (Some(id), Some(a)) = (show_id(&k), self.lib.albums.iter().find(|a| a.key == k)) else { return };
        let (total, (first, n)) = (a.tracks.len(), self.casts.window);
        let first = first.min(total.saturating_sub(1));
        let list = shows::episodes(&self.store.db, id, first, n.clamp(1, 60)).unwrap_or_default();
        let rows: Vec<Ep> = list.iter().take(total - first).map(|e| self.ep(e, false)).collect();
        let c = app.global::<Cast>();
        c.set_first(first as i32);
        c.set_total(total as i32);
        c.set_eps(model(rows));
    }

    fn fill_chapters(&mut self, app: &App, album: usize) {
        let marks = self.chapters_of(album);
        let ((at, done), whole) = (self.book_at(album), self.whole(album));
        let live = self.cur.is_some_and(|c| self.lib.tracks[c].album == album);
        let now = marks.partition_point(|m| m.0 <= at + 0.2).saturating_sub(1);
        let rows = marks.iter().enumerate().map(|(i, m)| {
            let end = marks.get(i + 1).map_or(whole, |m| m.0);
            let (read, here) = (done || i < now, i == now && !done && (live || at > 0.0));
            Chapter {
                no: (i + 1).to_string().into(),
                title: m.1.as_str().into(),
                end: if read { "Finished".into() } else if here { format!("{} left", span(end - at)).into() } else { span(end - m.0).into() },
                share: if here { ((at - m.0) / (end - m.0).max(1.0)) as f32 } else { 0.0 },
                live: here,
                done: read,
            }
        });
        let c = app.global::<Cast>();
        c.set_chapters(model(rows.collect()));
        c.set_place(if done { "Finished".into() } else if at > 0.0 { format!("Chapter {} · {}", now + 1, marks[now].1).into() } else { "Not started".into() });
        c.set_left(if done || at <= 0.0 { "".into() } else { format!("{} left", span(whole - at)).into() });
    }

    fn play_chapter(&mut self, app: &App, i: usize) {
        let Place::Record(k) = self.pages.place.clone() else { return };
        let Some(album) = self.lib.albums.iter().position(|a| a.key == k) else { return };
        let Some(at) = self.chapters_of(album).get(i).map(|m| m.0) else { return };
        let tracks = self.lib.albums[album].tracks.clone();
        let mut from = 0.0;
        for (n, t) in tracks.iter().enumerate() {
            let secs = self.lib.tracks[*t].secs;
            if at < from + secs - 0.05 || n + 1 == tracks.len() {
                if self.cur == Some(*t) && self.cold.is_none() {
                    self.seek_to(app, at - from);
                    if !self.playing {
                        self.toggle(app);
                    }
                } else {
                    let name = self.lib.albums[album].title.clone();
                    self.place_ctx(tracks.clone(), n, &name, &format!("r:{k}"));
                    self.start(app, *t, (at - from).max(0.001));
                }
                return self.fill_cast(app);
            }
            from += secs;
        }
    }

    fn play_ep(&mut self, app: &App, id: i64) {
        let Some(t) = self.track_of(id) else { return };
        if self.cur == Some(t) {
            return self.toggle(app);
        }
        let a = &self.lib.albums[self.lib.tracks[t].album];
        let (tracks, name, key) = (a.tracks.clone(), a.title.clone(), format!("r:{}", a.key));
        let n = tracks.iter().position(|x| *x == t).unwrap_or(0);
        self.play_these(app, tracks, n, &name, &key);
    }

    /// Finished, or not after all: what the menu offers for an episode.
    pub fn is_done(&self, t: usize) -> bool {
        shows::position(&self.store.db, &self.item(t)).is_ok_and(|p| p.1)
    }

    pub fn mark_done(&mut self, app: &App, t: usize, done: bool) {
        let _ = shows::mark_finished(&self.store.db, &self.item(t), done);
        self.fill_cast(app);
    }

    pub fn is_saved(&self, t: usize) -> bool {
        shows::of(&self.lib.tracks[t].path).is_none()
    }

    // ---- Downloads ----

    /// Downloads an episode; stops that; or deletes what was downloaded.
    pub fn save_ep(&mut self, app: &App, id: i64) {
        if let Some((stop, _)) = self.casts.loads.remove(&id) {
            stop.asked.fetch_add(1, Relaxed);
            return self.fill_cast(app);
        }
        let Some(e) = shows::episode(&self.store.db, id).ok().flatten() else { return };
        let dir = self.store.dir.clone();
        if e.file.is_some() {
            if let Err(why) = shows::delete_download(&self.store.db, &dir, id) {
                app.global::<Cast>().set_note(why.into());
            } else if let Some(t) = self.track_of(id) {
                self.lib.tracks[t].path = PathBuf::from(&e.url);
            }
            return self.fill_cast(app);
        }
        let stop = Stop::default();
        self.casts.loads.insert(id, (stop.clone(), 0.0));
        self.fill_cast(app);
        std::thread::spawn(move || {
            let last = std::cell::Cell::new(-1.0f32);
            let tell = |got: u64, all: Option<u64>| {
                let p = got as f32 / all.unwrap_or(e.size.max(1) as u64).max(1) as f32;
                if p - last.get() < 0.02 {
                    return;
                }
                last.set(p);
                let _ = slint::invoke_from_event_loop(move || {
                    with(|s, app| {
                        if let Some(l) = s.casts.loads.get_mut(&id) {
                            l.1 = p;
                            let p = p.clamp(0.02, 0.99);
                            let c = app.global::<Cast>();
                            for m in [c.get_eps(), c.get_fresh()] {
                                for i in 0..m.row_count() {
                                    if let Some(mut r) = m.row_data(i).filter(|r| r.id as i64 == id) {
                                        r.saved = p;
                                        m.set_row_data(i, r);
                                    }
                                }
                            }
                        }
                    });
                });
            };
            let done = shows::download(&dir, &e, &stop, tell);
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, app| {
                    if s.casts.loads.remove(&id).is_none() {
                        return;
                    }
                    match done.and_then(|f| shows::downloaded(&s.store.db, id, &f).map(|_| f)) {
                        Ok(f) => {
                            if let Some(t) = s.track_of(id) {
                                s.lib.tracks[t].path = f;
                            }
                        }
                        Err(why) => s.say(app, why, None),
                    }
                    s.fill_cast(app);
                });
            });
        });
    }

    pub fn unfollow(&mut self, app: &App, album: usize) {
        let a = self.lib.albums[album].clone();
        let Some(id) = show_id(&a.key) else { return };
        if self.cur.is_some_and(|c| self.lib.tracks[c].album == album) {
            self.hush(app);
        }
        let done = shows::unsubscribe(&self.store.db, &self.store.dir, id);
        self.store.forget_look(&a.key);
        self.pages.trail.retain(|p| *p != Place::Record(a.key.clone()));
        if let Ok(lib) = self.store.load() {
            self.shelve(app, lib);
        }
        self.line_up();
        self.say(app, done.map_or_else(|e| e, |_| format!("Unfollowed {}", a.title)), None);
    }

    // ---- Video ----

    /// Opens, closes, hides or resizes the picture, so that it only ever exists while it is seen.
    pub fn film(&mut self, app: &App) {
        let n = app.global::<Now>();
        let want = self.cur.filter(|c| n.get_has_video() && self.kind(*c) == Kind::Video && (n.get_full() == "video" || n.get_mini())).map(|c| (self.lib.tracks[c].id, self.lib.tracks[c].path.clone()));
        let Some((id, path)) = want else {
            self.casts.film = None;
            return;
        };
        let size = app.window().size();
        let size = (size.width.max(16), size.height.max(16));
        if app.window().is_minimized() || !app.window().is_visible() {
            // Nobody sees it: let the picture and its memory go. The sound carries on.
            self.casts.film = None;
            return;
        }
        if let Some((_, v)) = self.casts.film.as_ref().filter(|f| f.0 == id) {
            v.pause(!self.playing);
            v.resize(size);
            return;
        }
        self.casts.film = None;
        let (heard, from) = (self.player.clock(), self.at());
        let clock = move || heard().filter(|p| p.0 == id).map(|p| p.1);
        let failed = move || {
            let _ = slint::invoke_from_event_loop(move || {
                with(|s, app| s.no_film(app, id));
            });
        };
        match video::Video::open(&path, size, !self.playing, clock, failed) {
            Some(v) => {
                if !self.playing {
                    v.seek(from);
                }
                self.casts.film = Some((id, v));
            }
            None => self.no_film(app, id),
        }
    }

    fn no_film(&mut self, app: &App, id: i64) {
        self.casts.dark = Some(id);
        self.casts.film = None;
        let n = app.global::<Now>();
        n.set_has_video(false);
        if n.get_full() == "video" {
            n.set_full("playing".into());
        }
        app.set_note("Windows can’t show this picture, so it’s sound only.".into());
    }

    pub fn film_seek(&self, at: f64) {
        if let Some(f) = &self.casts.film {
            f.1.seek(at);
        }
    }
    #[cfg(feature = "drive")]
    pub fn film_stats(&self) -> String {
        self.casts.film.as_ref().map_or("no film".into(), |f| format!("{:?} {:?}", f.1.way(), f.1.stats()))
    }
}

fn book_item(key: &str) -> Item {
    Item::Book(PathBuf::from(format!("book:{key}")))
}

fn show_id(key: &str) -> Option<i64> {
    key.strip_prefix("pod")?.parse().ok()
}

/// Looks for shows by name, for the search box.
pub fn look() {
    let Some(q) = with(|s, app| {
        s.show_hits(app, Some("Looking…"));
        s.typed.clone()
    }) else {
        return;
    };
    std::thread::spawn(move || {
        let found = shows::search(&q);
        let _ = slint::invoke_from_event_loop(move || {
            with(|s, app| {
                if s.typed != q || !app.get_searching() {
                    return;
                }
                match found {
                    Ok(v) if v.is_empty() => s.show_hits(app, Some("Nothing found")),
                    Ok(mut v) => {
                        v.truncate(8);
                        s.hits = (0..v.len()).map(crate::Found::Show).collect();
                        app.set_hit(0);
                        let covers: Vec<String> = v.iter().map(|f| f.cover.clone()).filter(|c| !c.is_empty()).collect();
                        s.casts.found = v;
                        s.show_hits(app, None);
                        stills(covers);
                    }
                    Err(why) => s.show_hits(app, Some(&why)),
                }
            });
        });
    });
}

fn stills(covers: Vec<String>) {
    for part in covers.chunks(3).map(|c| c.to_vec()) {
        std::thread::spawn(move || {
            for url in part {
                let Some(px) = shows::picture(&url).and_then(|b| art::square(&b)) else { continue };
                let _ = slint::invoke_from_event_loop(move || {
                    with(|s, app| {
                        if s.casts.found.iter().any(|f| f.cover == url) {
                            s.stills.push((url, Image::from_rgba8(px)));
                            s.show_hits(app, None);
                        }
                    });
                });
            }
        });
    }
}

/// Follows a show by the address of its feed, then opens its page.
pub fn follow(feed: String) {
    with(|s, app| s.show_hits(app, Some("Getting its episodes…")));
    std::thread::spawn(move || {
        let done = Store::open().map_err(|e| e.to_string()).and_then(|store| {
            let id = shows::subscribe(&store.db, &feed)?;
            fetch_look(&store, id);
            Ok(format!("pod{id}"))
        });
        let _ = slint::invoke_from_event_loop(move || {
            let page = with(|s, app| match done {
                Ok(key) => {
                    let lib = s.store.load().ok()?;
                    s.shelve(app, lib);
                    Some(Place::Record(key))
                }
                Err(why) => {
                    if app.get_searching() { s.show_hits(app, Some(&why)) } else { s.say(app, why, None) }
                    None
                }
            });
            if let Some(p) = page.flatten() {
                with(|_, app| app.clone_strong()).inspect(|a| a.invoke_close_search());
                go(p, true);
            }
        });
    });
}

/// Gets a show's picture and cuts it up like any cover.
fn fetch_look(store: &Store, id: i64) {
    let key = format!("pod{id}");
    let Some(show) = shows::shows(&store.db).ok().and_then(|s| s.into_iter().find(|s| s.id == id)) else { return };
    if let Some(l) = shows::picture(&show.cover).and_then(|b| art::boil(&b, &store.dir.join("art"), &key)) {
        store.set(&format!("look {key}"), &format!("{} {}", l.cut, l.accent));
    }
}

/// Looks for new episodes of shows not checked in the last `rest` seconds.
pub fn refresh(rest: i64) {
    let some = with(|s, app| {
        let some = s.lib.albums.iter().any(|a| a.kind == Kind::Show);
        if some && rest == 0 {
            app.global::<Cast>().set_note("Looking…".into());
        }
        some
    });
    if some != Some(true) {
        return;
    }
    std::thread::spawn(move || {
        let n = Store::open().ok().and_then(|store| {
            let n = shows::refresh_all(&store.db, rest, &Stop::default()).ok()?;
            for s in shows::shows(&store.db).ok()? {
                if store.get(&format!("look pod{}", s.id)).is_none() {
                    fetch_look(&store, s.id);
                }
            }
            Some(n)
        });
        let _ = slint::invoke_from_event_loop(move || {
            with(|s, app| {
                app.global::<Cast>().set_note("".into());
                if n.unwrap_or(0) > 0 {
                    if let Ok(lib) = s.store.load() {
                        s.shelve(app, lib);
                    }
                }
                if rest == 0 {
                    s.say(app, n.map_or("Couldn’t look for new episodes".into(), |n| if n == 0 { "Nothing new".into() } else { count(n, "new episode") }), None);
                }
            });
        });
    });
}

pub fn wire(app: &App) {
    video::attach(app, if app.get_light() { video::Way::Copied } else { video::Way::Shared }, |app, i| app.global::<Now>().set_frame(i));
    let c = app.global::<Cast>();
    c.on_play(|id| {
        with(|s, app| s.play_ep(app, id as i64));
    });
    c.on_play_chapter(|i| {
        with(|s, app| s.play_chapter(app, i as usize));
    });
    c.on_window(|a, n| {
        with(|s, app| {
            s.casts.window = (a.max(0) as usize, n.max(1) as usize);
            s.fill_eps(app);
        });
    });
    c.on_save(|id| {
        with(|s, app| s.save_ep(app, id as i64));
    });
    c.on_more(|id, x, y| {
        let id = id as i64 + EPISODE;
        with(|_, app| app.clone_strong()).inspect(|app| app.global::<Lib>().invoke_song_menu(id as i32, -1, x, y));
    });
    c.on_follow(|| {
        let gone = with(|s, app| {
            let Place::Record(k) = s.pages.place.clone() else { return false };
            let Some(i) = s.lib.albums.iter().position(|a| a.key == k) else { return false };
            s.unfollow(app, i);
            true
        });
        if gone == Some(true) {
            pages::back();
        }
    });
    c.on_add(|| {
        with(|_, app| app.clone_strong()).inspect(|app| app.invoke_open_search());
    });
    c.on_refresh(|| refresh(0));
    app.global::<Lib>().on_find_show(|| {
        with(|_, app| app.clone_strong()).inspect(|app| app.invoke_open_search());
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates_and_lengths() {
        assert_eq!(super::day(951_782_400), "29 Feb 2000");
        assert_eq!(super::day(0), "");
        assert_eq!(super::day(1_709_164_800), "29 Feb 2024");
        assert_eq!(super::span(20.0), "1 min");
        assert_eq!(super::span(3720.0), "1 h 2 min");
    }
}
