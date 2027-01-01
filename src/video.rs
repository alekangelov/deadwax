//! Shows the picture of a video file, in step with the sound. Windows does the decoding, on the
//! graphics card where it can. A picture then stays there all the way to the screen; without a
//! usable card, or in light mode, it is brought to ordinary memory at the size it is shown.
#![allow(non_upper_case_globals)] // Windows' own names.
use slint::{BorrowedOpenGLTextureBuilder, BorrowedOpenGLTextureOrigin, ComponentHandle, GraphicsAPI, Image, RenderingState, Rgba8Pixel, SharedPixelBuffer};
use std::{
    cell::RefCell,
    ffi::{CStr, c_void},
    mem::ManuallyDrop,
    num::NonZeroU32,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, E_FAIL, HANDLE, HMODULE, RECT},
        Graphics::{
            Direct3D::*,
            Direct3D11::*,
            Dxgi::Common::*,
            Gdi::HDC,
            OpenGL::{HGLRC, wglGetCurrentContext, wglGetCurrentDC, wglMakeCurrent},
        },
        Media::MediaFoundation::*,
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, StructuredStorage::PROPVARIANT},
            Threading::*,
        },
    },
    core::{GUID, HSTRING, Interface, Result},
};

const PICTURE: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const SOUND: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const WHOLE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;

/// What a file holds.
#[derive(Clone, Debug)]
pub struct Info {
    /// There is a picture, and Windows can show it here.
    pub video: bool,
    /// There is sound, and Windows can play it here.
    pub sound: bool,
    /// Size as it should be shown: upright, square pixels.
    pub width: u32,
    pub height: u32,
    /// 0 when the file doesn't say.
    pub fps: f32,
    pub secs: f64,
    /// Empty without a picture. Also given for one that can't be shown.
    pub codec: String,
    pub sound_codec: String,
}

/// Reads the headers only. None when Windows can't make sense of the file at all.
pub fn probe(path: &Path) -> Option<Info> {
    let _mf = Mf::start().ok()?;
    let r = reader(path, None, false).ok()?;
    let mut i = Info { video: false, sound: false, width: 0, height: 0, fps: 0.0, secs: length(&r), codec: String::new(), sound_codec: String::new() };
    unsafe {
        if let Ok(t) = r.GetNativeMediaType(PICTURE, 0) {
            (i.width, i.height) = Shape::of(&t).upright();
            let f = t.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
            i.fps = if f as u32 > 0 { (f >> 32) as f32 / f as u32 as f32 } else { 0.0 };
            if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("mkv") || e.eq_ignore_ascii_case("webm")) {
                // Windows gets this wrong for these, often by half.
                i.fps = counted(&r).unwrap_or(i.fps);
            }
            i.codec = codec(&t);
            i.video = i.width > 0 && RAW.iter().any(|f| ask(&r, PICTURE, &MFMediaType_Video, f, None).is_ok());
        }
        if let Ok(t) = r.GetNativeMediaType(SOUND, 0) {
            i.sound_codec = codec(&t);
            i.sound = ask(&r, SOUND, &MFMediaType_Audio, &MFAudioFormat_Float, None).is_ok();
        }
    }
    (!i.codec.is_empty() || !i.sound_codec.is_empty()).then_some(i)
}

/// Pictures a second, from the times of the first few.
fn counted(r: &IMFSourceReader) -> Option<f32> {
    let mut times = vec![];
    unsafe {
        r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false).ok()?;
        r.SetStreamSelection(PICTURE, true).ok()?;
        while times.len() < 25 {
            let (mut flags, mut at, mut sample) = (0, 0, None);
            r.ReadSample(PICTURE, 0, None, Some(&mut flags), Some(&mut at), Some(&mut sample)).ok()?;
            if sample.is_some() {
                times.push(at);
            } else if flags != 0 {
                break;
            }
        }
        r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, true).ok()?;
    }
    times.sort();
    // The last few may still lack one that comes later in the file.
    let n = times.len().checked_sub(5).filter(|n| *n > 1)?;
    let long = (times[n] - times[0]) as f32 / n as f32 / 1e7;
    let fps = 1.0 / long;
    // Times are in whole milliseconds, so settle for the usual rates when close.
    [23.976, 24.0, 25.0, 29.97, 30.0, 50.0, 59.94, 60.0].into_iter().find(|u| (fps / u - 1.0).abs() < 0.0008).or(Some(fps))
}

/// The picture at `at` seconds, no wider than `max` pixels. Takes up to a second or two, so not
/// for the interface's thread.
pub fn still(path: &Path, at: f64, max: u32) -> Option<image::RgbImage> {
    let _mf = Mf::start().ok()?;
    let mut d = Decoder::open(path, (max, u32::MAX), Way::Plain).ok()?;
    d.seek(at).ok()?;
    let begun = Instant::now();
    let mut best = None;
    while let Ok(Some(f)) = d.next() {
        let enough = f.at + f.long > at || begun.elapsed() > Duration::from_millis(1500);
        best = Some(f);
        if enough {
            break;
        }
    }
    let Ready::Cpu(px) = d.prepare(&best?).ok()?? else { return None };
    let rgb = px.as_bytes().chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    image::RgbImage::from_raw(px.width(), px.height(), rgb)
}

/// How pictures travel to the screen.
#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(u32)]
pub enum Way {
    /// Never leave the graphics card.
    Shared,
    /// Decoded and scaled on the graphics card, then copied to ordinary memory.
    Copied,
    /// The processor does everything.
    Plain,
}

/// What went on since the video was opened.
#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    pub shown: u32,
    /// Never shown, because their time had passed before they were ready.
    pub dropped: u32,
    /// Handed over more than 10 ms after their time.
    pub late: u32,
    /// Replaced before the window came to pick them up.
    pub missed: u32,
    pub seeks: u32,
}

struct Orders {
    size: (u32, u32),
    way: Way,
    paused: bool,
    hidden: bool,
    closed: bool,
    seek: Option<f64>,
    /// Hand over the current picture once more.
    again: bool,
}

struct Shared {
    orders: Mutex<Orders>,
    wake: Handle,
    /// The newest picture, until the window takes it.
    mail: Mutex<Option<Ready>>,
    stats: Mutex<Stats>,
}

/// An open video. Dropping it closes the file and frees everything.
pub struct Video(Arc<Shared>);

impl Video {
    /// Shows `path` through the window given to [`attach`]; call on the interface's thread.
    /// `size` is the space on screen in real pixels: the picture is fitted inside it, and never
    /// made larger than it is. `clock` gives the seconds now being heard, or None while that isn't
    /// known. `failed` is called on another thread, once, if the picture can't be shown.
    pub fn open(path: &Path, size: (u32, u32), paused: bool, clock: impl Fn() -> Option<f64> + Send + 'static, failed: impl FnOnce() + Send + 'static) -> Option<Video> {
        let way = SCREEN.with_borrow(|s| s.as_ref().map(|s| s.way))?;
        let shared = Arc::new(Shared {
            orders: Mutex::new(Orders { size, way, paused, hidden: false, closed: false, seek: None, again: false }),
            wake: Handle(unsafe { CreateEventW(None, false, false, None) }.ok()?),
            mail: Mutex::new(None),
            stats: Default::default(),
        });
        let w = Worker::new(shared.clone(), path.to_path_buf(), Box::new(clock))?;
        clear();
        SCREEN.with_borrow_mut(|s| s.as_mut().unwrap().from = Some(shared.clone()));
        std::thread::Builder::new().name("video".into()).spawn(move || w.run(failed)).ok()?;
        Some(Video(shared))
    }
    /// Nothing at all is done while paused, except to find the right picture after a `seek`.
    pub fn pause(&self, on: bool) {
        self.order(|o| o.paused = on);
    }
    /// The listener jumped. While playing the clock is enough, but this gets there sooner; while
    /// paused it is the only way.
    pub fn seek(&self, to: f64) {
        self.order(|o| o.seek = Some(to));
    }
    /// The space on screen changed.
    pub fn resize(&self, size: (u32, u32)) {
        self.order(|o| {
            o.again |= o.size != size;
            o.size = size;
        });
    }
    /// Hidden is closed in all but name: no decoding, no open file, no pictures in memory.
    pub fn hide(&self, on: bool) {
        self.order(|o| o.hidden = on);
        if on {
            self.gone();
        }
    }
    pub fn stats(&self) -> Stats {
        *self.0.stats.lock().unwrap()
    }
    pub fn way(&self) -> Way {
        self.0.orders.lock().unwrap().way
    }
    fn order(&self, f: impl FnOnce(&mut Orders)) {
        f(&mut self.0.orders.lock().unwrap());
        self.0.wake.set();
    }
    fn gone(&self) {
        drop(self.0.mail.lock().unwrap().take());
        if showing(&self.0) {
            clear();
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.order(|o| o.closed = true);
        self.gone();
        if showing(&self.0) {
            SCREEN.with_borrow_mut(|s| s.as_mut().unwrap().from = None);
        }
    }
}

// ---- The window's side ----

struct Screen {
    show: Rc<dyn Fn(Image)>,
    redraw: Box<dyn Fn()>,
    way: Way,
    from: Option<Arc<Shared>>,
    gl: Option<Gl>,
    link: Option<Link>,
}

thread_local! {
    static SCREEN: RefCell<Option<Screen>> = const { RefCell::new(None) };
}

/// Says where pictures go. Call once, on the interface's thread, before opening a video. `show`
/// gets each new picture, and an empty one when there is nothing to show. `way` is the best to
/// use; where the computer can't do that, the next one down is taken.
/// This takes the window's rendering notifier, of which there is only one.
pub fn attach<C: ComponentHandle + 'static>(app: &C, mut way: Way, show: impl Fn(&C, Image) + 'static) {
    if way == Way::Shared && app.window().set_rendering_notifier(on_draw).is_err() {
        way = Way::Copied;
    }
    let (a, b) = (app.as_weak(), app.as_weak());
    let show = Rc::new(move |i| {
        if let Some(app) = a.upgrade() {
            show(&app, i);
        }
    });
    let redraw = Box::new(move || {
        if let Some(app) = b.upgrade() {
            app.window().request_redraw();
        }
    });
    SCREEN.set(Some(Screen { show, redraw, way, from: None, gl: None, link: None }));
}

fn showing(s: &Arc<Shared>) -> bool {
    SCREEN.with_borrow(|x| x.as_ref().and_then(|x| x.from.as_ref()).is_some_and(|f| Arc::ptr_eq(f, s)))
}

/// Takes the picture off the screen and lets go of what it was made of.
fn clear() {
    let Some(show) = SCREEN.with_borrow(|s| s.as_ref().map(|s| s.show.clone())) else { return };
    show(Image::default());
    let link = SCREEN.with_borrow_mut(|s| s.as_mut().and_then(|s| s.link.take()));
    drop(link);
}

/// Picks up a new picture from the decoder.
fn collect(from: &Arc<Shared>) {
    if !showing(from) || from.orders.lock().unwrap().hidden {
        drop(from.mail.lock().unwrap().take());
        return;
    }
    let got = SCREEN.with_borrow_mut(|s| {
        let s = s.as_mut()?;
        if s.gl.is_none() && matches!(*from.mail.lock().unwrap(), Some(Ready::Gpu(_))) {
            // The window hasn't been drawn yet; `on_draw` comes back here when it has.
            (s.redraw)();
            return None;
        }
        let ready = from.mail.lock().unwrap().take()?;
        let image = match ready {
            Ready::Cpu(px) => Image::from_rgba8_premultiplied(px),
            Ready::Gpu(t) => match s.link(t) {
                Some(i) => i,
                None => {
                    // This driver can't share pictures with the window, so copy them from now on.
                    s.link = None;
                    s.way = Way::Copied;
                    let mut o = from.orders.lock().unwrap();
                    (o.way, o.again) = (Way::Copied, true);
                    from.wake.set();
                    return None;
                }
            },
            Ready::Staged(_) => return None,
        };
        Some((s.show.clone(), image))
    });
    if let Some((show, image)) = got {
        show(image);
    }
}

fn on_draw(state: RenderingState, api: &GraphicsAPI) {
    SCREEN.with(|s| {
        let Ok(mut s) = s.try_borrow_mut() else { return };
        let Some(s) = s.as_mut() else { return };
        match state {
            RenderingState::RenderingSetup | RenderingState::BeforeRendering => {
                if s.gl.is_none() {
                    s.gl = Gl::load(api);
                    if let Some(from) = s.from.clone() {
                        let _ = slint::invoke_from_event_loop(move || collect(&from));
                    }
                }
                if let Some(l) = &mut s.link {
                    l.lock(true);
                }
            }
            RenderingState::AfterRendering => {
                if let Some(l) = &mut s.link {
                    l.lock(false);
                }
            }
            RenderingState::RenderingTeardown => {
                s.link = None;
                s.gl = None;
            }
            _ => {}
        }
    });
}

impl Screen {
    fn link(&mut self, t: Lent) -> Option<Image> {
        if self.link.as_ref().is_none_or(|l| l.device != t.0.device) {
            self.link = None;
            self.link = Some(Link::new(self.gl?, t.0.device.clone())?);
        }
        self.link.as_mut()?.show(t)
    }
}

/// The window's own drawing context, and the calls that let it use pictures from the decoder.
/// (WGL_NV_DX_interop: despite the name, AMD and Intel have it too.)
#[derive(Clone, Copy)]
struct Gl {
    dc: HDC,
    rc: HGLRC,
    open: extern "system" fn(*mut c_void) -> HANDLE,
    close: extern "system" fn(HANDLE) -> i32,
    register: extern "system" fn(HANDLE, *mut c_void, u32, u32, u32) -> HANDLE,
    unregister: extern "system" fn(HANDLE, HANDLE) -> i32,
    lock: extern "system" fn(HANDLE, i32, *const HANDLE) -> i32,
    unlock: extern "system" fn(HANDLE, i32, *const HANDLE) -> i32,
    make: extern "system" fn(i32, *mut u32),
    delete: extern "system" fn(i32, *const u32),
    /// Every call is there.
    able: bool,
}

impl Gl {
    fn load(api: &GraphicsAPI) -> Option<Gl> {
        let GraphicsAPI::NativeOpenGL { get_proc_address } = api else { return None };
        extern "system" fn none() {}
        let mut able = true;
        let mut get = |n: &CStr| {
            let p = get_proc_address(n);
            able &= !p.is_null();
            if p.is_null() { none as *const c_void } else { p }
        };
        // Safety: these are the documented signatures, and nothing is called unless all are there.
        unsafe {
            use std::mem::transmute as t;
            let mut g = Gl {
                dc: wglGetCurrentDC(),
                rc: wglGetCurrentContext(),
                open: t(get(c"wglDXOpenDeviceNV")),
                close: t(get(c"wglDXCloseDeviceNV")),
                register: t(get(c"wglDXRegisterObjectNV")),
                unregister: t(get(c"wglDXUnregisterObjectNV")),
                lock: t(get(c"wglDXLockObjectsNV")),
                unlock: t(get(c"wglDXUnlockObjectsNV")),
                make: t(get(c"glGenTextures")),
                delete: t(get(c"glDeleteTextures")),
                able: false,
            };
            g.able = able && !g.rc.is_invalid();
            Some(g)
        }
    }
    /// Runs `f` with the window's context in use, as every call needs.
    fn with<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        unsafe {
            let old = (wglGetCurrentDC(), wglGetCurrentContext());
            if old.1 == self.rc {
                return Some(f());
            }
            wglMakeCurrent(self.dc, self.rc).ok()?;
            let r = f();
            let _ = wglMakeCurrent(old.0, old.1);
            Some(r)
        }
    }
}

/// The decoder's device as the window sees it, with its few textures.
struct Link {
    gl: Gl,
    device: ID3D11Device,
    handle: HANDLE,
    known: Vec<(Arc<Texture>, u32, HANDLE)>,
    /// The one on screen.
    now: Option<Lent>,
    locked: Option<HANDLE>,
}

impl Link {
    fn new(gl: Gl, device: ID3D11Device) -> Option<Link> {
        if !gl.able {
            return None;
        }
        let handle = gl.with(|| (gl.open)(device.as_raw()))?;
        (!handle.0.is_null()).then_some(Link { gl, device, handle, known: vec![], now: None, locked: None })
    }
    fn show(&mut self, t: Lent) -> Option<Image> {
        // Those of an earlier size are of no more use.
        let old: Vec<_> = self.known.extract_if(.., |k| k.0.size != t.0.size).collect();
        self.forget(&old);
        let name = match self.known.iter().find(|k| Arc::ptr_eq(&k.0, &t.0)) {
            Some(k) => k.1,
            None => {
                let (name, h) = self.gl.with(|| {
                    let mut name = 0;
                    (self.gl.make)(1, &mut name);
                    (name, (self.gl.register)(self.handle, t.0.texture.as_raw(), name, 0x0DE1, 0))
                })?;
                if h.0.is_null() {
                    self.gl.with(|| (self.gl.delete)(1, &name));
                    return None;
                }
                self.known.push((t.0.clone(), name, h));
                name
            }
        };
        let size = t.0.size.into();
        self.now = Some(t);
        // Safety: the texture stays in `known` until this picture is off the screen.
        let b = unsafe { BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(NonZeroU32::new(name)?, size) };
        Some(b.origin(BorrowedOpenGLTextureOrigin::TopLeft).build())
    }
    /// The window may only read the picture between these two.
    fn lock(&mut self, on: bool) {
        if on && self.locked.is_none() {
            let Some(k) = self.now.as_ref().and_then(|n| self.known.iter().find(|k| Arc::ptr_eq(&k.0, &n.0))) else { return };
            if (self.gl.lock)(self.handle, 1, &k.2) != 0 {
                self.locked = Some(k.2);
            }
        } else if !on && let Some(h) = self.locked.take() {
            (self.gl.unlock)(self.handle, 1, &h);
        }
    }
    fn forget(&self, old: &[(Arc<Texture>, u32, HANDLE)]) {
        if !old.is_empty() {
            self.gl.with(|| {
                for (_, name, h) in old {
                    (self.gl.unregister)(self.handle, *h);
                    (self.gl.delete)(1, name);
                }
            });
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let gl = self.gl;
        gl.with(|| {
            self.lock(false);
            self.forget(&self.known);
            (gl.close)(self.handle);
        });
    }
}

// ---- The decoder's thread ----

/// Turns the slightly jumpy position of the sound into a smooth one.
struct Beat {
    ask: Box<dyn Fn() -> Option<f64> + Send>,
    raw: f64,
    moved: Instant,
    base: f64,
    at: Instant,
}

impl Beat {
    /// Seconds now heard, and whether that is a jump from where it was heading.
    fn now(&mut self) -> Option<(f64, bool)> {
        let raw = (self.ask)()?;
        let t = Instant::now();
        let old = self.base + (t - self.at).as_secs_f64();
        if raw != self.raw {
            (self.raw, self.moved) = (raw, t);
        }
        let stuck = t - self.moved > Duration::from_millis(120);
        let off = raw - old;
        let far = !stuck && off.abs() > 0.12;
        self.base = if stuck || far { raw } else { old + off * 0.04 };
        self.at = t;
        Some((self.base, far && !(-0.3..0.5).contains(&off)))
    }
}

struct Worker {
    shared: Arc<Shared>,
    path: PathBuf,
    beat: Beat,
    timer: Handle,
    /// Where the sound last was.
    place: Option<f64>,
}

/// Why showing stopped.
enum Halt {
    Closed,
    Hidden,
    Broken,
}

impl Worker {
    fn new(shared: Arc<Shared>, path: PathBuf, ask: Box<dyn Fn() -> Option<f64> + Send>) -> Option<Worker> {
        // The ordinary timer is only good to 16 ms, a whole picture at 60 a second.
        let timer = unsafe {
            CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)
                .or_else(|_| CreateWaitableTimerExW(None, None, 0, TIMER_ALL_ACCESS.0))
        };
        let t = Instant::now();
        let beat = Beat { ask, raw: -1.0, moved: t, base: -1.0, at: t };
        Some(Worker { shared, path, beat, timer: Handle(timer.ok()?), place: None })
    }

    fn run(mut self, failed: impl FnOnce()) {
        let (mut bad, mut failed) = (0, Some(failed));
        loop {
            let (closed, hidden) = {
                let o = self.shared.orders.lock().unwrap();
                (o.closed, o.hidden)
            };
            if closed {
                return;
            }
            if hidden || failed.is_none() {
                self.wait(None);
                continue;
            }
            let before = self.stats(|s| s.shown);
            match self.show() {
                Ok(Halt::Closed) => return,
                Ok(Halt::Hidden) => bad = 0,
                // A damaged stretch, or the graphics driver restarted: it may be fine a bit later.
                Ok(Halt::Broken) | Err(_) => {
                    bad = if self.stats(|s| s.shown) > before + 5 { 1 } else { bad + 1 };
                    match bad {
                        4.. => failed.take().unwrap()(),
                        3 => self.shared.orders.lock().unwrap().way = Way::Plain,
                        _ => self.wait(Some(Duration::from_millis(250))),
                    }
                }
            }
        }
    }

    /// Opens the file and shows it until told otherwise. All it opened is gone when it returns.
    fn show(&mut self) -> Result<Halt> {
        let _mf = Mf::start()?;
        let (mut size, way) = {
            let o = self.shared.orders.lock().unwrap();
            (o.size, o.way)
        };
        let mut d = Decoder::open(&self.path, size, way)?;
        if d.way != way {
            self.shared.orders.lock().unwrap().way = d.way;
        }
        // The picture on screen, the one after it, and that one made ready ahead of time.
        let mut shown: Option<Frame> = None;
        let mut next: Option<Frame> = None;
        let mut ready: Option<Ready> = None;
        // The latest one that came too late, in case nothing better follows.
        let mut spare: Option<Frame> = None;
        let mut ended = false;
        let mut jump = true;
        // A jump that the sound hasn't made yet.
        let mut aim: Option<(f64, Instant)> = None;
        let (mut sought, mut last) = (Instant::now(), Instant::now());
        loop {
            let (paused, again) = {
                let mut o = self.shared.orders.lock().unwrap();
                if o.closed || o.hidden {
                    return Ok(if o.closed { Halt::Closed } else { Halt::Hidden });
                }
                if let Some(to) = o.seek.take() {
                    aim = Some((to, Instant::now()));
                    jump = true;
                }
                if o.size != size || o.way != d.way {
                    size = o.size;
                    ready = None;
                    // The processor's pictures come out of the decoder at their final size.
                    jump |= d.change(size, o.way)?;
                }
                (o.paused, std::mem::take(&mut o.again))
            };
            if again && !jump && let Some(f) = &shown {
                if let Some(r) = d.prepare(f)? {
                    self.hand(d.finish(r)?);
                }
            }

            let heard = self.beat.now();
            if let (Some((to, since)), Some((h, far)), false) = (aim, heard, paused) {
                let there = (h - to).abs() < 0.4;
                if there || far || since.elapsed() > Duration::from_secs(3) {
                    aim = None;
                    jump |= !there;
                }
            }
            let now = match (aim, heard) {
                (Some((to, _)), _) => to,
                (None, Some((h, far))) => {
                    jump |= far && !paused;
                    h
                }
                (None, None) if paused && self.place.is_some() => self.place.unwrap(),
                (None, None) => {
                    self.wait((!paused).then_some(Duration::from_millis(50)));
                    continue;
                }
            };
            self.place = Some(now);
            jump |= !paused && shown.as_ref().is_some_and(|s| now < s.at - 0.15);
            // Hopelessly behind: skip ahead, but not so often that nothing is ever seen.
            jump |= next.as_ref().or(spare.as_ref()).is_some_and(|n| now > n.at + 3.0) && sought.elapsed() > Duration::from_secs(8);
            if jump {
                (shown, next, ready, spare, ended, jump) = (None, None, None, None, false, false);
                d.seek(now)?;
                sought = Instant::now();
                self.stats(|s| s.seeks += 1);
            }
            if paused && shown.is_some() {
                self.wait(None);
                continue;
            }

            if next.is_none() && !ended {
                match d.next()? {
                    Some(f) => {
                        // Too late, unless there has been nothing new for a while.
                        let slow = !paused && sought.elapsed() > Duration::from_secs(2) && last.elapsed() > Duration::from_millis(250);
                        if f.at + f.long <= now && !slow {
                            self.stats(|s| s.dropped += shown.is_some() as u32);
                            spare = Some(f);
                            continue;
                        }
                        next = Some(f);
                    }
                    None => {
                        ended = true;
                        next = spare.take().filter(|_| shown.is_none());
                    }
                }
                spare = None;
            }
            let Some(f) = &next else {
                // Past the end: only a jump back or an order matters now.
                self.wait((!paused).then_some(Duration::from_millis(200)));
                continue;
            };
            if ready.is_none() {
                ready = d.prepare(f)?;
                if ready.is_none() {
                    // The window still has every texture: give it a moment.
                    self.wait(Some(Duration::from_millis(3)));
                    continue;
                }
            }
            let held = paused || aim.is_some();
            let mut now = now;
            if !held && let Some((h, far)) = self.beat.now() {
                now = h;
                jump |= far;
            }
            let left = f.at - now;
            // The first picture after a jump has nothing to wait for while the sound stands still.
            if left > 0.001 && !(held && shown.is_none()) {
                self.wait(Some(Duration::from_secs_f64(left.min(0.1))));
                continue;
            }
            if held && shown.is_some() {
                self.wait(Some(Duration::from_millis(10)));
                continue;
            }
            self.hand(d.finish(ready.take().unwrap())?);
            last = Instant::now();
            self.stats(|s| {
                s.shown += 1;
                s.late += (left < -0.010 && shown.is_some()) as u32;
            });
            shown = next.take();
        }
    }

    /// Leaves a picture for the window and tells it so.
    fn hand(&self, r: Ready) {
        let old = self.shared.mail.lock().unwrap().replace(r);
        if old.is_some() {
            // It has been told already, and hasn't come yet.
            return self.stats(|s| s.missed += 1);
        }
        let s = self.shared.clone();
        let _ = slint::invoke_from_event_loop(move || collect(&s));
    }

    fn stats<R>(&self, f: impl FnOnce(&mut Stats) -> R) -> R {
        f(&mut self.shared.stats.lock().unwrap())
    }

    /// Sleeps for `time`, or for good, but wakes at once for an order.
    fn wait(&self, time: Option<Duration>) {
        unsafe {
            let Some(t) = time else {
                WaitForSingleObject(self.shared.wake.0, INFINITE);
                return;
            };
            let due = -(t.as_nanos() as i64 / 100).max(1);
            if SetWaitableTimer(self.timer.0, &due, 0, None, None, false).is_ok() {
                WaitForMultipleObjects(&[self.shared.wake.0, self.timer.0], false, INFINITE);
            } else {
                WaitForSingleObject(self.shared.wake.0, t.as_millis() as u32 + 1);
            }
        }
    }
}

/// A decoded picture, still as it came from the decoder.
struct Frame {
    sample: IMFSample,
    at: f64,
    long: f64,
}

/// A picture in the right size and colours.
enum Ready {
    Gpu(Lent),
    /// On its way from the graphics card.
    Staged((u32, u32)),
    Cpu(SharedPixelBuffer<Rgba8Pixel>),
}

/// One of the few textures that go round between the decoder and the window.
struct Texture {
    texture: ID3D11Texture2D,
    device: ID3D11Device,
    size: (u32, u32),
    busy: AtomicBool,
}

/// Keeps a texture from being painted over while someone needs it.
struct Lent(Arc<Texture>);

impl Drop for Lent {
    fn drop(&mut self) {
        self.0.busy.store(false, Relaxed);
    }
}

/// What the graphics card needs to turn decoded pictures into ones for the screen.
struct Card {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    video: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    manager: IMFDXGIDeviceManager,
    /// Made for one size going in and one coming out.
    scaler: Option<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)>,
    format: DXGI_FORMAT,
    /// Where the scaled picture is made. It is copied on from here, to `staging` or to one of the
    /// `pool`: the window misses changes made to its textures by scaling, but never a plain copy.
    canvas: Option<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    pool: Vec<Arc<Texture>>,
    staging: Option<ID3D11Texture2D>,
    /// Tells when the card is done with what it was last given.
    done: ID3D11Query,
    /// For pictures that were decoded by the processor after all.
    upload: Option<ID3D11Texture2D>,
}

struct Decoder {
    reader: IMFSourceReader,
    card: Option<Card>,
    way: Way,
    space: (u32, u32),
    shape: Shape,
    /// Picture memory, used in turn.
    pixels: Vec<SharedPixelBuffer<Rgba8Pixel>>,
    turn: usize,
    long: f64,
    /// Added to the reader's times to get the real ones.
    shift: f64,
}

/// Decoded formats we can take, best first.
const RAW: [GUID; 5] = [MFVideoFormat_NV12, MFVideoFormat_P010, MFVideoFormat_YUY2, MFVideoFormat_AYUV, MFVideoFormat_RGB32];

impl Decoder {
    fn open(path: &Path, space: (u32, u32), want: Way) -> Result<Decoder> {
        if want != Way::Plain
            && let Ok(card) = Card::new()
            && let Ok(d) = Self::with(path, space, want, Some(card))
        {
            return Ok(d);
        }
        Self::with(path, space, Way::Plain, None)
    }

    fn with(path: &Path, space: (u32, u32), way: Way, card: Option<Card>) -> Result<Decoder> {
        let reader = reader(path, card.as_ref().map(|c| &c.manager), true)?;
        unsafe {
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(PICTURE, true)?;
            let native = reader.GetNativeMediaType(PICTURE, 0)?;
            let mut d = Decoder { reader, card, way, space, shape: Shape::of(&native), pixels: vec![], turn: 0, long: 0.04, shift: shifts(path).0 };
            let f = native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
            if f >> 32 > 0 && f as u32 > 0 {
                d.long = f as u32 as f64 / (f >> 32) as f64;
            }
            d.choose()?;
            Ok(d)
        }
    }

    /// Asks for pictures in a form we can use.
    fn choose(&mut self) -> Result<()> {
        if self.card.is_some() {
            RAW.iter().map(|f| ask(&self.reader, PICTURE, &MFMediaType_Video, f, None)).find(|r| r.is_ok()).unwrap_or(Err(E_FAIL.into()))?;
            self.reshape()
        } else {
            let size = self.shape.fit(self.space, false);
            ask(&self.reader, PICTURE, &MFMediaType_Video, &MFVideoFormat_RGB32, Some(size))
        }
    }

    fn reshape(&mut self) -> Result<()> {
        let was = self.shape;
        self.shape = Shape::of(&unsafe { self.reader.GetCurrentMediaType(PICTURE) }?);
        // How it is turned is only sure to be said by the file itself.
        self.shape.turn = was.turn;
        if let Some(c) = &mut self.card {
            c.scaler = None;
            c.canvas = None;
            c.staging = None;
            c.upload = None;
        }
        Ok(())
    }

    /// New space on screen, or another way there. True if the reader must start again from here.
    fn change(&mut self, space: (u32, u32), way: Way) -> Result<bool> {
        self.space = space;
        self.pixels.clear();
        if let Some(c) = &mut self.card {
            c.pool.clear();
            c.staging = None;
            c.canvas = None;
            c.scaler = None;
            self.way = way;
            return Ok(false);
        }
        self.choose()?;
        Ok(true)
    }

    fn seek(&mut self, to: f64) -> Result<()> {
        let to = PROPVARIANT::from(((to - self.shift).max(0.0) * 1e7) as i64);
        unsafe { self.reader.SetCurrentPosition(&GUID::zeroed(), &to) }
    }

    /// The next picture in the file; None at the end.
    fn next(&mut self) -> Result<Option<Frame>> {
        loop {
            let (mut flags, mut at, mut sample) = (0, 0, None);
            unsafe { self.reader.ReadSample(PICTURE, 0, None, Some(&mut flags), Some(&mut at), Some(&mut sample)) }?;
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                return Err(E_FAIL.into());
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 && self.card.is_some() {
                self.reshape()?;
            }
            if let Some(sample) = sample {
                let long = unsafe { sample.GetSampleDuration() }.map_or(0.0, |d| d as f64 / 1e7);
                return Ok(Some(Frame { sample, at: at as f64 / 1e7 + self.shift, long: if long > 0.0 { long } else { self.long } }));
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Ok(None);
            }
        }
    }

    /// Scales a picture and sees to its colours. None if there is nowhere to put it just now.
    fn prepare(&mut self, f: &Frame) -> Result<Option<Ready>> {
        let Some(c) = &mut self.card else { return self.plain(f).map(|p| Some(Ready::Cpu(p))) };
        let size = self.shape.fit(self.space, true);
        c.scale_for(&self.shape, size)?;
        if self.way == Way::Shared {
            let Some(t) = c.free(size)? else { return Ok(None) };
            c.draw(&f.sample, size, &self.shape)?;
            unsafe {
                c.ctx.CopyResource(&t.0.texture, &c.canvas.as_ref().unwrap().0);
                c.ctx.End(&c.done);
                c.ctx.Flush();
            }
            return Ok(Some(Ready::Gpu(t)));
        }
        c.draw(&f.sample, size, &self.shape)?;
        if c.staging.is_none() {
            c.staging = Some(texture(&c.device, size, c.format, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32)?);
        }
        unsafe {
            c.ctx.CopyResource(c.staging.as_ref().unwrap(), &c.canvas.as_ref().unwrap().0);
            c.ctx.Flush();
        }
        Ok(Some(Ready::Staged(size)))
    }

    /// The last step, kept for the moment the picture is due.
    fn finish(&mut self, r: Ready) -> Result<Ready> {
        if matches!(r, Ready::Gpu(_)) {
            // The window would show what was there before if it came too soon.
            let c = self.card.as_ref().unwrap();
            let begun = Instant::now();
            // S_FALSE, which counts as success, means not yet.
            let mut over = 0i32;
            while over == 0 && begun.elapsed() < Duration::from_millis(100) {
                unsafe { c.ctx.GetData(&c.done, Some(&mut over as *mut _ as *mut c_void), 4, 0) }?;
                if over == 0 {
                    std::thread::sleep(Duration::from_micros(300));
                }
            }
        }
        let Ready::Staged(size) = r else { return Ok(r) };
        let mut px = self.paper(size);
        let c = self.card.as_ref().unwrap();
        let s = c.staging.as_ref().unwrap();
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            c.ctx.Map(s, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            copy(m.pData as *const u8, m.RowPitch as isize, &mut px, c.format != DXGI_FORMAT_R8G8B8A8_UNORM);
            c.ctx.Unmap(s, 0);
        }
        Ok(Ready::Cpu(self.keep(px)))
    }

    fn plain(&mut self, f: &Frame) -> Result<SharedPixelBuffer<Rgba8Pixel>> {
        unsafe {
            let size = size_of_type(&self.reader.GetCurrentMediaType(PICTURE)?);
            let mut px = self.paper(size);
            let b = f.sample.ConvertToContiguousBuffer()?;
            if let Ok(b2) = b.cast::<IMF2DBuffer>() {
                let (mut p, mut pitch) = (std::ptr::null_mut(), 0);
                b2.Lock2D(&mut p, &mut pitch)?;
                copy(p, pitch as isize, &mut px, true);
                b2.Unlock2D()?;
            } else {
                let (mut p, mut n) = (std::ptr::null_mut(), 0);
                b.Lock(&mut p, None, Some(&mut n))?;
                let enough = n as usize >= px.as_bytes().len();
                if enough {
                    copy(p, size.0 as isize * 4, &mut px, true);
                }
                b.Unlock()?;
                if !enough {
                    return Err(E_FAIL.into());
                }
            }
            Ok(self.keep(px))
        }
    }

    /// Picture memory that by now is most likely no longer on screen. If it is, writing to it
    /// quietly makes a copy.
    fn paper(&mut self, size: (u32, u32)) -> SharedPixelBuffer<Rgba8Pixel> {
        self.turn = (self.turn + 1) % 3;
        if self.pixels.len() == 3 && self.pixels[self.turn].size() == size.into() {
            return std::mem::replace(&mut self.pixels[self.turn], SharedPixelBuffer::new(0, 0));
        }
        SharedPixelBuffer::new(size.0, size.1)
    }
    fn keep(&mut self, px: SharedPixelBuffer<Rgba8Pixel>) -> SharedPixelBuffer<Rgba8Pixel> {
        self.pixels.resize_with(3, || SharedPixelBuffer::new(0, 0));
        self.pixels[self.turn] = px.clone();
        px
    }
}

impl Card {
    fn new() -> Result<Card> {
        unsafe {
            let (mut device, mut ctx) = (None, None);
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx))?;
            let (Some(device), Some(ctx)) = (device, ctx) else { return Err(E_FAIL.into()) };
            // The decoder and the window use it from different threads.
            let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager = manager.ok_or(E_FAIL)?;
            manager.ResetDevice(&device, token)?;
            let (video, vctx) = (device.cast()?, ctx.cast()?);
            let mut done = None;
            device.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut done))?;
            Ok(Card { device, ctx, video, vctx, manager, scaler: None, format: DXGI_FORMAT_R8G8B8A8_UNORM, canvas: None, pool: vec![], staging: None, done: done.ok_or(E_FAIL)?, upload: None })
        }
    }

    fn scale_for(&mut self, s: &Shape, out: (u32, u32)) -> Result<()> {
        if self.scaler.is_some() {
            return Ok(());
        }
        unsafe {
            let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
            let e = self.video.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: s.lines,
                InputFrameRate: rate,
                InputWidth: s.coded.0,
                InputHeight: s.coded.1,
                OutputFrameRate: rate,
                OutputWidth: out.0,
                OutputHeight: out.1,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            })?;
            let takes = |f| e.CheckVideoProcessorFormat(f).is_ok_and(|n| n & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 != 0);
            self.format = if takes(DXGI_FORMAT_R8G8B8A8_UNORM) { DXGI_FORMAT_R8G8B8A8_UNORM } else { DXGI_FORMAT_B8G8R8A8_UNORM };
            let p = self.video.CreateVideoProcessor(&e, 0)?;
            let v = &self.vctx;
            v.VideoProcessorSetStreamFrameFormat(&p, 0, s.lines);
            v.VideoProcessorSetStreamAutoProcessingMode(&p, 0, false);
            v.VideoProcessorSetStreamSourceRect(&p, 0, true, Some(&s.part));
            v.VideoProcessorSetStreamDestRect(&p, 0, true, Some(&RECT { left: 0, top: 0, right: out.0 as i32, bottom: out.1 as i32 }));
            if s.turn != 0
                && let Ok(v) = v.cast::<ID3D11VideoContext>()
            {
                // The file counts anticlockwise, the card clockwise.
                v.VideoProcessorSetStreamRotation(&p, 0, true, D3D11_VIDEO_PROCESSOR_ROTATION(4 - s.turn));
            }
            if let Ok(v) = v.cast::<ID3D11VideoContext1>() {
                v.VideoProcessorSetStreamColorSpace1(&p, 0, s.colours);
                v.VideoProcessorSetOutputColorSpace1(&p, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            }
            self.scaler = Some((e, p));
        }
        Ok(())
    }

    /// A texture nobody is using, if there is one.
    fn free(&mut self, size: (u32, u32)) -> Result<Option<Lent>> {
        self.pool.retain(|t| t.size == size);
        let t = match self.pool.iter().find(|t| !t.busy.load(Relaxed)) {
            Some(t) => t.clone(),
            None if self.pool.len() >= 4 => return Ok(None),
            None => {
                let texture = texture(&self.device, size, self.format, D3D11_USAGE_DEFAULT, PAINT, 0)?;
                let t = Arc::new(Texture { texture, device: self.device.clone(), size, busy: AtomicBool::new(false) });
                self.pool.push(t.clone());
                t
            }
        };
        t.busy.store(true, Relaxed);
        Ok(Some(Lent(t)))
    }

    /// Scales onto the canvas.
    fn draw(&mut self, sample: &IMFSample, size: (u32, u32), s: &Shape) -> Result<()> {
        unsafe {
            if self.canvas.is_none() {
                let t = texture(&self.device, size, self.format, D3D11_USAGE_DEFAULT, PAINT, 0)?;
                let mut view = None;
                let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC { ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D, ..Default::default() };
                self.video.CreateVideoProcessorOutputView(&t, &self.scaler.as_ref().unwrap().0, &desc, Some(&mut view))?;
                self.canvas = Some((t, view.ok_or(E_FAIL)?));
            }
            let buf = sample.GetBufferByIndex(0)?;
            let (from, slice) = match buf.cast::<IMFDXGIBuffer>() {
                Ok(d) => {
                    let mut t: Option<ID3D11Texture2D> = None;
                    d.GetResource(&ID3D11Texture2D::IID, &mut t as *mut _ as *mut *mut c_void)?;
                    (t.ok_or(E_FAIL)?, d.GetSubresourceIndex()?)
                }
                Err(_) => (self.upload(sample, s)?, 0),
            };
            let (e, p) = self.scaler.as_ref().unwrap();
            let mut desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC { ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D, ..Default::default() };
            desc.Anonymous.Texture2D.ArraySlice = slice;
            let mut view = None;
            self.video.CreateVideoProcessorInputView(&from, e, &desc, Some(&mut view))?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM { Enable: true.into(), pInputSurface: ManuallyDrop::new(view), ..Default::default() };
            let r = self.vctx.VideoProcessorBlt(p, &self.canvas.as_ref().unwrap().1, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            r
        }
    }

    /// Puts a picture from ordinary memory on the card.
    fn upload(&mut self, sample: &IMFSample, s: &Shape) -> Result<ID3D11Texture2D> {
        // Bytes across one line, and lines in all.
        let (format, pitch, lines) = match s.format {
            MFVideoFormat_NV12 => (DXGI_FORMAT_NV12, s.coded.0, s.coded.1 * 3 / 2),
            MFVideoFormat_P010 => (DXGI_FORMAT_P010, s.coded.0 * 2, s.coded.1 * 3 / 2),
            MFVideoFormat_YUY2 => (DXGI_FORMAT_YUY2, s.coded.0 * 2, s.coded.1),
            MFVideoFormat_AYUV => (DXGI_FORMAT_AYUV, s.coded.0 * 4, s.coded.1),
            _ => (DXGI_FORMAT_B8G8R8X8_UNORM, s.coded.0 * 4, s.coded.1),
        };
        if self.upload.is_none() {
            self.upload = Some(texture(&self.device, s.coded, format, D3D11_USAGE_DEFAULT, 0, 0)?);
        }
        let t = self.upload.clone().unwrap();
        unsafe {
            let b = sample.ConvertToContiguousBuffer()?;
            let (mut p, mut n) = (std::ptr::null_mut(), 0);
            b.Lock(&mut p, None, Some(&mut n))?;
            let enough = n as u64 >= pitch as u64 * lines as u64;
            if enough {
                self.ctx.UpdateSubresource(&t, 0, None, p as *const c_void, pitch, 0);
            }
            b.Unlock()?;
            if enough { Ok(t) } else { Err(E_FAIL.into()) }
        }
    }
}

/// What the card may do with most textures.
const PAINT: u32 = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;

fn texture(d: &ID3D11Device, size: (u32, u32), format: DXGI_FORMAT, usage: D3D11_USAGE, bind: u32, cpu: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: cpu,
        MiscFlags: 0,
    };
    let mut t = None;
    unsafe { d.CreateTexture2D(&desc, None, Some(&mut t)) }?;
    t.ok_or(E_FAIL.into())
}

/// Copies a picture line by line, swapping red and blue if asked, and makes it opaque.
/// Safety: `from` must hold as many lines of `pitch` bytes as `px` has. A negative pitch goes up.
unsafe fn copy(from: *const u8, pitch: isize, px: &mut SharedPixelBuffer<Rgba8Pixel>, swap: bool) {
    let row = px.width() as usize * 4;
    for (y, out) in px.make_mut_bytes().chunks_exact_mut(row).enumerate() {
        let line = unsafe { std::slice::from_raw_parts(from.offset(y as isize * pitch), row) };
        if swap {
            for (o, i) in out.as_chunks_mut::<4>().0.iter_mut().zip(line.as_chunks::<4>().0) {
                *o = [i[2], i[1], i[0], 255];
            }
        } else {
            for (o, i) in out.as_chunks_mut::<4>().0.iter_mut().zip(line.as_chunks::<4>().0) {
                *o = [i[0], i[1], i[2], 255];
            }
        }
    }
}

/// How a decoded picture is laid out, and what of it should be seen.
#[derive(Clone, Copy)]
struct Shape {
    coded: (u32, u32),
    part: RECT,
    /// Width of one pixel against its height.
    aspect: f64,
    /// Quarter turns anticlockwise needed to stand upright.
    turn: i32,
    lines: D3D11_VIDEO_FRAME_FORMAT,
    colours: DXGI_COLOR_SPACE_TYPE,
    format: GUID,
}

impl Shape {
    fn of(t: &IMFMediaType) -> Shape {
        unsafe {
            let coded = size_of_type(t);
            let mut part = RECT { left: 0, top: 0, right: coded.0 as i32, bottom: coded.1 as i32 };
            let mut a = MFVideoArea::default();
            let raw = std::slice::from_raw_parts_mut(&mut a as *mut _ as *mut u8, size_of::<MFVideoArea>());
            if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, raw, None).is_ok() && a.Area.cx > 0 && a.Area.cy > 0 {
                let (x, y) = (a.OffsetX.value as i32, a.OffsetY.value as i32);
                if x >= 0 && y >= 0 && x + a.Area.cx <= part.right && y + a.Area.cy <= part.bottom {
                    part = RECT { left: x, top: y, right: x + a.Area.cx, bottom: y + a.Area.cy };
                }
            }
            let p = t.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO).unwrap_or(0);
            let aspect = if p >> 32 > 0 && p as u32 > 0 { ((p >> 32) as f64 / p as u32 as f64).clamp(0.1, 10.0) } else { 1.0 };
            let get = |k: &GUID| t.GetUINT32(k).unwrap_or(0) as i32;
            let lines = match MFVideoInterlaceMode(get(&MF_MT_INTERLACE_MODE)) {
                MFVideoInterlace_FieldInterleavedUpperFirst => D3D11_VIDEO_FRAME_FORMAT_INTERLACED_TOP_FIELD_FIRST,
                MFVideoInterlace_FieldInterleavedLowerFirst => D3D11_VIDEO_FRAME_FORMAT_INTERLACED_BOTTOM_FIELD_FIRST,
                _ => D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            };
            let full = get(&MF_MT_VIDEO_NOMINAL_RANGE) == MFNominalRange_0_255.0;
            let wide = get(&MF_MT_YUV_MATRIX);
            let format = t.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
            let colours = match MFVideoTransferFunction(get(&MF_MT_TRANSFER_FUNCTION)) {
                _ if format == MFVideoFormat_RGB32 => DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                MFVideoTransFunc_2084 => DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
                MFVideoTransFunc_HLG => DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020,
                _ if wide == MFVideoTransferMatrix_BT2020_10.0 || wide == MFVideoTransferMatrix_BT2020_12.0 => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020,
                // When the file doesn't say, small pictures are taken to be old television.
                _ if wide == MFVideoTransferMatrix_BT601.0 || (wide != MFVideoTransferMatrix_BT709.0 && coded.1 < 720) => {
                    if full { DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601 } else { DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601 }
                }
                _ if full => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
                _ => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            };
            Shape { coded, part, aspect, turn: get(&MF_MT_VIDEO_ROTATION) / 90 % 4, lines, colours, format }
        }
    }
    /// Size with square pixels, before turning.
    fn square(&self) -> (f64, f64) {
        let (w, h) = ((self.part.right - self.part.left) as f64, (self.part.bottom - self.part.top) as f64);
        if self.aspect >= 1.0 { (w * self.aspect, h) } else { (w, h / self.aspect) }
    }
    fn upright(&self) -> (u32, u32) {
        let (w, h) = self.square();
        let (w, h) = (w.round() as u32, h.round() as u32);
        if self.turn % 2 == 1 { (h, w) } else { (w, h) }
    }
    /// The size to make it for a space on screen; `turned` if that is already upright.
    fn fit(&self, space: (u32, u32), turned: bool) -> (u32, u32) {
        let (w, h) = self.upright();
        let k = (space.0 as f64 / w.max(1) as f64).min(space.1 as f64 / h.max(1) as f64).min(1.0);
        let (w, h) = (((w as f64 * k).round() as u32).max(2), ((h as f64 * k).round() as u32).max(2));
        if self.turn % 2 == 1 && !turned { (h, w) } else { (w, h) }
    }
}

// ---- Sound ----

/// The sound of a video file as Windows reads it: stereo, in step with the picture. Where the file
/// has none, or it starts late or stops early, there is silence, so the clock never stops short.
pub struct Sound {
    reader: IMFSourceReader,
    pub rate: u32,
    channels: usize,
    /// Where the file ends and how far we are, in frames from its start.
    until: u64,
    made: u64,
    ended: bool,
    /// Nothing has come out yet since the last jump.
    fresh: bool,
    shift: f64,
    _mf: Mf,
}

impl Sound {
    /// Starts `at` seconds in. None if the file can't be read, or has sound that Windows can't play.
    pub fn open(path: &Path, at: f64) -> Option<Sound> {
        let mf = Mf::start().ok()?;
        let reader = reader(path, None, false).ok()?;
        let secs = length(&reader);
        let (mut rate, mut channels, mut ended) = (48000, 2, true);
        unsafe {
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false).ok()?;
            if reader.GetNativeMediaType(SOUND, 0).is_ok() {
                reader.SetStreamSelection(SOUND, true).ok()?;
                ask(&reader, SOUND, &MFMediaType_Audio, &MFAudioFormat_Float, None).ok()?;
                let t = reader.GetCurrentMediaType(SOUND).ok()?;
                rate = t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).ok().filter(|r| *r > 0)?;
                channels = t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).ok().filter(|c| *c > 0)? as usize;
                ended = false;
            } else if reader.GetNativeMediaType(PICTURE, 0).is_err() {
                return None;
            }
        }
        let mut s = Sound { reader, rate, channels, until: (secs * rate as f64) as u64, made: 0, ended, fresh: true, shift: shifts(path).1, _mf: mf };
        if at > 0.0 {
            s.seek(at)?;
        }
        Some(s)
    }

    pub fn seek(&mut self, at: f64) -> Option<()> {
        self.made = (at.max(0.0) * self.rate as f64) as u64;
        self.fresh = true;
        // A little early, so the decoder has warmed up by the time it counts.
        let from = PROPVARIANT::from(((at - self.shift - 0.1).max(0.0) * 1e7) as i64);
        if unsafe { self.reader.GetCurrentMediaType(SOUND) }.is_ok() {
            unsafe { self.reader.SetCurrentPosition(&GUID::zeroed(), &from) }.ok()?;
            self.ended = false;
        }
        Some(())
    }

    /// Adds the next bit of sound to `out`, left and right in turn. False at the end.
    pub fn read(&mut self, out: &mut Vec<f32>) -> bool {
        while !self.ended {
            let (mut flags, mut at, mut sample) = (0, 0, None);
            let r = unsafe { self.reader.ReadSample(SOUND, 0, None, Some(&mut flags), Some(&mut at), Some(&mut sample)) };
            self.ended = r.is_err() || flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 | MF_SOURCE_READERF_ERROR.0) as u32 != 0;
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0
                && let Ok(t) = unsafe { self.reader.GetCurrentMediaType(SOUND) }
            {
                self.channels = unsafe { t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }.map_or(self.channels, |c| (c as usize).max(1));
            }
            let Some(sample) = sample else { continue };
            let from = ((at as f64 / 1e7 + self.shift) * self.rate as f64).round() as i64;
            if self.take(&sample, from, out).is_err() {
                self.ended = true;
            }
            if !out.is_empty() {
                return true;
            }
        }
        let left = self.until.saturating_sub(self.made).min(self.rate as u64 / 4);
        out.resize(out.len() + left as usize * 2, 0.0);
        self.made += left;
        left > 0
    }

    fn take(&mut self, sample: &IMFSample, from: i64, out: &mut Vec<f32>) -> Result<()> {
        unsafe {
            let b = sample.ConvertToContiguousBuffer()?;
            let (mut p, mut n) = (std::ptr::null_mut(), 0);
            b.Lock(&mut p, None, Some(&mut n))?;
            let ch = self.channels;
            let all = std::slice::from_raw_parts(p as *const f32, n as usize / 4);
            // After a jump the times are followed exactly. Later only when they are clearly off,
            // as mending every small error would click.
            let slack = if self.fresh { 0 } else { self.rate as i64 / 40 };
            let off = from - self.made as i64;
            let mut drop = 0;
            if off > slack {
                let gap = (off as u64).min(self.until.saturating_sub(self.made));
                out.resize(out.len() + gap as usize * 2, 0.0);
                self.made += gap;
            } else if off < -slack {
                drop = (-off as usize).min(all.len() / ch);
            }
            self.fresh &= drop == all.len() / ch;
            self.made += (all.len() / ch - drop) as u64;
            out.extend(all[drop * ch..].chunks_exact(ch).flat_map(|f| match ch {
                1 => [f[0], f[0]],
                2 => [f[0], f[1]],
                // Front pair plus centre and surrounds, kept below clipping.
                _ => {
                    let c = f[2] * 0.7;
                    let (l, r) = if ch >= 6 { (f[4] * 0.7, f[5] * 0.7) } else { (0.0, 0.0) };
                    [(f[0] + c + l) * 0.42, (f[1] + c + r) * 0.42]
                }
            }));
            b.Unlock()
        }
    }
}

// ---- Windows' own media library ----

/// Holds the library open on this thread. Must outlive everything made with it.
struct Mf {
    com: bool,
    /// Has to end on the thread it began on.
    _here: std::marker::PhantomData<*const ()>,
}

impl Mf {
    fn start() -> Result<Mf> {
        unsafe {
            // Refused where the thread is already set up another way, which is fine too.
            let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let mf = Mf { com, _here: Default::default() };
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                if com {
                    CoUninitialize();
                }
                std::mem::forget(mf);
                return Err(e);
            }
            Ok(mf)
        }
    }
}

impl Drop for Mf {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            if self.com {
                CoUninitialize();
            }
        }
    }
}

struct Handle(HANDLE);
// Safety: a kernel handle can be used from any thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    fn set(&self) {
        let _ = unsafe { SetEvent(self.0) };
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// `scale` lets the reader change size and colours itself when there is no card to do it.
fn reader(path: &Path, card: Option<&IMFDXGIDeviceManager>, scale: bool) -> Result<IMFSourceReader> {
    unsafe {
        let file = MFCreateFile(MF_ACCESSMODE_READ, MF_OPENMODE_FAIL_IF_NOT_EXIST, MF_FILEFLAGS_NONE, &HSTRING::from(path))?;
        let mut a = None;
        MFCreateAttributes(&mut a, 3)?;
        let a: IMFAttributes = a.ok_or(E_FAIL)?;
        if let Some(c) = card {
            a.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, c)?;
            a.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        } else if scale {
            a.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        }
        MFCreateSourceReaderFromByteStream(&file, &a)
    }
}

/// Asks for a stream decoded to `sub`, and at `size` if given.
fn ask(r: &IMFSourceReader, stream: u32, major: &GUID, sub: &GUID, size: Option<(u32, u32)>) -> Result<()> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, major)?;
        t.SetGUID(&MF_MT_SUBTYPE, sub)?;
        if let Some((w, h)) = size {
            t.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
        }
        r.SetCurrentMediaType(stream, None, &t)
    }
}

/// Seconds to add to the times of the picture and of the sound in an mp4 or mov. Most such files
/// say that the first bit must be skipped, or that one of the two starts later. Windows ignores
/// that, and the two drift apart by a frame or so, or in odd files by seconds.
fn shifts(path: &Path) -> (f64, f64) {
    use std::io::{Read, Seek, SeekFrom};
    type Found = Vec<(u64, u64, [u8; 4])>;
    /// Start, end and name of each box between two places in the file.
    fn boxes(f: &mut std::fs::File, mut at: u64, end: u64) -> Found {
        let mut v = vec![];
        while at + 8 <= end && v.len() < 1000 {
            let mut h = [0; 16];
            let n = if at + 16 <= end { 16 } else { 8 };
            if f.seek(SeekFrom::Start(at)).is_err() || f.read_exact(&mut h[..n]).is_err() {
                break;
            }
            let (size, head) = match u32::from_be_bytes(h[..4].try_into().unwrap()) {
                0 => (end - at, 8),
                1 => (u64::from_be_bytes(h[8..].try_into().unwrap()), 16),
                n => (n as u64, 8),
            };
            if size < head || size > end - at {
                break;
            }
            v.push((at + head, at + size, h[4..8].try_into().unwrap()));
            at += size;
        }
        v
    }
    fn body(f: &mut std::fs::File, inside: &Found, name: &[u8; 4]) -> Option<Vec<u8>> {
        let b = inside.iter().find(|b| b.2 == *name)?;
        let mut v = vec![0; (b.1 - b.0).min(4096) as usize];
        f.seek(SeekFrom::Start(b.0)).ok()?;
        f.read_exact(&mut v).ok()?;
        Some(v)
    }
    let int = |b: &[u8], at: usize, wide: bool| match wide {
        true => b.get(at..at + 8).map(|b| i64::from_be_bytes(b.try_into().unwrap())),
        false => b.get(at..at + 4).map(|b| i32::from_be_bytes(b.try_into().unwrap()) as i64),
    };
    // Ticks per second, from the header of the film or of one track.
    let ticks = |b: &[u8]| int(b, if b.first() == Some(&1) { 20 } else { 12 }, false).filter(|t| *t > 0).map(|t| t as f64);
    let mut out = (None, None);
    let mut read = || {
        let f = &mut std::fs::File::open(path).ok()?;
        let all = f.metadata().ok()?.len();
        let top = boxes(f, 0, all);
        let film = top.iter().find(|b| b.2 == *b"moov")?;
        let film = boxes(f, film.0, film.1);
        let whole = ticks(&body(f, &film, b"mvhd")?)?;
        for t in film.iter().filter(|b| b.2 == *b"trak") {
            let track = boxes(f, t.0, t.1);
            let Some(media) = track.iter().find(|b| b.2 == *b"mdia") else { continue };
            let media = boxes(f, media.0, media.1);
            let (Some(head), Some(kind)) = (body(f, &media, b"mdhd"), body(f, &media, b"hdlr")) else { continue };
            let slot = match kind.get(8..12) {
                Some(b"vide") => &mut out.0,
                Some(b"soun") => &mut out.1,
                _ => continue,
            };
            let mut shift = 0.0;
            if let Some(e) = track.iter().find(|b| b.2 == *b"edts") {
                let edits = boxes(f, e.0, e.1);
                let list = body(f, &edits, b"elst").unwrap_or_default();
                let wide = list.first() == Some(&1);
                let step = if wide { 20 } else { 12 };
                for i in 0..int(&list, 4, false).unwrap_or(0).clamp(0, 100) as usize {
                    let at = 8 + i * step;
                    let (Some(long), Some(from)) = (int(&list, at, wide), int(&list, at + step / 2 - 2, wide)) else { break };
                    if from >= 0 {
                        shift -= from as f64 / ticks(&head)?;
                        break;
                    }
                    shift += long as f64 / whole;
                }
            }
            slot.get_or_insert(shift);
        }
        Some(())
    };
    read();
    (out.0.unwrap_or(0.0), out.1.unwrap_or(0.0))
}

fn size_of_type(t: &IMFMediaType) -> (u32, u32) {
    let s = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
    ((s >> 32) as u32, s as u32)
}

fn length(r: &IMFSourceReader) -> f64 {
    unsafe { r.GetPresentationAttribute(WHOLE, &MF_PD_DURATION) }.ok().and_then(|v| u64::try_from(&v).ok()).map_or(0.0, |d| d as f64 / 1e7)
}

fn codec(t: &IMFMediaType) -> String {
    let g = unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
    let name = match g {
        MFVideoFormat_H264 | MFVideoFormat_H264_ES => "H.264",
        MFVideoFormat_HEVC | MFVideoFormat_HEVC_ES => "HEVC",
        MFVideoFormat_VP80 => "VP8",
        MFVideoFormat_VP90 => "VP9",
        MFVideoFormat_AV1 => "AV1",
        MFVideoFormat_MPEG2 => "MPEG-2",
        MFVideoFormat_MP4V => "MPEG-4",
        MFVideoFormat_MJPG => "Motion JPEG",
        MFAudioFormat_AAC | MFAudioFormat_ADTS => "AAC",
        MFAudioFormat_MP3 => "MP3",
        MFAudioFormat_Opus => "Opus",
        MFAudioFormat_Vorbis => "Vorbis",
        MFAudioFormat_FLAC => "FLAC",
        MFAudioFormat_ALAC => "ALAC",
        MFAudioFormat_PCM | MFAudioFormat_Float => "PCM",
        MFAudioFormat_Dolby_AC3 => "Dolby Digital",
        MFAudioFormat_Dolby_DDPlus => "Dolby Digital Plus",
        MFAudioFormat_DTS | MFAudioFormat_DTS_HD => "DTS",
        // Most others are four letters followed by a fixed tail.
        _ => {
            let s: String = g.data1.to_le_bytes().iter().map(|b| *b as char).filter(|c| c.is_ascii_graphic()).collect();
            return if s.is_empty() { "unknown".into() } else { s };
        }
    };
    name.into()
}
