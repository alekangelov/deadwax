//! The shape of a song under its picture. Your own files are read once and drawn whole. Anything
//! that streams draws itself while it plays, from how loud it is right then.
use crate::{App, Now, State, player, with};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

pub const PARTS: usize = 200;

#[derive(Default)]
pub struct Wave {
    of: String,
    bars: Option<Rc<VecModel<f32>>>,
    whole: bool,
    /// Loudness so far in each part, how often it was asked, and the volume it was heard at.
    heard: Vec<(f32, f32, i32)>,
    /// The loudest yet at each volume: some players turn down before anyone can listen.
    tops: HashMap<i32, f32>,
    last: usize,
    /// Songs that drew themselves earlier, until Deadwax closes.
    seen: HashMap<String, Vec<(f32, f32, i32)>>,
    reading: bool,
}

/// Loudness of every part, 0 to 255, to heights that show the quiet and the loud apart.
fn heights(raw: &[u8]) -> Vec<f32> {
    let mut s = raw.to_vec();
    s.sort_unstable();
    let low = s.get(s.len() / 10).map_or(0.0, |v| *v as f32 / 255.0) * 0.7;
    raw.iter().map(|v| ((*v as f32 / 255.0 - low) / (1.0 - low).max(0.01)).clamp(0.0, 1.0)).collect()
}

impl Wave {
    /// Heights for these parts, from what was heard of them.
    fn draw(&self, which: std::ops::Range<usize>) {
        let Some(bars) = &self.bars else { return };
        for k in which {
            let (sum, n, v) = self.heard[k];
            if n == 0.0 {
                continue;
            }
            let to = (sum / n / self.tops.get(&v).copied().unwrap_or(1.0)).powf(1.6).clamp(0.06, 1.0);
            if bars.row_data(k).is_none_or(|b| (b - to).abs() > 0.02) {
                bars.set_row_data(k, to);
            }
        }
    }
}

impl State {
    fn wave_new(&mut self, app: &App, of: String) {
        let bars = Rc::new(VecModel::from(vec![0.0; PARTS]));
        app.global::<Now>().set_wave(ModelRc::from(bars.clone()));
        let w = &mut self.wave;
        let old = std::mem::take(&mut w.heard);
        if old.iter().any(|h| h.1 > 0.0) {
            if w.seen.len() >= 200 {
                w.seen.clear();
            }
            w.seen.insert(std::mem::take(&mut w.of), old);
        }
        w.heard = w.seen.get(&of).cloned().unwrap_or_else(|| vec![(0.0, 0.0, 0); PARTS]);
        (w.of, w.bars, w.whole, w.last) = (of, Some(bars), false, usize::MAX);
        w.draw(0..PARTS);
    }

    /// A song of the library, at every tick of the clock.
    pub fn wave_song(&mut self, app: &App, c: usize, share: f64) {
        let id = self.lib.tracks[c].id;
        let of = format!("t{id}");
        if self.wave.of != of {
            self.wave_new(app, of);
            if let Some(raw) = self.store.wave(id) {
                self.wave_whole(&raw);
            }
        }
        if self.wave.whole {
            return;
        }
        let path = self.lib.tracks[c].path.clone();
        if player::far(&path) {
            if self.playing {
                // Taken before the volume, so that doesn't matter here.
                self.wave_live(share, self.player.level(), -1);
            }
        } else if !self.wave.reading {
            self.wave.reading = true;
            std::thread::spawn(move || {
                let raw = player::shape(&path, PARTS).unwrap_or_else(|| vec![0; PARTS]);
                let _ = slint::invoke_from_event_loop(move || {
                    with(|s, app| {
                        s.wave.reading = false;
                        s.store.set_wave(id, &raw);
                        if s.wave.of == format!("t{id}") {
                            s.wave_whole(&raw);
                        } else if let Some(c) = s.cur.filter(|_| !s.far.on) {
                            // Skipped on meanwhile: that one is next.
                            s.wave_song(app, c, app.get_pos() as f64);
                        }
                    });
                });
            });
        }
    }

    fn wave_whole(&mut self, raw: &[u8]) {
        let Some(b) = self.wave.bars.as_ref().filter(|_| raw.len() == PARTS) else { return };
        b.set_vec(heights(raw));
        self.wave.whole = true;
    }

    /// A song from Spotify. `level` is what Windows says its player puts out.
    pub fn wave_far(&mut self, app: &App, of: &str, share: f64, level: f32, volume: i32) {
        if self.wave.of != of {
            self.wave_new(app, of.to_string());
        }
        self.wave_live(share, level, volume);
    }

    fn wave_live(&mut self, share: f64, level: f32, volume: i32) {
        let w = &mut self.wave;
        if level <= 0.0001 || w.heard.len() != PARTS {
            return;
        }
        let i = ((share * PARTS as f64) as usize).min(PARTS - 1);
        let top = w.tops.entry(volume).or_insert(0.0);
        let louder = level > *top;
        *top = top.max(level);
        // One tick can step over a part or two of a short song.
        let from = if w.last < i && i - w.last <= 4 { w.last + 1 } else { i };
        w.last = i;
        for h in &mut w.heard[from..=i] {
            if h.2 != volume {
                *h = (0.0, 0.0, volume);
            }
            h.0 += level;
            h.1 += 1.0;
        }
        w.draw(if louder { 0..PARTS } else { from..i + 1 });
    }

    #[cfg(feature = "drive")]
    pub fn wave_told(&self) -> String {
        let b: Vec<f32> = self.wave.bars.iter().flat_map(|b| b.iter()).collect();
        let some: Vec<String> = b.iter().step_by(10).map(|v| format!("{v:.2}")).collect();
        format!("of={} whole={} drawn={} {}", self.wave.of, self.wave.whole, b.iter().filter(|v| **v > 0.0).count(), some.join(" "))
    }
}

/// Listens to how loud another program of ours is, the way the Windows volume mixer does.
#[derive(Default)]
pub struct Ear {
    sum: Mutex<(f32, f32)>,
    pub on: AtomicBool,
}

impl Ear {
    /// The average since last asked.
    pub fn level(&self) -> f32 {
        let (sum, n) = std::mem::take(&mut *self.sum.lock().unwrap());
        if n > 0.0 { sum / n } else { 0.0 }
    }

    /// Ends by itself once nobody holds the ear any more.
    pub fn to(program: &'static str) -> Arc<Ear> {
        let ear = Arc::new(Ear::default());
        let held = Arc::downgrade(&ear);
        std::thread::spawn(move || {
            let mut find = mixer::Find::new(program);
            loop {
                let Some(e) = held.upgrade() else { return };
                let on = e.on.load(Relaxed);
                if let Some(v) = on.then(|| find.level()).flatten() {
                    let mut s = e.sum.lock().unwrap();
                    *s = (s.0 + v, s.1 + 1.0);
                }
                drop(e);
                std::thread::sleep(std::time::Duration::from_millis(if on { 50 } else { 300 }));
            }
        });
        ear
    }
}

#[cfg(all(windows, not(feature = "drive")))]
mod mixer {
    use std::time::{Duration, Instant};
    use windows::{
        Win32::{
            Foundation::CloseHandle,
            Media::Audio::{Endpoints::IAudioMeterInformation, *},
            System::{Com::*, Threading::*},
        },
        core::{Interface, PWSTR, Result},
    };

    type Session = (IAudioSessionControl2, IAudioMeterInformation);

    pub struct Find {
        name: &'static str,
        now: Option<Session>,
        tried: Option<Instant>,
    }

    impl Find {
        pub fn new(name: &'static str) -> Self {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            Find { name, now: None, tried: None }
        }

        pub fn level(&mut self) -> Option<f32> {
            // It moves to another output when Windows does.
            if self.now.as_ref().is_some_and(|n| unsafe { n.0.GetState() }.ok() != Some(AudioSessionStateActive)) {
                self.now = None;
            }
            if self.now.is_none() && self.tried.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
                self.tried = Some(Instant::now());
                self.now = search(self.name).ok().flatten();
            }
            unsafe { self.now.as_ref()?.1.GetPeakValue().ok() }
        }
    }

    fn search(name: &str) -> Result<Option<Session>> {
        unsafe {
            let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let all = e.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            for d in 0..all.GetCount()? {
                let Ok(m) = all.Item(d)?.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
                let Ok(s) = m.GetSessionEnumerator() else { continue };
                for i in 0..s.GetCount()? {
                    let c: IAudioSessionControl2 = s.GetSession(i)?.cast()?;
                    if c.GetState()? == AudioSessionStateActive && c.GetProcessId().is_ok_and(|p| called(p).ends_with(name)) {
                        let m = c.cast()?;
                        return Ok(Some((c, m)));
                    }
                }
            }
            Ok(None)
        }
    }

    fn called(pid: u32) -> String {
        unsafe {
            let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
            let (mut b, mut n) = ([0u16; 1024], 1024);
            let got = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n);
            let _ = CloseHandle(p);
            if got.is_ok() { String::from_utf16_lossy(&b[..n as usize]).to_lowercase() } else { String::new() }
        }
    }
}

/// The pretend player of the tests makes no sound, so its loudness is made up.
#[cfg(any(not(windows), feature = "drive"))]
mod mixer {
    pub struct Find(f32);
    impl Find {
        pub fn new(_: &'static str) -> Self {
            Find(0.0)
        }
        pub fn level(&mut self) -> Option<f32> {
            self.0 += 0.05;
            cfg!(feature = "drive").then(|| 0.55 + 0.25 * (self.0 * 2.1).sin() + 0.2 * (self.0 * 5.3).sin())
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn quiet_and_loud_stand_apart() {
        let raw: Vec<u8> = (0..200).map(|i| if i < 100 { 150 } else { 255 }).collect();
        let h = super::heights(&raw);
        assert!(h[0] < 0.5 && h[199] == 1.0);
        assert!(super::heights(&[0; 200]).iter().all(|h| *h == 0.0));
    }
}
