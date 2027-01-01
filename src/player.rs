//! Decodes files on one thread and feeds the sound card through a small lock-free ring.
//! On the way: song gain, crossfade, silence trimming and tempo on the decoding thread (`Deck`),
//! equalizer, volume and fades at the very end (`Voice`), so those are heard at once.
use crate::{
    sound::{EqSet, Eq, Limit, Meter, Stretch, Trim},
    shows, video,
    youtube::{self, Stop},
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use lofty::{config::ParseOptions, file::TaggedFileExt, probe::Probe, tag::ItemKey};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
        mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel},
    },
    time::{Duration, Instant},
};
use symphonia::core::{
    codecs::audio::{AudioDecoder, AudioDecoderOptions},
    errors::Error as SymError,
    formats::{FormatReader, SeekMode, SeekTo, TrackType, probe::Hint},
    io::MediaSourceStream,
    units::{Time, TimeBase},
};

/// The song that follows the one playing.
#[derive(Clone, Debug, PartialEq)]
pub struct Next {
    pub id: i64,
    pub path: PathBuf,
    /// Change in dB that brings it to the common loudness (`measure`). None plays it as it is.
    pub gain: Option<f32>,
    /// Follows on the same record: joined without a gap and never crossfaded.
    pub together: bool,
}

pub enum Cmd {
    Play { id: i64, path: PathBuf, at: f64, paused: bool, gain: Option<f32> },
    /// What to roll into when the current file ends, so there is no gap.
    Next(Option<Next>),
    Seek(f64),
    Pause(bool),
    /// The sound device went away or changed.
    Reopen,
    /// Seconds two songs overlap when one rolls into the next, 0 to 12.
    Crossfade(f32),
    /// 0.5 to 3, pitch stays. Holds for everything played until changed.
    Speed(f32),
    /// Shorten long pauses. Holds for everything played until changed.
    SkipSilence(bool),
    /// A song's gain in dB became known or changed. Eases over if it is playing.
    Gain(i64, Option<f32>),
    /// Stop when the song being heard ends (`Event::Ended`), once.
    StopAfter(bool),
    /// Fade away over this many seconds, then pause (`Event::Faded`). Play or Pause call it off.
    FadeOut(f32),
    /// Play through the device with this name (see `outputs`), or whatever the system uses.
    Device(Option<String>),
}

pub enum Event {
    /// Rolled into this song by itself; also when it is the same song again.
    Started(i64),
    Ended,
    Failed(i64, Option<String>),
    /// Something from the web has arrived and is about to be heard.
    Ready,
    NoDevice,
    /// A `FadeOut` has finished and the player is now paused.
    Faded,
}

/// Names of the devices sound can come out of. May take some milliseconds.
pub fn outputs() -> Vec<String> {
    let all = cpal::default_host().output_devices();
    all.map(|d| d.filter_map(|d| Some(d.description().ok()?.name().to_string())).collect()).unwrap_or_default()
}

/// One stretch of continuous sound. A seek or a new song swaps in a fresh one, which drops
/// whatever was still waiting in the old ring.
struct Run {
    ring: rtrb::Consumer<f32>,
    played: Arc<AtomicU64>,
}

/// From this frame of the run on: which song is heard, where in it, and how fast it goes by.
#[derive(Clone, Copy, Debug)]
struct Mark {
    frame: u64,
    /// Counts songs, so that the same one twice in a row is still two.
    serial: u64,
    id: i64,
    at: f64,
    speed: f64,
}

#[derive(Default)]
struct Shared {
    volume: AtomicU32,
    /// How loud it is right now, before the volume.
    level: AtomicU32,
    open: AtomicBool,
    /// Frames played in this run, and what they belong to.
    run: Mutex<(Arc<AtomicU64>, Vec<Mark>)>,
    rate: AtomicU32,
    /// Counts requests to play something else, so a slow connection never holds one up.
    asked: Arc<AtomicU64>,
    /// What the listener last asked for, ahead of the queue of commands.
    hold: AtomicBool,
    eq: EqSet,
    /// Share of full level lost per frame while fading out; zero when not.
    dim: AtomicU32,
}

impl Shared {
    fn position(&self) -> Option<(u64, i64, f64)> {
        let run = self.run.lock().unwrap();
        let n = run.0.load(Relaxed);
        let m = run.1.iter().rev().find(|m| m.frame <= n)?;
        Some((m.serial, m.id, m.at + (n - m.frame) as f64 / self.rate.load(Relaxed) as f64 * m.speed))
    }
}

pub struct Player {
    tx: Sender<Cmd>,
    shared: Arc<Shared>,
}

impl Player {
    pub fn new(on: impl Fn(Event) + Send + 'static) -> Self {
        let (tx, rx) = channel();
        let shared = Arc::new(Shared { rate: AtomicU32::new(48000), ..Default::default() });
        let (s, t) = (shared.clone(), tx.clone());
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                let e = Engine {
                    shared: s,
                    tx: t,
                    on: Box::new(on),
                    out: None,
                    wanted: None,
                    deck: None,
                    next: None,
                    rolled: None,
                    coming: None,
                    paused: true,
                    last: 0,
                    serial: 0,
                    opened: Vec::new(),
                    pending: Vec::new(),
                    from: 0,
                    written: 0,
                    ending: false,
                    turn: 0,
                    fade: 0.0,
                    speed: 1.0,
                    skip: false,
                    stop_after: false,
                    hush: None,
                };
                e.run(rx)
            })
            .expect("audio thread");
        Player { tx, shared }
    }
    pub fn send(&self, c: Cmd) {
        match &c {
            Cmd::Play { paused, .. } => {
                self.shared.hold.store(*paused, Relaxed);
                self.shared.asked.fetch_add(1, Relaxed);
            }
            Cmd::Seek(_) => {
                self.shared.asked.fetch_add(1, Relaxed);
            }
            Cmd::Pause(p) => {
                self.shared.hold.store(*p, Relaxed);
                if *p {
                    self.shared.open.store(false, Relaxed);
                }
            }
            _ => {}
        }
        let _ = self.tx.send(c);
    }
    /// 0..1 as shown on the slider; squared so the low end is usable.
    pub fn volume(&self, v: f32) {
        self.shared.volume.store((v * v).to_bits(), Relaxed);
    }
    /// How loud the song is right now, whatever the volume.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.shared.level.load(Relaxed))
    }
    /// Gains in dB (-12 to 12) for `sound::BANDS`. Heard at once; costs nothing when off or flat.
    pub fn equalizer(&self, on: bool, gains: [f32; 10]) {
        self.shared.eq.set(on, gains);
    }
    /// The same as `position`, to be asked from another thread.
    pub fn clock(&self) -> impl Fn() -> Option<(i64, f64)> + Send + 'static {
        let s = self.shared.clone();
        move || s.position().map(|p| (p.1, p.2))
    }
    /// Song now coming out of the speakers and the position in it.
    pub fn position(&self) -> Option<(i64, f64)> {
        self.shared.position().map(|p| (p.1, p.2))
    }
}

struct Out {
    stream: cpal::Stream,
    swap: Arc<Mutex<Option<Run>>>,
    ring: rtrb::Producer<f32>,
    rate: u32,
    /// Standing in for a chosen device that is not there.
    spare: bool,
}

type Opened = Result<Source, Option<String>>;

struct Engine {
    shared: Arc<Shared>,
    tx: Sender<Cmd>,
    on: Box<dyn Fn(Event) + Send>,
    out: Option<Out>,
    /// Name of the chosen device; None follows the system.
    wanted: Option<String>,
    deck: Option<Deck>,
    next: Option<Next>,
    /// Already on its way through the ring, but not heard yet.
    rolled: Option<Next>,
    /// `next` being opened.
    coming: Option<Receiver<Opened>>,
    paused: bool,
    /// Song most recently announced to the interface, by serial number.
    last: u64,
    serial: u64,
    /// Last few files opened, so a seek can reopen the one being heard.
    opened: Vec<Next>,
    /// Stereo samples on their way into the ring, and how many are already in.
    pending: Vec<f32>,
    from: usize,
    written: u64,
    ending: bool,
    /// Requests handled so far, to compare with `asked`.
    turn: u64,
    fade: f32,
    speed: f32,
    skip: bool,
    stop_after: bool,
    /// When a fade-out will be done.
    hush: Option<Instant>,
}

impl Engine {
    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            // Asleep while paused or finished, otherwise wake often enough to keep the ring full.
            let busy = !self.paused && (self.deck.is_some() || self.ending);
            let cmd = if busy {
                match rx.recv_timeout(Duration::from_millis(80)) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(_) => return,
                }
            } else {
                match rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => return,
                }
            };
            match cmd {
                Some(Cmd::Play { id, path, at, paused, gain }) => {
                    self.turn += 1;
                    self.paused = paused;
                    self.calm();
                    self.rolled = None;
                    self.start(Next { id, path, gain, together: false }, at);
                }
                Some(Cmd::Next(n)) => {
                    if let Some(id) = n.as_ref().and_then(|n| youtube::of(&n.path)) {
                        youtube::warm(id);
                    }
                    if self.next.as_ref().map(|n| &n.path) != n.as_ref().map(|n| &n.path) {
                        self.coming = None;
                    }
                    self.next = n;
                }
                Some(Cmd::Seek(at)) => {
                    self.turn += 1;
                    self.restart(Some(at));
                }
                Some(Cmd::Pause(p)) => {
                    self.pause(p);
                    self.calm();
                }
                Some(Cmd::Reopen) => self.reopen(),
                Some(Cmd::Device(name)) => {
                    self.wanted = name;
                    self.reopen();
                }
                Some(Cmd::Crossfade(s)) => self.fade = if s.is_finite() { s.clamp(0.0, 12.0) } else { 0.0 },
                Some(Cmd::Speed(s)) => self.speed = if s.is_finite() { s.clamp(0.5, 3.0) } else { 1.0 },
                Some(Cmd::SkipSilence(on)) => self.skip = on,
                Some(Cmd::Gain(id, gain)) => {
                    self.opened.iter_mut().chain(&mut self.next).chain(&mut self.rolled).filter(|n| n.id == id).for_each(|n| n.gain = gain);
                    let song = self.shared.run.lock().unwrap().1.last().map(|m| m.id);
                    if let Some(s) = self.deck.as_mut().filter(|_| song == Some(id)).and_then(|d| d.cur.as_mut()) {
                        s.level.ease(gain, 0.5, s.out);
                    }
                }
                Some(Cmd::StopAfter(on)) => {
                    self.stop_after = on;
                    // The next one is already in the ring: take it back out.
                    self.announce();
                    if on && self.rolled.is_some() {
                        self.restart(None);
                    }
                }
                Some(Cmd::FadeOut(secs)) => {
                    let secs = if secs.is_finite() { secs.max(0.05) } else { 1.0 };
                    if busy {
                        let rate = self.shared.rate.load(Relaxed) as f32;
                        self.shared.dim.store((1.0 / (secs * rate)).to_bits(), Relaxed);
                        self.hush = Some(Instant::now() + Duration::from_secs_f32(secs + 0.05));
                    } else {
                        (self.on)(Event::Faded);
                    }
                }
                None => {}
            }
            self.announce();
            if self.hush.is_some_and(|t| Instant::now() >= t) {
                self.pause(true);
                self.calm();
                (self.on)(Event::Faded);
            }
            if self.paused {
                continue;
            }
            if self.ending && self.from >= self.pending.len() {
                if self.shared.run.lock().unwrap().0.load(Relaxed) >= self.written {
                    self.ending = false;
                    self.last = 0;
                    self.stop_after = false;
                    if let Some(o) = &self.out {
                        let _ = o.stream.pause();
                    }
                    self.calm();
                    (self.on)(Event::Ended);
                }
                continue;
            }
            self.fill();
        }
    }

    fn pause(&mut self, p: bool) {
        self.paused = p;
        self.shared.open.store(!p, Relaxed);
        if p {
            // Let the short fade finish before the device stops.
            std::thread::sleep(Duration::from_millis(40));
        }
        if let Some(o) = &self.out {
            let _ = if p { o.stream.pause() } else { o.stream.play() };
        }
    }

    /// Calls off a fade-out.
    fn calm(&mut self) {
        self.hush = None;
        self.shared.dim.store(0, Relaxed);
    }

    fn reopen(&mut self) {
        self.out = None;
        if self.deck.is_some() || self.ending {
            self.restart(None);
        }
    }

    /// Tops the ring up, rolling into the next song when one runs out.
    fn fill(&mut self) {
        while let Some(o) = &mut self.out {
            if self.from < self.pending.len() {
                let n = o.ring.slots().min(self.pending.len() - self.from) & !1;
                if n == 0 {
                    return;
                }
                if let Ok(chunk) = o.ring.write_chunk_uninit(n) {
                    chunk.fill_from_iter(self.pending[self.from..self.from + n].iter().copied());
                }
                self.from += n;
                self.written += n as u64 / 2;
                continue;
            }
            self.pending.clear();
            self.from = 0;
            let rate = o.rate as f64;
            let stopped = self.stop().now();
            let Some(deck) = &mut self.deck else { return };
            deck.speed = self.speed as f64;
            deck.skip = self.skip;
            let next = self.next.as_ref().filter(|_| !self.stop_after);
            deck.fade = next.filter(|n| !n.together).map_or(0, |_| (self.fade as f64 * rate * deck.speed) as usize);
            let (due, near) = (deck.due(), deck.left().is_some_and(|l| l < (self.fade as f64 + 8.0) * rate * deck.speed));
            // Something from the web is asked for ahead of time, off this thread.
            if next.is_some_and(|n| due || near && far(&n.path)) {
                self.fetch();
            }
            if due && !stopped {
                if let Some(Ok(s)) = self.arrived(false) {
                    self.roll(s, true);
                }
            }
            let deck = self.deck.as_mut().unwrap();
            if deck.make(&mut self.pending) {
                self.mark();
                continue;
            }
            let trouble = deck.cur.as_ref().and_then(|s| s.web.as_ref()).and_then(|w| w());
            if self.stop().now() {
                self.deck = None;
                return;
            }
            if let Some(why) = trouble {
                self.deck = None;
                let id = self.shared.run.lock().unwrap().1.last().map_or(0, |m| m.id);
                (self.on)(Event::Failed(id, Some(why)));
                return;
            }
            let mut failed = None;
            if self.next.is_some() && !self.stop_after {
                self.fetch();
                match self.arrived(true) {
                    Some(Ok(s)) => {
                        self.roll(s, false);
                        continue;
                    }
                    _ if self.stop().now() => {
                        self.deck = None;
                        return;
                    }
                    r => failed = self.next.take().map(|n| (n.id, r.and_then(|r| r.err()).flatten())),
                }
                self.coming = None;
            }
            // Nothing follows: let out what the tempo change still holds, and finish.
            if let Some(d) = &mut self.deck {
                d.finish(&mut self.pending);
            }
            self.mark();
            self.deck = None;
            self.ending = true;
            if let Some((id, why)) = failed {
                (self.on)(Event::Failed(id, why));
            }
        }
    }

    /// Puts the song that was fetched on the deck, over the end of this one or right after it.
    fn roll(&mut self, mut s: Source, over: bool) {
        let (Some(n), Some(deck)) = (self.next.take(), &mut self.deck) else { return };
        self.coming = None;
        s.level = Level::new(n.gain);
        if let Some(old) = deck.cur.as_ref().filter(|_| n.together) {
            // One record, one flow: no step in level at the join.
            s.level.now = old.level.now;
            s.level.ease(n.gain, 3.0, s.out);
        }
        self.serial += 1;
        deck.put(s, n.id, self.serial, over);
        self.remember(n.clone());
        self.rolled = Some(n);
    }

    /// Starts opening `next`. Files open right here, which takes a moment; the web gets a thread.
    fn fetch(&mut self) {
        let (None, Some(n), Some(o)) = (&self.coming, &self.next, &self.out) else { return };
        let (tx, rx) = channel();
        let (n, rate, stop) = (n.clone(), o.rate, self.stop());
        self.coming = Some(rx);
        if far(&n.path) {
            std::thread::spawn(move || tx.send(open(&n, 0.0, rate, stop)));
        } else {
            let _ = tx.send(open(&n, 0.0, rate, stop));
        }
    }

    /// What `fetch` brought. A failure stays until it is waited for, so the song now playing is
    /// heard to its end first.
    fn arrived(&mut self, wait: bool) -> Option<Opened> {
        let rx = self.coming.as_ref()?;
        let r = if wait {
            rx.recv().unwrap_or(Err(None))
        } else {
            match rx.try_recv() {
                Ok(r) => r,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => Err(None),
            }
        };
        if !wait && r.is_err() {
            let (tx, rx) = channel();
            let _ = tx.send(r);
            self.coming = Some(rx);
            return None;
        }
        Some(r)
    }

    /// Passes the deck's marks on to whoever asks for the position, and forgets old ones.
    fn mark(&mut self) {
        let Some(new) = self.deck.as_mut().map(|d| &mut d.marks).filter(|m| !m.is_empty()) else { return };
        let mut run = self.shared.run.lock().unwrap();
        let n = run.0.load(Relaxed);
        let old = run.1.iter().rposition(|m| m.frame <= n).unwrap_or(0);
        run.1.drain(..old);
        run.1.append(new);
    }

    /// Starts the song being heard again, somewhere else in it or on a new device.
    fn restart(&mut self, at: Option<f64>) {
        let Some((serial, id, pos)) = self.shared.position() else { return };
        // What was about to follow has not been heard yet, so it still follows.
        if let Some(n) = self.rolled.take() {
            if serial != self.serial && self.next.is_none() {
                self.next = Some(n);
            }
        }
        if let Some(n) = self.opened.iter().find(|p| p.id == id).cloned() {
            self.start(n, at.unwrap_or(pos));
        }
    }

    fn stop(&self) -> Stop {
        Stop { asked: self.shared.asked.clone(), turn: self.turn }
    }

    fn announce(&mut self) {
        if let Some((serial, id, _)) = self.shared.position() {
            if serial != self.last && (self.deck.is_some() || self.ending) {
                self.last = serial;
                if serial == self.serial {
                    self.rolled = None;
                }
                (self.on)(Event::Started(id));
            }
        }
    }

    fn start(&mut self, song: Next, at: f64) {
        self.pending.clear();
        self.from = 0;
        self.written = 0;
        self.ending = false;
        self.deck = None;
        self.coming = None;
        // The chosen device may have come back.
        if self.out.as_ref().is_some_and(|o| o.spare) && self.wanted.as_ref().is_some_and(|w| outputs().contains(w)) {
            self.out = None;
        }
        if self.out.is_none() {
            self.out = self.device();
        }
        let Some(o) = &mut self.out else { return (self.on)(Event::NoDevice) };
        self.serial += 1;
        self.last = self.serial;
        // Half a second of stereo sound.
        let (tx, ring) = rtrb::RingBuffer::new(o.rate as usize);
        let played = Arc::new(AtomicU64::new(0));
        o.ring = tx;
        let first = Mark { frame: 0, serial: self.serial, id: song.id, at, speed: self.speed as f64 };
        *self.shared.run.lock().unwrap() = (played.clone(), vec![first]);
        *o.swap.lock().unwrap() = Some(Run { ring, played });
        let (web, rate) = (far(&song.path), o.rate);
        self.remember(song.clone());
        match open(&song, at, rate, self.stop()) {
            Ok(s) => self.deck = Some(Deck::new(s, song.id, self.serial, at)),
            Err(_) if self.stop().now() => return,
            Err(why) => return (self.on)(Event::Failed(song.id, why)),
        }
        self.shared.open.store(!self.paused && !self.shared.hold.load(Relaxed), Relaxed);
        let o = self.out.as_ref().unwrap();
        let _ = if self.paused { o.stream.pause() } else { o.stream.play() };
        if web {
            (self.on)(Event::Ready);
        }
    }

    fn remember(&mut self, song: Next) {
        self.opened.retain(|x| x.id != song.id);
        self.opened.push(song);
        if self.opened.len() > 4 {
            self.opened.remove(0);
        }
    }

    /// The chosen device if it is there and works, otherwise the system's own.
    fn device(&self) -> Option<Out> {
        let host = cpal::default_host();
        if let Some(w) = &self.wanted {
            let named = |d: &cpal::Device| d.description().is_ok_and(|d| d.name() == w);
            if let Some(o) = host.output_devices().ok().and_then(|mut d| d.find(named)).and_then(|d| self.through(d)) {
                return Some(o);
            }
        }
        // cpal reports a change of default device as an error, which reopens this on the new one.
        let mut o = self.through(host.default_output_device()?)?;
        o.spare = self.wanted.is_some();
        Some(o)
    }

    fn through(&self, dev: cpal::Device) -> Option<Out> {
        let conf: cpal::StreamConfig = dev.default_output_config().ok()?.into();
        let (rate, channels) = (conf.sample_rate, conf.channels as usize);
        let swap = Arc::new(Mutex::new(None::<Run>));
        let mut voice = Voice::new(swap.clone(), self.shared.clone(), rate);
        let tx = self.tx.clone();
        let mut lost = false;
        let stream = dev
            .build_output_stream(
                conf,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| voice.speak(data, channels),
                move |e: cpal::Error| {
                    if !lost && !matches!(e.kind(), cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied) {
                        lost = true;
                        let _ = tx.send(Cmd::Reopen);
                    }
                },
                None,
            )
            .map_err(|e| eprintln!("sound device: {e}"))
            .ok()?;
        self.shared.rate.store(rate, Relaxed);
        let (ring, _) = rtrb::RingBuffer::new(2);
        Some(Out { stream, swap, ring, rate, spare: false })
    }
}

/// The last step before the sound card, on its own thread.
struct Voice {
    inbox: Arc<Mutex<Option<Run>>>,
    shared: Arc<Shared>,
    run: Option<Run>,
    gain: f32,
    gate: f32,
    dim: f32,
    step: f32,
    eq: Eq,
    limit: Limit,
}

impl Voice {
    fn new(inbox: Arc<Mutex<Option<Run>>>, shared: Arc<Shared>, rate: u32) -> Self {
        let step = 1.0 / (rate as f32 * 0.012);
        Voice { inbox, shared, run: None, gain: 0.0, gate: 0.0, dim: 1.0, step, eq: Eq::new(rate), limit: Limit::new(rate) }
    }

    fn speak(&mut self, data: &mut [f32], channels: usize) {
        data.fill(0.0);
        if let Ok(mut s) = self.inbox.try_lock() {
            if let Some(r) = s.take() {
                self.run = Some(r);
                self.gate = 0.0;
            }
        }
        let Some(r) = &mut self.run else { return };
        let (shared, step) = (&self.shared, self.step);
        self.eq.check(&shared.eq);
        let want = f32::from_bits(shared.volume.load(Relaxed));
        let open = if shared.open.load(Relaxed) { 1.0 } else { 0.0 };
        let dim = f32::from_bits(shared.dim.load(Relaxed));
        let (mut n, mut loud) = (0, 0.0);
        for frame in data.chunks_mut(channels) {
            if (open == 0.0 && self.gate <= 0.0) || r.ring.slots() < 2 {
                break;
            }
            let (Ok(a), Ok(b)) = (r.ring.pop(), r.ring.pop()) else { break };
            n += 1;
            self.gate = (self.gate + (open - self.gate).clamp(-step, step)).clamp(0.0, 1.0);
            self.gain += (want - self.gain).clamp(-step, step);
            self.dim = if dim > 0.0 { (self.dim - dim).max(0.0) } else { (self.dim + step).min(1.0) };
            let g = self.gate * self.gain * self.dim * self.dim;
            loud += a.abs().max(b.abs());
            let (a, b) = self.eq.run(a, b);
            let (a, b) = self.limit.run(a * g, b * g);
            if channels == 1 {
                frame[0] = (a + b) * 0.5;
            } else {
                frame[0] = a;
                frame[1] = b;
            }
        }
        if n > 0 {
            // Evened out over a few of these calls.
            let was = f32::from_bits(shared.level.load(Relaxed));
            shared.level.store((was * 0.85 + loud / n as f32 * 0.15).to_bits(), Relaxed);
        }
        r.played.fetch_add(n, Relaxed);
    }
}

/// Turns songs into one unbroken stream: joins or blends them, trims pauses, changes tempo.
/// With all of that off the decoder writes straight into `out`.
struct Deck {
    cur: Option<Source>,
    /// Frames of overlap with the next song; zero when there is to be none.
    fade: usize,
    /// Sound decoded ahead near the end of a song, so its true end is known before it is due.
    ahead: Vec<f32>,
    from: usize,
    over: bool,
    /// The end of the last song, how far it has been blended in, and its first sample here.
    tail: Option<(Vec<f32>, usize, usize)>,
    speed: f64,
    skip: bool,
    trim: Option<Trim>,
    stretch: Option<Stretch>,
    raw: Vec<f32>,
    mid: Vec<f32>,
    rate: f64,
    /// Frames sent into the tempo change so far, and frames that came out.
    sent: u64,
    made: u64,
    /// Jumps in the clock not heard yet, counted in `sent`; the newest and the latest applied.
    cuts: VecDeque<Mark>,
    newest: Mark,
    here: Mark,
    /// (made, sent, speed) since the speed last changed.
    knot: (f64, f64, f64),
    marks: Vec<Mark>,
}

impl Deck {
    fn new(s: Source, id: i64, serial: u64, at: f64) -> Self {
        let m = Mark { frame: 0, serial, id, at, speed: 1.0 };
        Deck {
            rate: s.out as f64,
            cur: Some(s),
            fade: 0,
            ahead: Vec::new(),
            from: 0,
            over: false,
            tail: None,
            speed: 1.0,
            skip: false,
            trim: None,
            stretch: None,
            raw: Vec::new(),
            mid: Vec::new(),
            sent: 0,
            made: 0,
            cuts: VecDeque::from([m]),
            newest: m,
            here: m,
            knot: (0.0, 0.0, 1.0),
            marks: Vec::new(),
        }
    }

    fn waiting(&self) -> usize {
        (self.ahead.len() - self.from) / 2
    }

    /// Frames of this song still to come, by what the file says about itself.
    fn left(&self) -> Option<f64> {
        Some(self.cur.as_ref()?.left()? + self.waiting() as f64)
    }

    /// The end is known and the next song should start over it now.
    fn due(&self) -> bool {
        let trouble = || self.cur.as_ref().and_then(|s| s.web.as_ref()).is_some_and(|w| w().is_some());
        self.fade > 0 && self.over && self.tail.is_none() && self.waiting() > 0 && self.waiting() <= self.fade && !trouble()
    }

    /// The next song, over what is left of this one (`over`) or straight after it.
    fn put(&mut self, mut s: Source, id: i64, serial: u64, over: bool) {
        if over {
            self.tail = Some((std::mem::take(&mut self.ahead), 0, self.from));
        } else if let Some(old) = self.cur.as_mut().filter(|o| o.rate == s.rate) {
            // The rate conversion runs on through the join, or it would leave a hole there.
            s.resample = old.resample.take().or(s.resample);
        }
        self.ahead.clear();
        (self.from, self.over, self.cur) = (0, false, Some(s));
        if let Some(t) = &mut self.trim {
            t.flush(&mut self.mid, jumps(self.sent, self.rate, &mut self.cuts, &mut self.newest));
        }
        self.newest = Mark { frame: self.sent + self.mid.len() as u64 / 2, serial, id, at: 0.0, speed: 1.0 };
        self.cuts.push_back(self.newest);
    }

    /// Adds some more sound to `out` (perhaps none yet). False when the song has run out.
    fn make(&mut self, out: &mut Vec<f32>) -> bool {
        self.settle(out);
        if self.trim.is_none() && self.stretch.is_none() {
            let n = out.len();
            if !self.pull(out) {
                return !out.is_empty();
            }
            let n = (out.len() - n) as u64 / 2;
            self.sent += n;
            self.made += n;
        } else {
            let mut raw = std::mem::take(&mut self.raw);
            raw.clear();
            let more = self.pull(&mut raw);
            match &mut self.trim {
                Some(t) => t.run(&raw, &mut self.mid, jumps(self.sent, self.rate, &mut self.cuts, &mut self.newest)),
                None => self.mid.extend_from_slice(&raw),
            }
            self.raw = raw;
            if !more && self.mid.is_empty() {
                return !out.is_empty();
            }
            self.pass(out);
        }
        self.note();
        true
    }

    /// Sends what is in `mid` through the tempo change.
    fn pass(&mut self, out: &mut Vec<f32>) {
        let n = out.len();
        match &mut self.stretch {
            Some(s) => s.run(&self.mid, out),
            None => out.extend_from_slice(&self.mid),
        }
        self.sent += self.mid.len() as u64 / 2;
        self.made += (out.len() - n) as u64 / 2;
        self.mid.clear();
    }

    /// Takes on new settings for speed and pauses.
    fn settle(&mut self, out: &mut Vec<f32>) {
        if self.skip != self.trim.is_some() {
            match &mut self.trim {
                Some(t) => {
                    t.flush(&mut self.mid, jumps(self.sent, self.rate, &mut self.cuts, &mut self.newest));
                    self.trim = None;
                    self.pass(out);
                }
                None => self.trim = Some(Trim::new(self.rate as u32)),
            }
        }
        if self.speed == self.knot.2 {
            return;
        }
        self.pass(out);
        self.note();
        let mut used = self.used();
        let made = self.made;
        match &mut self.stretch {
            Some(s) if self.speed == 1.0 => {
                let n = out.len();
                s.flush(out);
                let n = (out.len() - n) as u64 / 2;
                self.made += n;
                used = (self.sent - n) as f64;
                self.stretch = None;
            }
            Some(s) => s.speed = self.speed,
            None => self.stretch = Some(Stretch::new(self.rate as u32, self.speed)),
        }
        self.knot = (made as f64, used, self.speed);
        let at = (self.here.at + (used - self.here.frame as f64) / self.rate).max(0.0);
        self.marks.push(Mark { frame: made, at, speed: self.speed, ..self.here });
        self.note();
    }

    /// Everything still held back, once no more songs follow.
    fn finish(&mut self, out: &mut Vec<f32>) {
        (self.skip, self.speed) = (false, 1.0);
        self.settle(out);
    }

    /// Frames sent that the output has got to.
    fn used(&self) -> f64 {
        self.sent as f64 - self.stretch.as_ref().map_or(0.0, |s| s.held())
    }

    /// Turns the jumps the output has reached into marks.
    fn note(&mut self) {
        let used = self.used();
        while let Some(c) = self.cuts.front().filter(|c| c.frame as f64 <= used) {
            let (made, sent, speed) = self.knot;
            let frame = made + (c.frame as f64 - sent) / speed;
            self.marks.push(Mark { frame: frame.max(0.0).round() as u64, speed, ..*c });
            self.here = *c;
            self.cuts.pop_front();
        }
    }

    /// The songs themselves, joined or blended. False when this one is finished.
    fn pull(&mut self, out: &mut Vec<f32>) -> bool {
        if self.tail.is_some() {
            self.blend(out);
            return true;
        }
        let want = self.lookahead();
        let Some(src) = &mut self.cur else { return false };
        if want == 0 && self.ahead.is_empty() {
            self.over = self.over || !src.read(out);
            return !self.over;
        }
        if self.from > self.ahead.len() / 2 {
            self.ahead.drain(..self.from);
            self.from = 0;
        }
        let known = self.over;
        while !self.over && (self.ahead.len() - self.from) / 2 <= want {
            self.over = !src.read(&mut self.ahead);
        }
        let left = self.waiting();
        if !known && self.over && left > 0 && left <= self.fade {
            // Found the end just in time: the next song gets its chance before anything more goes.
            return true;
        }
        let n = match self.over {
            true if left > self.fade => left - self.fade,
            true => left,
            false => left - want,
        };
        let n = n.min(1024) * 2;
        out.extend_from_slice(&self.ahead[self.from..self.from + n]);
        self.from += n;
        if self.from == self.ahead.len() {
            (self.ahead, self.from) = (Vec::new(), 0);
        }
        n > 0
    }

    /// How much sound to hold ready: none until the end is near, then twice what has played
    /// since, so there is never a burst of work.
    fn lookahead(&self) -> usize {
        let Some(src) = self.cur.as_ref().filter(|_| self.fade > 0) else { return 0 };
        let played = src.given as f64 - self.waiting() as f64;
        let near = self.left().map_or(f64::MAX, |l| self.fade as f64 * 1.5 + 2.0 * self.rate - l);
        (near.min(played) * 2.0).clamp(0.0, self.fade as f64) as usize
    }

    /// Lays the start of this song over the end of the last at constant power.
    fn blend(&mut self, out: &mut Vec<f32>) {
        let (Some((tail, done, from)), Some(src)) = (&mut self.tail, &mut self.cur) else { return };
        let (start, len) = (out.len(), (tail.len() - *from) / 2);
        if !src.read(out) {
            // Shorter than the fade: the old song goes on fading by itself.
            out.resize(start + (len - *done) * 2, 0.0);
        }
        let old = tail[(*from + *done * 2)..].chunks_exact(2);
        let mut n = 0;
        for (new, old) in out[start..].chunks_exact_mut(2).zip(old) {
            let (up, down) = ((*done + n) as f32 / len as f32 * std::f32::consts::FRAC_PI_2).sin_cos();
            new[0] = new[0] * up + old[0] * down;
            new[1] = new[1] * up + old[1] * down;
            n += 1;
        }
        *done += n;
        if *done == len {
            self.tail = None;
        }
    }
}

/// Records pauses left out as jumps in the clock.
fn jumps<'a>(sent: u64, rate: f64, cuts: &'a mut VecDeque<Mark>, newest: &'a mut Mark) -> impl FnMut(usize, u64) + 'a {
    move |len, gone| {
        let frame = sent + len as u64 / 2;
        newest.at += (frame - newest.frame + gone) as f64 / rate;
        newest.frame = frame;
        cuts.push_back(*newest);
    }
}

/// A song's gain, eased when it changes.
struct Level {
    now: f32,
    to: f32,
    step: f32,
}

impl Level {
    fn new(gain: Option<f32>) -> Self {
        let g = Self::factor(gain);
        Level { now: g, to: g, step: 0.0 }
    }
    fn factor(gain: Option<f32>) -> f32 {
        10f32.powf(gain.filter(|g| g.is_finite()).unwrap_or(0.0).clamp(-40.0, 20.0) / 20.0)
    }
    fn ease(&mut self, gain: Option<f32>, secs: f32, rate: u32) {
        self.to = Self::factor(gain);
        self.step = (self.to - self.now).abs() / (secs * rate as f32);
    }
    fn run(&mut self, sound: &mut [f32]) {
        if self.now == self.to {
            if self.now != 1.0 {
                sound.iter_mut().for_each(|v| *v *= self.now);
            }
            return;
        }
        for f in sound.chunks_exact_mut(2) {
            let gap = self.to - self.now;
            self.now = if gap.abs() <= self.step { self.to } else { self.now + self.step.copysign(gap) };
            f[0] *= self.now;
            f[1] *= self.now;
        }
    }
}

/// The gain in dB that brings a file to -14 LUFS without pushing its peaks past -1 dB: from its
/// tags if they say, else by listening to it, which takes about a second for an ordinary song.
/// None when there is nothing to hear or it comes from the web. Meant for a background thread.
pub fn measure(path: &Path) -> Option<f32> {
    if far(path) {
        return None;
    }
    tagged(path).or_else(|| listen(path))
}

const TARGET: f32 = -14.0;

fn fit(gain: f32, peak: f32) -> f32 {
    let room = if peak > 0.0 { -1.0 - 20.0 * peak.log10() } else { f32::MAX };
    gain.min(room).clamp(-30.0, 20.0)
}

/// ReplayGain or R128 tags, turned into the gain `measure` gives.
fn tagged(path: &Path) -> Option<f32> {
    let quick = ParseOptions::new().read_properties(false).read_cover_art(false);
    let file = Probe::open(path).ok()?.options(quick).read().ok()?;
    let number = |k| {
        let s = file.tags().iter().find_map(|t| t.get_string(k))?.trim();
        let s = s.trim_end_matches(['d', 'D', 'b', 'B', ' ']);
        s.parse::<f32>().ok().filter(|v| v.is_finite())
    };
    let peak = number(ItemKey::ReplayGainTrackPeak).unwrap_or(0.0);
    // ReplayGain aims at -18 LUFS; R128 at -23, counted in 256ths of a dB.
    let gain = number(ItemKey::ReplayGainTrackGain).map(|g| g + TARGET + 18.0);
    let gain = gain.or_else(|| number(ItemKey::R128TrackGain).map(|g| g / 256.0 + TARGET + 23.0))?;
    Some(fit(gain, peak))
}

fn listen(path: &Path) -> Option<f32> {
    let mut s = Source::open(path, 0.0, 0).ok()?;
    let rate = s.out;
    let mut m = Meter::new(rate);
    let mut buf = Vec::new();
    let secs = s.left().map_or(0.0, |l| l / rate as f64);
    // A book need not be read whole: twenty samples of fifteen seconds will do.
    let (parts, each) = if secs > 900.0 { (20, 15 * rate as usize) } else { (1, usize::MAX) };
    for p in 0..parts {
        if p > 0 && s.jump(secs * p as f64 / parts as f64, SeekMode::Coarse).is_none() {
            break;
        }
        let mut n = 0;
        while n < each && s.read(&mut buf) {
            n += buf.len() / 2;
            m.add(&buf);
            buf.clear();
        }
    }
    Some(fit(TARGET - m.loudness()? as f32, m.peak))
}

/// How loud a file is in each of `parts` equal parts, the loudest being 255. For a background thread.
pub fn shape(path: &Path, parts: usize) -> Option<Vec<u8>> {
    if far(path) {
        return None;
    }
    let mut s = Source::open(path, 0.0, 0).ok()?;
    let rate = s.out as f64;
    let total = s.left().filter(|t| *t > 0.0)?;
    let mut sums = vec![(0f64, 0u64); parts];
    let mut buf = Vec::new();
    let mut add = |i: usize, buf: &[f32]| {
        let p = &mut sums[i.min(parts - 1)];
        p.0 += buf.iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
        p.1 += buf.len() as u64;
    };
    if total / rate > 900.0 {
        // Books and long mixes: a quarter of a second from each part will do.
        for i in 0..parts {
            if s.jump(total / rate * (i as f64 + 0.5) / parts as f64, SeekMode::Coarse).is_none() {
                break;
            }
            let mut n = 0;
            while n < s.out as usize / 4 && s.read(&mut buf) {
                n += buf.len() / 2;
                add(i, &buf);
                buf.clear();
            }
        }
    } else {
        let mut n = 0usize;
        while s.read(&mut buf) {
            for c in buf.chunks(1024) {
                add((n as f64 / total * parts as f64) as usize, c);
                n += c.len() / 2;
            }
            buf.clear();
        }
    }
    let rms: Vec<f64> = sums.iter().map(|(s, n)| if *n > 0 { (s / *n as f64).sqrt() } else { 0.0 }).collect();
    let top = rms.iter().cloned().fold(0.0, f64::max);
    Some(rms.iter().map(|v| if top > 0.0 { (v / top * 255.0) as u8 } else { 0 }).collect())
}

/// Comes from the web, so it may take a while or break off.
pub fn far(path: &Path) -> bool {
    youtube::of(path).is_some() || shows::of(path).is_some()
}

fn open(song: &Next, at: f64, rate: u32, stop: Stop) -> Opened {
    let mut s = match (youtube::of(&song.path), shows::of(&song.path)) {
        (Some(v), _) => Source::web(v, at, rate, stop).map_err(Some)?,
        (_, Some(url)) => Source::far(url, at, rate, stop).map_err(Some)?,
        _ => Source::open(&song.path, at, rate).map_err(|e| {
            eprintln!("cannot play {}: {e}", song.path.display());
            None
        })?,
    };
    s.level = Level::new(song.gain);
    Ok(s)
}

/// The sound of a video, read by Windows, for the kinds Symphonia doesn't know.
struct Film(video::Sound);
// Files are opened, read and closed on the player's own thread; only streams from the web, which
// never hold one of these, are handed from one thread to another.
unsafe impl Send for Film {}

enum Feed {
    Own { format: Box<dyn FormatReader>, decoder: Box<dyn AudioDecoder>, track: u32, base: Option<TimeBase> },
    Film(Film),
}

struct Source {
    feed: Feed,
    rate: u32,
    /// Frames still to drop after a seek landed early.
    skip: u64,
    resample: Option<Resample>,
    buf: Vec<f32>,
    /// Tells why a stream from the web ended early, if it did.
    web: Option<Box<dyn Fn() -> Option<String> + Send>>,
    /// Rate of the sound handed out, frames handed out, and frames expected in all.
    out: u32,
    given: u64,
    total: Option<f64>,
    level: Level,
}

impl Source {
    /// A video's sound. The stream already starts near `at`, so there is nothing to seek.
    fn web(id: &str, at: f64, out: u32, stop: Stop) -> Result<Self, String> {
        let (web, health, skip) = youtube::open(id, at, stop)?;
        let mut hint = Hint::new();
        hint.with_extension("m4a");
        let mss = MediaSourceStream::new(Box::new(web), Default::default());
        let mut s = Self::begin(mss, hint, 0.0, out).map_err(|e| {
            eprintln!("cannot play {id}: {e}");
            health.trouble().unwrap_or("Deadwax can’t read the sound YouTube sent.".into())
        })?;
        s.skip = (skip * s.rate as f64) as u64;
        s.total = s.total.map(|t| t - at * out as f64);
        s.web = Some(Box::new(move || health.trouble()));
        Ok(s)
    }

    /// An episode of a show, from the web.
    fn far(url: &str, at: f64, out: u32, stop: Stop) -> Result<Self, String> {
        let shows::Stream { source, health, ext, seek } = shows::open(url, at, stop)?;
        let mut hint = Hint::new();
        if !ext.is_empty() {
            hint.with_extension(ext);
        }
        let mut s = Self::begin(MediaSourceStream::new(source, Default::default()), hint, seek, out).map_err(|e| {
            eprintln!("cannot play {url}: {e}");
            health.trouble().unwrap_or("Deadwax can’t play that kind of file.".into())
        })?;
        if seek == 0.0 && at > 0.0 {
            s.total = s.total.map(|t| (t - at * out as f64).max(0.0));
        }
        s.web = Some(Box::new(move || health.trouble()));
        Ok(s)
    }

    fn open(path: &Path, at: f64, out: u32) -> Result<Self, SymError> {
        let mut hint = Hint::new();
        if let Some(e) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(e);
        }
        let mss = MediaSourceStream::new(shows::file(path)?, Default::default());
        Self::begin(mss, hint, at, out).or_else(|e| Self::film(path, at, out).ok_or(e))
    }

    fn film(path: &Path, at: f64, out: u32) -> Option<Self> {
        let kind = path.extension()?.to_str()?.to_lowercase();
        if !["mp4", "m4v", "mkv", "mov", "webm", "avi", "wmv"].contains(&kind.as_str()) {
            return None;
        }
        let secs = video::probe(path).map(|i| i.secs).filter(|s| *s > 0.0);
        let sound = video::Sound::open(path, at)?;
        let rate = sound.rate;
        let out = if out == 0 { rate } else { out };
        let resample = (rate != out).then(|| Resample::new(rate, out));
        let total = secs.map(|s| (s - at).max(0.0) * out as f64);
        Some(Source { feed: Feed::Film(Film(sound)), rate, skip: 0, resample, buf: Vec::new(), web: None, out, given: 0, total, level: Level::new(None) })
    }

    /// `out` is the rate wanted; zero keeps the file's own.
    fn begin(mss: MediaSourceStream<'static>, hint: Hint, at: f64, out: u32) -> Result<Self, SymError> {
        let format = symphonia::default::get_probe().probe(&hint, mss, Default::default(), Default::default())?;
        let t = format.default_track(TrackType::Audio).ok_or(SymError::Unsupported("no sound in file"))?;
        let (track, base) = (t.id, t.time_base);
        let params = t.codec_params.as_ref().and_then(|p| p.audio()).ok_or(SymError::Unsupported("no sound in file"))?.clone();
        let decoder = symphonia::default::get_codecs().make_audio_decoder(&params, &AudioDecoderOptions::default())?;
        let rate = params.sample_rate.unwrap_or(44100);
        let out = if out == 0 { rate } else { out };
        let secs = base.zip(t.duration).and_then(|(b, d)| b.calc_duration(d)).map(|t| t.as_secs_f64());
        let secs = secs.or(t.num_frames.map(|n| n as f64 / rate as f64)).filter(|s| *s > 0.0);
        let resample = (rate != out).then(|| Resample::new(rate, out));
        let total = secs.map(|s| (s - at) * out as f64);
        let mut s = Source { feed: Feed::Own { format, decoder, track, base }, rate, skip: 0, resample, buf: Vec::new(), web: None, out, given: 0, total, level: Level::new(None) };
        if at > 0.0 {
            s.jump(at, SeekMode::Accurate);
        }
        Ok(s)
    }

    fn jump(&mut self, at: f64, mode: SeekMode) -> Option<()> {
        let (format, decoder, track, base) = match &mut self.feed {
            Feed::Own { format, decoder, track, base } => (format, decoder, *track, *base),
            Feed::Film(f) => return f.0.seek(at),
        };
        let to = SeekTo::Time { time: Time::try_from_secs_f64(at)?, track_id: Some(track) };
        let s = format.seek(mode, to).ok()?;
        decoder.reset();
        if let Some(b) = base {
            let landed = b.calc_time_saturating(s.actual_ts).as_secs_f64();
            self.skip = ((at - landed).max(0.0) * self.rate as f64) as u64;
        }
        Some(())
    }

    fn left(&self) -> Option<f64> {
        self.total.map(|t| (t - self.given as f64).max(0.0))
    }

    /// Adds the next bit of stereo sound to `out`. False when the file is finished.
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let start = out.len();
        loop {
            let ch = match &mut self.feed {
                Feed::Own { format, decoder, track, .. } => {
                    let Ok(Some(packet)) = format.next_packet() else { return false };
                    if packet.track_id != *track {
                        continue;
                    }
                    let audio = match decoder.decode(&packet) {
                        Ok(a) => a,
                        Err(SymError::DecodeError(_)) => continue,
                        Err(_) => return false,
                    };
                    audio.copy_to_vec_interleaved(&mut self.buf);
                    audio.num_planes().max(1)
                }
                Feed::Film(f) => {
                    self.buf.clear();
                    if !f.0.read(&mut self.buf) {
                        return false;
                    }
                    2
                }
            };
            let frames = self.buf.len() / ch;
            let drop = (self.skip as usize).min(frames);
            self.skip -= drop as u64;
            let stereo = self.buf[drop * ch..].chunks_exact(ch).map(|f| match ch {
                1 => (f[0], f[0]),
                2 => (f[0], f[1]),
                // Front pair plus centre and surrounds, kept below clipping.
                _ => {
                    let c = f[2] * 0.7;
                    let (l, r) = if ch >= 6 { (f[4] * 0.7, f[5] * 0.7) } else { (0.0, 0.0) };
                    ((f[0] + c + l) * 0.42, (f[1] + c + r) * 0.42)
                }
            });
            match &mut self.resample {
                Some(r) => r.run(stereo, out),
                None => stereo.for_each(|(a, b)| out.extend([a, b])),
            }
            if out.len() > start {
                self.level.run(&mut out[start..]);
                self.given += (out.len() - start) as u64 / 2;
                return true;
            }
        }
    }
}

/// Windowed-sinc rate conversion.
struct Resample {
    step: f64,
    pos: f64,
    hist: Vec<(f32, f32)>,
    table: Vec<f32>,
}
const TAPS: usize = 48;
const PHASES: usize = 512;

impl Resample {
    fn new(from: u32, to: u32) -> Self {
        let cut = (to as f64 / from as f64).min(1.0) * 0.96;
        let bessel = |x: f64| {
            let (mut sum, mut term) = (1.0, 1.0);
            for k in 1..32 {
                term *= (x / 2.0 / k as f64).powi(2);
                sum += term;
            }
            sum
        };
        let half = TAPS as f64 / 2.0;
        let mut table = Vec::with_capacity((PHASES + 1) * TAPS);
        for p in 0..=PHASES {
            let start = table.len();
            for t in 0..TAPS {
                let x = t as f64 - (half - 1.0) - p as f64 / PHASES as f64;
                let a = std::f64::consts::PI * x * cut;
                let sinc = if a.abs() < 1e-9 { 1.0 } else { a.sin() / a };
                let w = bessel(9.0 * (1.0 - (x / half).powi(2)).max(0.0).sqrt()) / bessel(9.0);
                table.push((sinc * w * cut) as f32);
            }
            let sum: f32 = table[start..].iter().sum();
            table[start..].iter_mut().for_each(|v| *v /= sum);
        }
        Resample { step: from as f64 / to as f64, pos: 0.0, hist: vec![(0.0, 0.0); TAPS / 2 - 1], table }
    }

    fn run(&mut self, input: impl Iterator<Item = (f32, f32)>, out: &mut Vec<f32>) {
        self.hist.extend(input);
        while self.pos as usize + TAPS <= self.hist.len() {
            let i = self.pos as usize;
            let f = (self.pos - i as f64) * PHASES as f64;
            let (p, mix) = (f as usize, f.fract() as f32);
            let (a, b) = (&self.table[p * TAPS..(p + 1) * TAPS], &self.table[(p + 1) * TAPS..(p + 2) * TAPS]);
            let (mut l, mut r) = (0.0, 0.0);
            for (k, s) in self.hist[i..i + TAPS].iter().enumerate() {
                let w = a[k] + (b[k] - a[k]) * mix;
                l += s.0 * w;
                r += s.1 * w;
            }
            out.extend([l, r]);
            self.pos += self.step;
        }
        let used = (self.pos as usize).min(self.hist.len());
        self.hist.drain(..used);
        self.pos -= used as f64;
    }
}

/// What the player would send to the speakers at 48 kHz stereo: `secs` of a file or address, from `at`.
#[cfg(test)]
pub fn hear(path: &Path, at: f64, secs: f64, stop: Stop) -> Result<Vec<f32>, String> {
    let mut s = match shows::of(path) {
        Some(url) => Source::far(url, at, 48000, stop)?,
        None => Source::open(path, at, 48000).map_err(|e| e.to_string())?,
    };
    let mut out = Vec::new();
    while out.len() < (secs * 96000.0) as usize && s.read(&mut out) {}
    match s.web.and_then(|w| w()) {
        Some(why) => Err(why),
        None => Ok(out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sound that Symphonia doesn't know, read by Windows: right length, and the right place after a jump.
    #[test]
    fn films_are_heard() {
        let dir = Path::new("target/lib2/Clips");
        for n in ["Fluted glass.webm", "Room nine.avi", "Past the buoys.mp4", "Shepherd moon.mkv"] {
            let p = dir.join(n);
            if !p.exists() {
                continue;
            }
            for (at, want) in [(0.0, 40.0), (30.0, 10.0)] {
                let mut s = Source::open(&p, at, 48000).unwrap_or_else(|e| panic!("{n}: {e}"));
                let mut out = Vec::new();
                while s.read(&mut out) {}
                let secs = out.len() as f64 / 96000.0;
                assert!((secs - want).abs() < 0.15, "{n} from {at}: {secs}");
                let loud = out[9600..19200].iter().fold(0f32, |a, b| a.max(b.abs()));
                assert!(loud > 0.05, "{n} is silent");
            }
        }
    }

    /// A 1 kHz tone must come out as a 1 kHz tone, at the right length and level.
    #[test]
    fn resampling_keeps_a_tone() {
        for (from, to) in [(44100u32, 48000u32), (96000, 48000), (48000, 44100)] {
            let mut r = Resample::new(from, to);
            let mut out = Vec::new();
            let tone = |i: usize, rate: u32| (i as f64 * 1000.0 * std::f64::consts::TAU / rate as f64).sin() as f32;
            for c in 0..100 {
                let part = (0..441).map(|i| {
                    let s = tone(c * 441 + i, from);
                    (s, s)
                });
                r.run(part, &mut out);
            }
            let want = 44100.0 * to as f64 / from as f64;
            assert!((out.len() as f64 / 2.0 - want).abs() < 60.0, "{from}->{to}: {} frames", out.len() / 2);
            let err = (200..out.len() / 2 - 200).map(|i| (out[i * 2] - tone(i, to)).abs()).fold(0.0, f32::max);
            assert!(err < 0.002, "{from}->{to}: off by {err}");
        }
    }

    fn dir() -> PathBuf {
        let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-sound");
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    /// Writes stereo sound as a 32-bit float wav.
    fn wav(name: &str, rate: u32, s: &[f32]) -> PathBuf {
        let n = s.len() as u32 * 4;
        let mut b = Vec::new();
        b.extend(b"RIFF");
        b.extend((36 + n).to_le_bytes());
        b.extend(b"WAVEfmt ");
        b.extend(16u32.to_le_bytes());
        b.extend([3u16, 2].iter().flat_map(|v| v.to_le_bytes()));
        b.extend([rate, rate * 8].iter().flat_map(|v| v.to_le_bytes()));
        b.extend([8u16, 32].iter().flat_map(|v| v.to_le_bytes()));
        b.extend(b"data");
        b.extend(n.to_le_bytes());
        b.extend(s.iter().flat_map(|v| v.to_le_bytes()));
        let p = dir().join(name);
        std::fs::write(&p, b).unwrap();
        p
    }
    fn ffmpeg(args: &[&str]) {
        assert!(std::process::Command::new("ffmpeg").args(["-v", "error", "-y"]).args(args).status().unwrap().success(), "{args:?}");
    }
    fn noise(seed: u32, secs: f64, rate: u32, amp: f32) -> Vec<f32> {
        let mut x = seed.wrapping_mul(0x9E37_79B9) | 1;
        (0..(secs * rate as f64) as usize * 2)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x as f32 / u32::MAX as f32 * 2.0 - 1.0) * amp
            })
            .collect()
    }
    fn tone(hz: f64, secs: f64, rate: u32, amp: f64) -> Vec<f32> {
        (0..(secs * rate as f64) as usize).flat_map(|i| [(amp * (std::f64::consts::TAU * hz * i as f64 / rate as f64).sin()) as f32; 2]).collect()
    }
    fn db(x: f32) -> f32 {
        20.0 * x.log10()
    }
    fn rms(s: &[f32]) -> f32 {
        (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt()
    }
    /// Plays files through a deck the way the engine does, without a sound card. `each` runs
    /// before every step with the number of frames made so far.
    fn deck(files: &[PathBuf], out: u32, fade: f64, mut each: impl FnMut(&mut Deck, usize)) -> (Vec<f32>, Vec<Mark>) {
        let mut d = Deck::new(Source::open(&files[0], 0.0, out).unwrap(), 0, 1, 0.0);
        let (mut all, mut marks, mut next) = (Vec::new(), Vec::new(), 1);
        loop {
            each(&mut d, all.len() / 2);
            d.fade = if next < files.len() { (fade * out as f64 * d.speed) as usize } else { 0 };
            let mut buf = Vec::new();
            let mut put = |d: &mut Deck, over| {
                d.put(Source::open(&files[next], 0.0, out).unwrap(), next as i64, next as u64 + 1, over);
                next += 1;
            };
            if d.due() {
                put(&mut d, true);
            }
            let more = d.make(&mut buf);
            let last = !more && marks_end(&d) + 1 == files.len() as u64 + 1;
            if last {
                d.finish(&mut buf);
            } else if !more {
                put(&mut d, false);
            }
            all.append(&mut buf);
            marks.append(&mut d.marks);
            if last {
                return (all, marks);
            }
        }
    }
    fn marks_end(d: &Deck) -> u64 {
        d.cuts.back().unwrap_or(&d.here).serial
    }
    fn at(marks: &[Mark], frame: usize, rate: u32) -> (i64, f64) {
        let m = marks.iter().rev().find(|m| m.frame <= frame as u64).unwrap();
        (m.id, m.at + (frame as u64 - m.frame) as f64 / rate as f64 * m.speed)
    }

    /// One recording cut into three files comes out as if it had never been cut: every sample
    /// the same, with and without rate conversion.
    #[test]
    fn gapless_join_is_exact() {
        for (from, to) in [(48000, 48000), (44100, 48000), (96000, 44100)] {
            let s = noise(7, 3.0, from, 0.8);
            let (a, b) = (100_001 * 2, 100_778 * 2);
            let name = |n: &str| format!("gapless-{from}-{to}-{n}.wav");
            let parts = [wav(&name("a"), from, &s[..a]), wav(&name("b"), from, &s[a..b]), wav(&name("c"), from, &s[b..])];
            let (whole, _) = deck(&[wav(&name("all"), from, &s)], to, 0.0, |_, _| {});
            let (joined, marks) = deck(&parts, to, 0.0, |_, _| {});
            assert_eq!(whole.len(), joined.len());
            // The rate conversion keeps its place as a fraction, so rounding may differ in the
            // last bits with the packet sizes.
            let worst = whole.iter().zip(&joined).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            println!("{from}->{to}: {} frames, biggest difference {worst:e}", joined.len() / 2);
            assert!(worst < 1e-5);
            if from == to {
                assert!(joined == s);
                assert_eq!(marks.iter().map(|m| (m.frame, m.id)).collect::<Vec<_>>(), [(0, 0), (100_001, 1), (100_778, 2)]);
            }
        }
    }

    /// The same through real encoders: FLAC exactly, MP3 and AAC as good as the encoder allows.
    #[test]
    fn gapless_join_of_encoded_files() {
        let s = tone(441.0, 6.0, 44100, 0.5);
        let cut = 130_000 * 2;
        let (a, b) = (wav("enc-a.wav", 44100, &s[..cut]), wav("enc-b.wav", 44100, &s[cut..]));
        for (ext, codec) in [("flac", &["-c:a", "flac"][..]), ("mp3", &["-c:a", "libmp3lame", "-b:a", "320k"]), ("m4a", &["-c:a", "aac", "-b:a", "256k"])] {
            let files = [&a, &b].map(|w| {
                let to = w.with_extension(ext);
                ffmpeg(&[&["-i", w.to_str().unwrap()], codec, &[to.to_str().unwrap()]].concat());
                to
            });
            let (out, marks) = deck(&files, 44100, 0.0, |_, _| {});
            let join = marks[1].frame as usize;
            let err = (join - 2000..join + 2000).map(|i| (out[i * 2] - s[i * 2]).abs()).fold(0.0, f32::max);
            println!("{ext}: {} frames for {}, join at {join}, worst error around it {err:.5}", out.len() / 2, s.len() / 2);
            if ext == "flac" {
                assert_eq!((out.len(), join), (s.len(), cut / 2));
                assert!(err < 0.0001);
            }
        }
    }

    /// Two different noises keep the same power all through the fade, which takes as long as asked.
    #[test]
    fn crossfade_keeps_power() {
        let (a, b) = (noise(1, 20.0, 48000, 0.5), noise(2, 15.0, 48000, 0.5));
        let files = [wav("fade-a.wav", 48000, &a), wav("fade-b.wav", 48000, &b)];
        for fade in [1.0, 6.0, 12.0] {
            let (out, marks) = deck(&files, 48000, fade, |d, _| assert!(d.waiting() as f64 <= fade * 48000.0 + 4096.0));
            let secs = out.len() as f64 / 96000.0;
            assert!((secs - (35.0 - fade)).abs() < 1e-3, "{secs}");
            let full = rms(&out[..96000]);
            let (lo, hi) = out.chunks_exact(48000).map(|w| db(rms(w) / full)).fold((0f32, 0f32), |a, v| (a.0.min(v), a.1.max(v)));
            println!("{fade} s: power stays within {lo:.2} to {hi:.2} dB");
            assert!(lo > -0.2 && hi < 0.2, "{lo} {hi}");
            assert_eq!((marks.len(), marks[1].id, marks[1].at), (2, 1, 0.0));
            assert_eq!(marks[1].frame, ((20.0 - fade) * 48000.0) as u64);
        }
        // Outside the fade both songs are untouched.
        let (out, _) = deck(&files, 48000, 3.0, |_, _| {});
        let n = 17 * 96000;
        assert!(out[..n] == a[..n]);
        assert!(out[out.len() - 12 * 96000..] == b[3 * 96000..]);
    }

    /// Songs shorter than the fade neither break it nor hang.
    #[test]
    fn crossfade_with_tiny_songs() {
        let f: Vec<_> = [5.0, 1.0, 0.3, 4.0].iter().enumerate().map(|(i, s)| wav(&format!("tiny-{i}.wav"), 48000, &noise(i as u32 + 1, *s, 48000, 0.3))).collect();
        let (out, marks) = deck(&f, 48000, 3.0, |_, _| {});
        println!("5 + 1 + 0.3 + 4 s with 3 s fades: {:.2} s, starts {:?}", out.len() as f64 / 96000.0, marks.iter().map(|m| m.frame as f64 / 48000.0).collect::<Vec<_>>());
        assert_eq!(marks.iter().map(|m| m.id).collect::<Vec<_>>(), [0, 1, 2, 3]);
        assert!(out.iter().all(|v| v.abs() < 0.61));
    }

    /// Bursts at known seconds are found where the clock says, whatever speed and trimming do,
    /// also across a join and a crossfade.
    #[test]
    fn clock_follows_speed_and_trimming() {
        let song = |name: &str| {
            let mut s = tone(150.0, 30.0, 48000, 0.0002);
            for t in [2, 5, 9, 14, 20, 25] {
                for i in 0..4800 * 2 {
                    s[t * 96000 + i] = 0.5 * ((i / 2) as f32 * 0.05).sin();
                }
            }
            wav(name, 48000, &s)
        };
        let files = [song("clock-a.wav"), song("clock-b.wav")];
        for (skip, fade) in [(false, 0.0), (true, 0.0), (false, 1.0), (true, 1.0)] {
            let speeds = [1.0, 1.7, 0.6, 3.0, 1.0, 1.3];
            let (out, marks) = deck(&files, 48000, fade, |d, n| {
                d.speed = speeds[(n / if skip { 30_000 } else { 150_000 }) % speeds.len()];
                d.skip = skip;
            });
            let (mut found, mut last, mut worst) = (Vec::new(), -48000i64, 0f64);
            for i in 0..out.len() / 2 {
                if out[i * 2].abs() > 0.1 {
                    if i as i64 - last > 2400 {
                        found.push(at(&marks, i, 48000));
                    }
                    last = i as i64;
                }
            }
            for (f, want) in found.iter().zip([2.0, 5.0, 9.0, 14.0, 20.0, 25.0].iter().cycle()) {
                worst = worst.max((f.1 - want).abs());
            }
            println!("trim {skip}, fade {fade}: {:.1} s for 60, clock off by at most {:.1} ms", out.len() as f64 / 96000.0, worst * 1000.0);
            assert_eq!(found.iter().map(|f| f.0).collect::<Vec<_>>(), [0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1]);
            // At 3x some 60 ms are skipped between pieces, so the first sound of a burst may come
            // from that much later in it. What counts is that errors do not add up.
            assert!(worst < 0.08, "{found:?}");
            let end = at(&marks, out.len() / 2, 48000);
            assert!(end.0 == 1 && (end.1 - 30.0).abs() < 0.001, "{end:?}");
        }
    }

    /// Volume, equalizer and fades as the sound card would get them.
    #[test]
    fn voice_fades_and_equalizes_at_once() {
        let shared = Arc::new(Shared::default());
        let inbox = Arc::new(Mutex::new(None));
        let mut v = Voice::new(inbox.clone(), shared.clone(), 48000);
        let (mut tx, ring) = rtrb::RingBuffer::new(48000 * 20);
        tone(1000.0, 10.0, 48000, 0.25).into_iter().for_each(|s| tx.push(s).unwrap());
        *inbox.lock().unwrap() = Some(Run { ring, played: Default::default() });
        shared.open.store(true, Relaxed);
        shared.volume.store(1f32.to_bits(), Relaxed);
        let mut take = |ms: usize| {
            let mut b = vec![0f32; ms * 96];
            b.chunks_mut(960).for_each(|c| v.speak(c, 2));
            b
        };
        take(100);
        assert!((db(rms(&take(100)) / 0.25) + 3.01).abs() < 0.02);
        let mut g = [0.0; 10];
        g[5] = -12.0;
        shared.eq.set(true, g);
        take(60);
        let got = db(rms(&take(100)) / 0.25) + 3.01;
        println!("1 kHz band down 12: {got:.2} dB, 60 ms after the change");
        assert!((got + 12.0).abs() < 0.1, "{got}");
        shared.dim.store((1.0 / 96000f32).to_bits(), Relaxed);
        let b = take(2100);
        let steps: Vec<f32> = b.chunks(9600).map(rms).collect();
        println!("fade-out over 2 s, dB per 0.1 s: {:.1?}", steps.iter().map(|s| db(s / 0.0444)).collect::<Vec<_>>());
        assert!(steps.windows(2).all(|w| w[1] <= w[0]));
        assert!(b[96000 * 2 + 200..].iter().all(|v| *v == 0.0));
    }

    /// A song's gain, and how it glides when it changes or when a record runs on.
    #[test]
    fn gain_is_applied_and_eased() {
        let mut l = Level::new(Some(-6.0206));
        let mut s = vec![0.5f32; 200];
        l.run(&mut s);
        assert!(s.iter().all(|v| (v - 0.25).abs() < 1e-5));
        l.ease(None, 0.5, 48000);
        let mut s = vec![0.5f32; 48000 * 2];
        l.run(&mut s);
        assert!(s.windows(3).all(|w| (w[2] - w[0]).abs() < 2e-5));
        assert!((s[23990 * 2] - 0.5).abs() < 1e-3 && s[95999] == 0.5);
    }

    #[test]
    fn measures_files_and_reads_tags() {
        let t = wav("measure-23.wav", 44100, &tone(997.0, 10.0, 44100, 0.0708));
        let g = measure(&t).unwrap();
        println!("-23 LUFS tone: {g:.2} dB");
        assert!((g - 9.0).abs() < 0.05, "{g}");
        // Quiet with one loud peak: held back so the peak stays under -1 dB.
        let mut s = tone(997.0, 10.0, 44100, 0.02);
        s[400_000] = 0.5;
        let g = measure(&wav("measure-peak.wav", 44100, &s)).unwrap();
        assert!((g - 5.02).abs() < 0.05, "{g}");
        assert_eq!(measure(&wav("measure-none.wav", 44100, &vec![0.0; 88200])), None);
        for ext in ["flac", "mp3", "m4a", "ogg"] {
            let to = dir().join(format!("tagged.{ext}"));
            let mut args = vec!["-i", t.to_str().unwrap(), "-metadata", "REPLAYGAIN_TRACK_GAIN=-7.50 dB", "-metadata", "REPLAYGAIN_TRACK_PEAK=0.9"];
            if ext == "ogg" {
                args.extend(["-c:a", "libvorbis"]);
            }
            args.push(to.to_str().unwrap());
            ffmpeg(&args);
            println!("{ext}: tag says {:?}, listening says {:?}", tagged(&to), listen(&to));
            // ffmpeg cannot write this tag into an m4a.
            if ext != "m4a" {
                assert!((tagged(&to).unwrap() + 3.5).abs() < 0.01);
            }
            // LAME turns this tone down by 0.45 dB; ffmpeg's meter says the same.
            assert!((listen(&to).unwrap() - 9.0).abs() < 0.5);
        }
    }

    /// Against ffmpeg's own meter, on whatever songs RSIFY_TEST_AUDIO points at.
    #[test]
    fn loudness_agrees_with_ffmpeg() {
        let Some(dir) = std::env::var_os("RSIFY_TEST_AUDIO") else { return };
        for f in std::fs::read_dir(dir).unwrap().flatten().map(|f| f.path()).filter(|f| f.extension().is_some_and(|e| e == "mp3" || e == "flac")) {
            let o = std::process::Command::new("ffmpeg").args(["-nostats", "-i", f.to_str().unwrap(), "-map", "0:a", "-af", "ebur128", "-f", "null", "-"]).output().unwrap();
            let e = String::from_utf8_lossy(&o.stderr).to_string();
            let i: f32 = e.rsplit("I:").next().unwrap().split_whitespace().next().unwrap().parse().unwrap();
            let t = Instant::now();
            let mut s = Source::open(&f, 0.0, 0).unwrap();
            let (mut m, mut b, mut n) = (Meter::new(s.out), Vec::new(), 0);
            while s.read(&mut b) {
                n += b.len() / 2;
                m.add(&b);
                b.clear();
            }
            let took = t.elapsed();
            let got = m.loudness().unwrap() as f32;
            println!("{}: {got:.2} LUFS, ffmpeg {i}, gain {:?}, {took:?} for {} s", f.file_name().unwrap().display(), measure(&f), n / s.out as usize);
            assert!((got - i).abs() < 0.15);
        }
    }

    /// The whole engine through the real sound card, at volume 0. Run it by name with --ignored.
    #[test]
    #[ignore]
    fn engine_on_the_real_device_silently() {
        let (tx, rx) = channel();
        let p = Player::new(move |e| {
            let _ = tx.send(match e {
                Event::Started(i) => format!("started {i}"),
                Event::Ended => "ended".into(),
                Event::Failed(i, _) => format!("failed {i}"),
                Event::Ready => "ready".into(),
                Event::NoDevice => "no device".into(),
                Event::Faded => "faded".into(),
            });
        });
        p.volume(0.0);
        let wait = |secs: f64| rx.recv_timeout(Duration::from_secs_f64(secs)).unwrap_or_else(|_| "nothing".into());
        let nap = |s: f64| std::thread::sleep(Duration::from_secs_f64(s));
        let f: Vec<_> = (0..3).map(|i| wav(&format!("dev-{i}.wav"), 44100, &noise(i + 1, 4.0, 44100, 0.1))).collect();
        let next = |i: usize, together| Cmd::Next(Some(Next { id: i as i64, path: f[i].clone(), gain: None, together }));
        let play = |i: usize, at| Cmd::Play { id: i as i64, path: f[i].clone(), at, paused: false, gain: Some(-3.0) };
        // Rolls on gapless, also into the same song again.
        p.send(play(0, 2.0));
        p.send(next(0, false));
        let t = Instant::now();
        assert_eq!(wait(4.0), "started 0");
        println!("rolled after {:?} (wanted 2 s)", t.elapsed());
        // The same record: no crossfade although one is set.
        p.send(Cmd::Crossfade(1.5));
        p.send(next(1, true));
        let t = Instant::now();
        assert_eq!(wait(5.0), "started 1");
        println!("same record, joined after {:?} (wanted 4 s)", t.elapsed());
        p.send(next(2, false));
        let t = Instant::now();
        assert_eq!(wait(4.0), "started 2");
        println!("crossfade began after {:?} (wanted 2.5 s), clock {:?}", t.elapsed(), p.position());
        // Seeking back while the next song is in the ring but not heard yet keeps it next.
        p.send(Cmd::Crossfade(0.0));
        p.send(next(1, false));
        nap(3.75);
        assert_eq!(p.position().unwrap().0, 2);
        p.send(Cmd::Seek(3.0));
        assert_eq!(wait(2.0), "started 1");
        // Speed: two seconds of song in one.
        p.send(Cmd::Speed(2.0));
        p.send(play(0, 0.0));
        nap(0.3);
        let a = p.position().unwrap().1;
        nap(1.0);
        let b = p.position().unwrap().1;
        println!("2x: clock moved {:.2} s in 1 s", b - a);
        assert!((b - a - 2.0).abs() < 0.15);
        p.send(Cmd::Speed(1.0));
        // Stop after this one, asked for when the next is already in the ring.
        p.send(play(0, 2.0));
        p.send(next(1, false));
        nap(1.8);
        p.send(Cmd::StopAfter(true));
        assert_eq!(wait(2.0), "ended");
        assert_eq!(p.position().unwrap().0, 0);
        p.send(Cmd::Next(None));
        // Fade out.
        p.send(play(1, 0.0));
        nap(0.3);
        p.send(Cmd::FadeOut(1.0));
        let t = Instant::now();
        assert_eq!(wait(2.0), "faded");
        println!("faded after {:?}", t.elapsed());
        let a = p.position();
        nap(0.3);
        assert_eq!(a, p.position());
        p.send(Cmd::Pause(false));
        nap(0.5);
        assert!(p.position().unwrap().1 > a.unwrap().1 + 0.3);
        // Devices: every one by name, one that is not there, and back.
        let t = Instant::now();
        let all = outputs();
        println!("{} devices listed in {:?}", all.len(), t.elapsed());
        for name in all.into_iter().map(Some).chain([Some("No such thing".into()), None]) {
            p.send(play(1, 0.0));
            p.send(Cmd::Device(name.clone()));
            nap(1.2);
            let at = p.position().unwrap().1;
            println!("{name:?}: clock at {at:.2} after 1.2 s");
            assert!(at > 0.3);
        }
        p.send(Cmd::Pause(true));
        assert_eq!(wait(0.3), "nothing");
    }

    /// Crossfades from a file into a video and back, silently. Needs RSIFY_TEST_YOUTUBE.
    #[test]
    #[ignore]
    fn web_songs_are_blended_in() {
        let Ok(id) = std::env::var("RSIFY_TEST_YOUTUBE") else { return };
        let secs = youtube::about(&id).unwrap().secs;
        let (tx, rx) = channel();
        let p = Player::new(move |e| {
            let _ = tx.send(match e {
                Event::Started(i) => i,
                Event::Ready => -1,
                _ => -2,
            });
        });
        p.volume(0.0);
        let (file, web) = (wav("web.wav", 48000, &noise(3, 9.0, 48000, 0.1)), PathBuf::from(format!("youtube:{id}")));
        assert!(youtube::of(&web).is_some());
        p.send(Cmd::Crossfade(3.0));
        p.send(Cmd::Play { id: 1, path: file.clone(), at: 0.0, paused: false, gain: None });
        p.send(Cmd::Next(Some(Next { id: 2, path: web.clone(), gain: None, together: false })));
        let t = Instant::now();
        assert_eq!(rx.recv_timeout(Duration::from_secs(15)), Ok(2));
        println!("into the video after {:?} (wanted 6 s)", t.elapsed());
        p.send(Cmd::Play { id: 2, path: web, at: secs - 9.0, paused: false, gain: None });
        p.send(Cmd::Next(Some(Next { id: 1, path: file, gain: None, together: false })));
        assert_eq!(rx.recv_timeout(Duration::from_secs(15)), Ok(-1));
        let t = Instant::now();
        assert_eq!(rx.recv_timeout(Duration::from_secs(15)), Ok(1));
        println!("out of it after {:?} (wanted about 6 s)", t.elapsed());
    }

    /// Processor time from file to finished samples, on one thread. Run by name with --ignored.
    #[test]
    #[ignore]
    fn cost() {
        let w = wav("cost.wav", 44100, &noise(5, 120.0, 44100, 0.3));
        let (mp3, flac) = (w.with_extension("mp3"), w.with_extension("flac"));
        ffmpeg(&["-i", w.to_str().unwrap(), "-b:a", "256k", mp3.to_str().unwrap()]);
        ffmpeg(&["-i", w.to_str().unwrap(), flac.to_str().unwrap()]);
        for f in [mp3, flac] {
            let run = |what: &str, speed: f64, skip: bool, eq: bool, fade: f64, gain: Option<f32>| {
                let (mut took, mut heard) = (Duration::ZERO, 0);
                for _ in 0..3 {
                    let t = Instant::now();
                    let (s, _) = deck(&[f.clone(), f.clone()], 48000, fade, |d, _| {
                        (d.speed, d.skip) = (speed, skip);
                        if let Some(c) = &mut d.cur {
                            c.level = Level::new(gain);
                        }
                    });
                    took += t.elapsed();
                    let shared = Arc::new(Shared::default());
                    shared.open.store(true, Relaxed);
                    shared.volume.store(0.5f32.to_bits(), Relaxed);
                    shared.eq.set(eq, [3.0, 2.0, 1.0, -1.0, -2.0, 1.0, 2.0, 3.0, 4.0, 5.0]);
                    let inbox = Arc::new(Mutex::new(None));
                    let mut v = Voice::new(inbox.clone(), shared, 48000);
                    let mut b = [0f32; 960];
                    for part in s.chunks(48000) {
                        let (mut tx, ring) = rtrb::RingBuffer::new(48000);
                        part.iter().for_each(|x| tx.push(*x).unwrap());
                        *inbox.lock().unwrap() = Some(Run { ring, played: Default::default() });
                        let t = Instant::now();
                        (0..50).for_each(|_| v.speak(&mut b, 2));
                        took += t.elapsed();
                    }
                    heard += s.len() / 2;
                }
                let per = took.as_secs_f64() / (heard as f64 / 48000.0) * 100.0;
                println!("{}: {what}: {per:.3}% of one core", f.extension().unwrap().display());
            };
            run("everything off", 1.0, false, false, 0.0, None);
            run("equalizer, ten bands", 1.0, false, true, 0.0, None);
            run("song gain", 1.0, false, false, 0.0, Some(-3.0));
            run("crossfade 12 s", 1.0, false, false, 12.0, None);
            run("trimming pauses", 1.0, true, false, 0.0, None);
            run("speed 1.5", 1.5, false, false, 0.0, None);
            run("speed 3", 3.0, false, false, 0.0, None);
            run("all of it at 1.5x", 1.5, true, true, 12.0, Some(-3.0));
        }
    }

    /// Needs the internet: set RSIFY_TEST_YOUTUBE to a video id.
    #[test]
    fn youtube_plays_and_jumps() {
        let Ok(id) = std::env::var("RSIFY_TEST_YOUTUBE") else { return };
        let all = youtube::about(&id).unwrap().secs;
        for at in [0.0, all / 2.0, all - 20.0] {
            let t = std::time::Instant::now();
            let mut s = Source::web(&id, at, 48000, Stop::default()).unwrap();
            let (mut n, mut loud, mut buf) = (0, 0f32, Vec::new());
            while n < 48000 * 150 && s.read(&mut buf) {
                if n == 0 {
                    println!("{at:.0} s: first sound after {:?}, {:?} s to go", t.elapsed(), s.left().map(|l| l / 48000.0));
                }
                n += buf.len() / 2;
                loud = buf.iter().fold(loud, |l, v| l.max(v.abs()));
                buf.clear();
            }
            let secs = n as f64 / 48000.0;
            println!("  {secs:.2} s of sound in {:?}, peak {loud:.2}", t.elapsed());
            assert_eq!(s.web.unwrap()(), None);
            assert!(loud > 0.01);
            assert!((secs - (all - at).min(150.0)).abs() < 1.5, "{secs}");
        }
    }

    /// Reads a whole real file and one from the middle: the lengths must agree.
    /// Point RSIFY_TEST_AUDIO at a folder of songs to run it.
    #[test]
    fn real_files_decode_and_seek() {
        let Some(dir) = std::env::var_os("RSIFY_TEST_AUDIO") else { return };
        let mut tried = 0;
        for f in std::fs::read_dir(dir).unwrap().flatten().map(|f| f.path()) {
            if !["flac", "mp3", "m4a", "ogg", "wav"].contains(&f.extension().and_then(|e| e.to_str()).unwrap_or("")) {
                continue;
            }
            let length = |at: f64| {
                let mut s = Source::open(&f, at, 48000).unwrap();
                let (mut n, mut buf) = (0, Vec::new());
                while s.read(&mut buf) {
                    n += buf.len() / 2;
                    buf.clear();
                }
                n as f64 / 48000.0
            };
            let (all, rest) = (length(0.0), length(10.0));
            assert!((all - rest - 10.0).abs() < 0.08, "{}: {all} whole, {rest} from ten seconds", f.display());
            tried += 1;
        }
        assert!(tried > 0);
    }
}
