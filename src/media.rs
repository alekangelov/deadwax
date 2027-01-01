//! The buttons on headphones, speakers and keyboards, and the little player Windows shows with the
//! volume. All of it goes through what Windows calls media transport controls.
#[cfg(windows)]
use crate::Now;
use crate::App;
#[cfg(windows)]
use slint::{ComponentHandle, winit_030::WinitWindowAccessor};

#[derive(Default)]
pub struct Media {
    #[cfg(windows)]
    to: Option<windows::Media::SystemMediaTransportControls>,
    last: (String, String, String, bool, bool),
}

#[cfg(not(windows))]
impl Media {
    pub fn start(_: &App) -> Media {
        Media::default()
    }
    fn tell(&self) {}
}

#[cfg(windows)]
impl Media {
    /// Once the window is there; Windows ties the buttons to it.
    pub fn start(app: &App) -> Media {
        // Tests leave the listener's own buttons alone.
        if cfg!(feature = "drive") && std::env::var_os("RSIFY_TEST_MEDIA").is_none() {
            return Media::default();
        }
        let to = Self::hook(app);
        if let Err(e) = &to {
            eprintln!("no media buttons: {e}");
        }
        Media { to: to.ok(), ..Default::default() }
    }

    fn hook(app: &App) -> windows::core::Result<windows::Media::SystemMediaTransportControls> {
        use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows::{
            Foundation::TypedEventHandler,
            Media::{SystemMediaTransportControls, SystemMediaTransportControlsButton as B},
            Win32::{Foundation::HWND, System::WinRT::ISystemMediaTransportControlsInterop},
            core::{Error, factory},
        };
        let at = app.window().with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        });
        let at = at.flatten().ok_or_else(Error::empty)?;
        let way = factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
        let to: SystemMediaTransportControls = unsafe { way.GetForWindow(HWND(at as *mut _))? };
        to.SetIsEnabled(true)?;
        to.SetIsPlayEnabled(true)?;
        to.SetIsPauseEnabled(true)?;
        to.SetIsStopEnabled(true)?;
        to.SetIsNextEnabled(true)?;
        to.SetIsPreviousEnabled(true)?;
        let app = app.as_weak();
        to.ButtonPressed(&TypedEventHandler::new(move |_, what: windows::core::Ref<windows::Media::SystemMediaTransportControlsButtonPressedEventArgs>| {
            let b = what.ok()?.Button()?;
            // This comes in on a thread of Windows' own.
            let _ = app.upgrade_in_event_loop(move |app| {
                let n = app.global::<Now>();
                match b {
                    B::Play if !n.get_playing() => n.invoke_toggle(),
                    B::Pause | B::Stop if n.get_playing() => n.invoke_toggle(),
                    B::Next => n.invoke_next(),
                    B::Previous => n.invoke_prev(),
                    _ => {}
                }
            });
            Ok(())
        }))?;
        Ok(to)
    }

    fn tell(&self) {
        use windows::Media::{MediaPlaybackStatus as S, MediaPlaybackType};
        let Some(to) = &self.to else { return };
        let (title, artist, album, playing, has) = &self.last;
        let run = || -> windows::core::Result<()> {
            to.SetPlaybackStatus(if !has { S::Closed } else if *playing { S::Playing } else { S::Paused })?;
            let d = to.DisplayUpdater()?;
            d.ClearAll()?;
            d.SetType(MediaPlaybackType::Music)?;
            let m = d.MusicProperties()?;
            m.SetTitle(&title.into())?;
            m.SetArtist(&artist.into())?;
            m.SetAlbumTitle(&album.into())?;
            d.Update()
        };
        let _ = run();
    }
}

impl Media {
    /// Passes on what plays, when that changed.
    pub fn show(&mut self, app: &App) {
        let s = app.get_now();
        let now = (s.title.to_string(), s.artist.to_string(), s.album.to_string(), app.get_playing(), app.get_has_now());
        if now != self.last {
            self.last = now;
            self.tell();
        }
    }
}
