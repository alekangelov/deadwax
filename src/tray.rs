//! Closing the window while something plays keeps it playing, down by the clock. The window is really
//! gone then, and everything that drew it with it. Also here: only one copy runs at a time.
use crate::{App, Now, Tray, pages::Place, with};
use slint::{ComponentHandle, Timer, TimerMode, winit_030::WinitWindowAccessor};
use std::{cell::RefCell, path::Path, time::Duration};

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
    static WATCH: Timer = Timer::default();
}

/// What the button in the corner does, and Alt+F4.
pub fn close(app: &App) {
    if app.get_playing() && with(|s, _| s.store.get("tray").is_none_or(|v| v != "0")) == Some(true) {
        hide(app);
    } else {
        quit(app);
    }
}

pub fn quit(app: &App) {
    TRAY.take();
    let _ = app.hide();
    let _ = slint::quit_event_loop();
}

fn hide(app: &App) {
    // Without an icon there would be no way back.
    let icon = match icon(app) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("no tray icon: {e}");
            return quit(app);
        }
    };
    TRAY.set(icon);
    let big = app.window().is_maximized();
    let _ = app.hide();
    with(|s, app| {
        s.maximized = big;
        s.film(app);
        s.far_away(app);
    });
    tell(app);
    Timer::single_shot(Duration::from_secs(2), give_back);
}

fn icon(app: &App) -> Result<Option<Tray>, slint::PlatformError> {
    // Tests stay out of the listener's sight.
    if cfg!(feature = "drive") && std::env::var_os("RSIFY_TEST_TRAY").is_none() {
        return Ok(None);
    }
    let t = Tray::new()?;
    let on = |f: fn(&App)| {
        let app = app.as_weak();
        move || {
            // Later, as some of these take the icon away that is still at work here.
            let _ = app.upgrade_in_event_loop(move |app| f(&app));
        }
    };
    t.on_open(on(open));
    t.on_toggle(on(|a| a.global::<Now>().invoke_toggle()));
    t.on_next(on(|a| a.global::<Now>().invoke_next()));
    t.on_prev(on(|a| a.global::<Now>().invoke_prev()));
    t.on_leave(on(quit));
    t.show()?;
    Ok(Some(t))
}

/// Brings the window back, or to the front.
pub fn open(app: &App) {
    TRAY.take();
    let hidden = !app.window().is_visible();
    let _ = app.show();
    app.window().set_minimized(false);
    if hidden {
        with(|s, app| {
            if let Place::Spotify(w) = s.pages.place.clone() {
                s.fill_spot(app, &w);
            }
            s.film(app);
        });
    }
    let app = app.as_weak();
    // The window itself is made a moment later.
    Timer::single_shot(Duration::from_millis(60), move || {
        let Some(app) = app.upgrade() else { return };
        if hidden && with(|s, _| s.maximized) == Some(true) {
            app.window().set_maximized(true);
        }
        if !cfg!(feature = "drive") {
            app.window().with_winit_window(|w| w.focus_window());
        }
    });
}

/// Passes on what plays to the icon, if it is there.
pub fn tell(app: &App) {
    TRAY.with_borrow(|t| {
        let Some(t) = t else { return };
        let s = app.get_now();
        t.set_playing(app.get_playing());
        // Windows has room for 127 characters.
        t.set_song(if s.title.is_empty() { "Deadwax".into() } else { format!("{} · {}", s.title, s.artist).chars().take(120).collect::<String>().into() });
    });
}

/// Hands memory back that was needed once, such as for starting, and isn't in use.
pub fn give_back() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::{
            Memory::{GetProcessHeaps, HEAP_FLAGS, HeapCompact},
            Threading::{GetCurrentProcess, SetProcessWorkingSetSize},
        };
        let mut heaps = [Default::default(); 64];
        let n = GetProcessHeaps(&mut heaps) as usize;
        for h in heaps.iter().take(n) {
            HeapCompact(*h, HEAP_FLAGS(0));
        }
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// Gives memory back once after starting, and whenever the window was put away.
pub fn watch(app: &App) {
    let app = app.as_weak();
    let (mut turn, mut away) = (0, false);
    WATCH.with(|t| {
        t.start(TimerMode::Repeated, Duration::from_secs(4), move || {
            let Some(app) = app.upgrade() else { return };
            turn += 1;
            let now = app.window().is_visible() && app.window().is_minimized();
            if turn == 4 || (now && !away) {
                give_back();
            }
            away = now;
        })
    });
}

/// False if another copy is at work with the same things; that one shows itself instead.
#[cfg(windows)]
pub fn only(dir: &Path, app: &App, back: bool) -> bool {
    use windows::{
        Win32::{
            Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
            System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
            UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow},
        },
        core::HSTRING,
    };
    let name: String = dir.to_string_lossy().to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    unsafe {
        let Ok(bell) = CreateEventW(None, false, false, &HSTRING::from(format!("Local\\Deadwax{name}"))) else { return true };
        // After switching modes the copy before may still be on its way out.
        if GetLastError() == ERROR_ALREADY_EXISTS && !back {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetEvent(bell);
            return false;
        }
        let (bell, app) = (bell.0 as usize, app.as_weak());
        std::thread::spawn(move || {
            loop {
                WaitForSingleObject(windows::Win32::Foundation::HANDLE(bell as *mut _), INFINITE);
                if app.upgrade_in_event_loop(|app| open(&app)).is_err() {
                    return;
                }
            }
        });
    }
    true
}

#[cfg(not(windows))]
pub fn only(_: &Path, _: &App, _: bool) -> bool {
    true
}
