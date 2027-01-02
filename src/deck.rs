//! Around the player: full view, lyrics, the mini player, the sleep timer and the sound settings.
use crate::{App, Item, Line, Now, Prefs, State, model, pages::Target, player::Cmd, scan, with, words};
use slint::{ComponentHandle, LogicalSize, PhysicalPosition, PhysicalSize, SharedString, winit_030::WinitWindowAccessor};
use std::time::{Duration, Instant};

const PRESETS: [(&str, [i8; 10]); 5] = [
    ("Flat", [0; 10]),
    ("Warm", [4, 4, 3, 2, 1, 0, -1, -1, -2, -2]),
    ("Vocal", [-4, -3, -1, 1, 4, 5, 4, 2, 0, -1]),
    ("Bright", [-2, -2, -1, 0, 0, 1, 3, 5, 6, 6]),
    ("Late night", [-6, -4, -1, 1, 2, 2, 1, 0, -2, -3]),
];

/// What the settings page remembers about sound.
pub struct Tune {
    pub eq: bool,
    pub bands: [f32; 10],
    /// Crossfade in seconds.
    pub fade: f32,
    pub even: bool,
    pub autoplay: bool,
    pub silence: bool,
    pub output: Option<String>,
    pub speed: f32,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Sleep {
    Off,
    At(Instant),
    EndOfSong,
}

type Sent = (f32, bool, f32, Option<String>);

pub struct Desk {
    /// What the player was last told: speed, skipping silence, crossfade, device.
    sent: Option<Sent>,
    pub tune: Tune,
    pub sleep: Sleep,
    /// The song the words belong to, and when each line starts.
    words_of: Option<i64>,
    starts: Vec<f64>,
    /// The window before it became the mini player: place, size, and whether it filled the screen.
    was: Option<(PhysicalPosition, PhysicalSize, bool)>,
}

impl Desk {
    pub fn new(get: impl Fn(&str) -> Option<String>) -> Self {
        let on = |k: &str, by: bool| get(k).map_or(by, |v| v == "1");
        let mut bands = [0.0; 10];
        for (b, v) in bands.iter_mut().zip(get("bands").unwrap_or_default().split(' ')) {
            *b = v.parse::<f32>().unwrap_or(0.0).clamp(-12.0, 12.0);
        }
        Desk {
            tune: Tune {
                eq: on("eq", false),
                bands,
                fade: get("fade").and_then(|v| v.parse().ok()).unwrap_or(0.0),
                even: on("even", false),
                autoplay: on("autoplay", true),
                silence: on("silence", false),
                output: get("output").filter(|o| !o.is_empty()),
                speed: get("speed").and_then(|v| v.parse().ok()).unwrap_or(1.0),
            },
            sent: None,
            sleep: Sleep::Off,
            words_of: None,
            starts: vec![],
            was: None,
        }
    }
}

pub fn speed_name(v: f32) -> String {
    format!("{}×", (v * 100.0).round() / 100.0)
}

impl State {
    pub fn show_prefs(&self, app: &App) {
        let (p, t) = (app.global::<Prefs>(), &self.desk.tune);
        p.set_eq(t.eq);
        p.set_bands(model(t.bands.iter().map(|b| (b + 12.0) / 24.0).collect()));
        p.set_gains(model(t.bands.iter().map(|b| if *b == 0.0 { "0 dB".into() } else { format!("{b:+.0} dB").replace('-', "−").into() }).collect()));
        p.set_presets(model(PRESETS.iter().map(|p| p.0.into()).collect()));
        let name = PRESETS.iter().find(|p| p.1.iter().zip(&t.bands).all(|(a, b)| *a as f32 == *b)).map_or("", |p| p.0);
        p.set_preset(name.into());
        p.set_fade(t.fade / 12.0);
        p.set_fade_text(if t.fade > 0.0 { format!("{:.0} s", t.fade).into() } else { "Off".into() });
        p.set_even(t.even);
        p.set_autoplay(t.autoplay);
        p.set_tray(self.store.get("tray").is_none_or(|v| v != "0"));
        p.set_silence(t.silence);
        p.set_output(t.output.clone().unwrap_or("What Windows uses".into()).into());
        app.global::<Now>().set_speed(speed_name(t.speed).into());
    }

    /// Writes the sound settings down and hands them to the player.
    fn tuned(&mut self, app: &App) {
        let t = &self.desk.tune;
        let bit = |b: bool| if b { "1" } else { "0" };
        self.store.set("eq", bit(t.eq));
        self.store.set("bands", &t.bands.map(|b| b.to_string()).join(" "));
        self.store.set("fade", &t.fade.to_string());
        self.store.set("even", bit(t.even));
        self.store.set("autoplay", bit(t.autoplay));
        self.store.set("silence", bit(t.silence));
        self.store.set("speed", &t.speed.to_string());
        self.store.set("output", t.output.as_deref().unwrap_or(""));
        self.apply_sound();
        self.show_prefs(app);
    }

    /// Hands the sound settings to the player. Talk gets a speed and no pauses, music doesn't.
    pub fn apply_sound(&mut self) {
        let speaks = self.cur.is_some_and(|c| self.spoken(c));
        let t = &self.desk.tune;
        self.player.equalizer(t.eq, t.bands);
        let now = (if speaks { t.speed } else { 1.0 }, speaks && t.silence, t.fade, t.output.clone());
        let was = self.desk.sent.replace(now.clone());
        let new = |f: fn(&Sent) -> String| was.as_ref().map(f) != Some(f(&now));
        // Only what changed: each of these makes the player think.
        if new(|s| s.0.to_string()) {
            self.player.send(Cmd::Speed(now.0));
        }
        if new(|s| s.1.to_string()) {
            self.player.send(Cmd::SkipSilence(now.1));
        }
        if new(|s| s.2.to_string()) {
            self.player.send(Cmd::Crossfade(now.2));
        }
        if new(|s| format!("{:?}", s.3)) {
            self.player.send(Cmd::Device(now.3));
        }
    }

    // ---- Lyrics ----

    /// Reads the words of the current song, once somebody looks at them.
    pub fn show_words(&mut self, app: &App) {
        let n = app.global::<Now>();
        let Some(c) = self.cur.filter(|_| n.get_full() == "lyrics") else { return };
        let t = &self.lib.tracks[c];
        if self.desk.words_of == Some(t.id) {
            return;
        }
        self.desk.words_of = Some(t.id);
        let w = words::of(&t.path);
        self.desk.starts = if w.timed { w.lines.iter().map(|l| l.0).collect() } else { vec![] };
        n.set_word(-1);
        n.set_timed(w.timed);
        n.set_words(model(w.lines.into_iter().map(|(at, text)| Line { text: text.into(), at: at as f32 }).collect()));
    }

    /// Called with every tick of the clock.
    pub fn follow(&mut self, app: &App, at: f64) {
        let n = app.global::<Now>();
        if !self.desk.starts.is_empty() && n.get_full() == "lyrics" {
            // A touch early, so the line is there when it is sung.
            n.set_word(self.desk.starts.partition_point(|s| *s <= at + 0.15) as i32 - 1);
        }
        match self.desk.sleep {
            Sleep::At(t) => {
                let left = t.saturating_duration_since(Instant::now()).as_secs();
                if left == 0 {
                    self.desk.sleep = Sleep::Off;
                    n.set_sleep("".into());
                    if self.far_playing() {
                        self.far_press(app, "pause", 0.0);
                    } else if self.playing {
                        self.player.send(Cmd::FadeOut(6.0));
                    }
                } else {
                    n.set_sleep(if left < 60 { format!("Stops in {left} s") } else { format!("Stops in {} min", left.div_ceil(60)) }.into());
                }
            }
            Sleep::EndOfSong => n.set_sleep("Stops after this".into()),
            Sleep::Off => {}
        }
    }

    // ---- Small menus of the player ----

    pub fn deck_menu(&mut self, app: &App, kind: &str, x: f32, y: f32) {
        let item = |id: String, text: String, on: bool| Item { id: id.into(), text: text.into(), open: on, ..Default::default() };
        let (title, sub, items) = match kind {
            "sleep" => {
                let s = self.desk.sleep;
                let mut v = vec![item("sleep:0".into(), "Off".into(), s == Sleep::Off)];
                v.extend([15, 30, 60].map(|m| item(format!("sleep:{m}"), format!("{m} minutes"), false)));
                v.push(item("sleep:end".into(), "End of this one".into(), s == Sleep::EndOfSong));
                ("Sleep timer", "When to stop playing", v)
            }
            "speed" => {
                let v = [0.8, 1.0, 1.2, 1.5, 1.75, 2.0, 2.5, 3.0].map(|s: f32| item(format!("speed:{s}"), speed_name(s), self.desk.tune.speed == s));
                ("Speed", "Voices keep their pitch", v.to_vec())
            }
            _ => {
                let now = &self.desk.tune.output;
                let mut v = vec![item("output:".into(), "What Windows uses".into(), now.is_none())];
                v.extend(crate::player::outputs().into_iter().map(|o| item(format!("output:{o}"), o.clone(), now.as_ref() == Some(&o))));
                ("Sound output", "Where it plays", v)
            }
        };
        self.pages.menu = Some(Target::Desk);
        self.menu_at(app, title, sub, items, (x, y));
    }

    pub fn deck_pick(&mut self, app: &App, what: &str) {
        let (kind, v) = what.split_once(':').unwrap_or_default();
        match kind {
            "sleep" => {
                self.desk.sleep = match v {
                    "0" => Sleep::Off,
                    "end" => Sleep::EndOfSong,
                    m => Sleep::At(Instant::now() + Duration::from_secs(60 * m.parse::<u64>().unwrap_or(30))),
                };
                app.global::<Now>().set_sleep("".into());
                self.player.send(Cmd::StopAfter(self.desk.sleep == Sleep::EndOfSong));
                self.show_time(app);
            }
            "speed" => {
                self.desk.tune.speed = v.parse().unwrap_or(1.0);
                self.tuned(app);
            }
            "output" => {
                self.desk.tune.output = Some(v.to_string()).filter(|v| !v.is_empty());
                self.tuned(app);
            }
            _ => {}
        }
    }
}

/// Shrinks the window to the mini player, or brings the full one back where it was.
pub fn mini(on: bool) {
    with(|s, app| {
        let (n, w) = (app.global::<Now>(), app.window());
        if on == n.get_mini() || (on && s.cur.is_none() && !s.far.on) {
            return;
        }
        if on {
            s.desk.was = Some((w.position(), w.size(), w.is_maximized()));
            w.set_maximized(false);
            app.invoke_close_search();
            n.set_mini(true);
            let (wide, tall) = if n.get_has_video() { (400.0, 225.0) } else { (350.0, 120.0) };
            w.set_size(LogicalSize::new(wide, tall));
            let corner = w.with_winit_window(|w| {
                let m = w.current_monitor()?;
                let (at, size, k) = (m.position(), m.size(), m.scale_factor());
                // Above the taskbar, in the corner.
                Some(PhysicalPosition::new(at.x + size.width as i32 - ((wide as f64 + 24.0) * k) as i32, at.y + size.height as i32 - ((tall as f64 + 72.0) * k) as i32))
            });
            let old = s.store.get("mini").and_then(|v| v.split_once(' ').and_then(|(x, y)| Some(PhysicalPosition::new(x.parse().ok()?, y.parse().ok()?))));
            if let Some(p) = old.or(corner.flatten()).filter(|_| !cfg!(feature = "drive")) {
                w.set_position(p);
            }
        } else {
            let at = w.position();
            s.store.set("mini", &format!("{} {}", at.x, at.y));
            n.set_mini(false);
            if let Some((at, size, max)) = s.desk.was.take() {
                w.set_size(size);
                w.set_position(at);
                w.set_maximized(max);
            }
        }
        s.film(app);
    });
}

pub fn wire(app: &App) {
    let n = app.global::<Now>();
    n.on_open(|full| {
        with(|s, app| {
            if s.cur.is_none() && !s.far.on {
                return;
            }
            // Spotify doesn’t allow lyrics from elsewhere next to its music.
            let full = if s.far.on && full != "" { "playing".into() } else { full };
            app.global::<Now>().set_full(full);
            s.show_words(app);
            s.show_time(app);
            s.film(app);
        });
    });
    n.on_to_line(|i| {
        with(|s, app| {
            if let Some(at) = s.desk.starts.get(i as usize).copied() {
                s.seek_to(app, at);
            }
        });
    });
    n.on_skip(|by| {
        with(|s, app| s.seek_to(app, s.at() + by as f64));
    });
    n.on_set_mini(mini);
    n.on_menu(|kind, x, y| {
        with(|s, app| s.deck_menu(app, &kind, x, y));
    });
    let p = app.global::<Prefs>();
    p.on_flip(|what| {
        with(|s, app| {
            if what == "update" {
                let on = !app.global::<Prefs>().get_update();
                s.store.set("update", if on { "1" } else { "0" });
                return app.global::<Prefs>().set_update(on);
            }
            if what == "tray" {
                let on = !app.global::<Prefs>().get_tray();
                s.store.set("tray", if on { "1" } else { "0" });
                return app.global::<Prefs>().set_tray(on);
            }
            let t = &mut s.desk.tune;
            let v = match what.as_str() {
                "eq" => &mut t.eq,
                "even" => &mut t.even,
                "autoplay" => &mut t.autoplay,
                _ => &mut t.silence,
            };
            *v = !*v;
            s.tuned(app);
            if what == "even" {
                if let Some(c) = s.cur {
                    s.player.send(Cmd::Gain(s.lib.tracks[c].id, s.gain(c)));
                }
            }
            s.line_up();
            s.show_queue(app);
        });
    });
    p.on_band(|i, v| {
        with(|s, app| {
            let to = (v * 24.0 - 12.0).round();
            // Moving a slider means wanting to hear it.
            if s.desk.tune.bands[i as usize] != to {
                s.desk.tune.bands[i as usize] = to;
                s.desk.tune.eq = true;
                s.tuned(app);
            }
        });
    });
    p.on_pick_preset(|name: SharedString| {
        with(|s, app| {
            if let Some(p) = PRESETS.iter().find(|p| name == p.0) {
                s.desk.tune.bands = p.1.map(|v| v as f32);
                s.desk.tune.eq = p.0 != "Flat";
                s.tuned(app);
            }
        });
    });
    p.on_set_fade(|v| {
        with(|s, app| {
            let to = (v * 12.0).round();
            if s.desk.tune.fade != to {
                s.desk.tune.fade = to;
                s.tuned(app);
                s.line_up();
            }
        });
    });
    p.on_pick_output(|x, y| {
        with(|s, app| s.deck_menu(app, "output", x, y));
    });
    p.on_drop_folder(|f| {
        with(|s, app| {
            s.store.drop_folder(&f);
            s.show_folders(app);
        });
        scan();
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn speeds() {
        assert_eq!(super::speed_name(1.0), "1×");
        assert_eq!(super::speed_name(1.75), "1.75×");
    }
}
