//! Test-only: one command per line on stdin, one reply per line on stdout.
//! With RSIFY_DRIVE set to a local port, talks over that instead, which survives a restart.
use crate::{App, Lib, Now, add_folder, with};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, platform::{PointerEventButton, WindowEvent}};
use std::io::{BufRead, BufReader, Write};

pub fn listen(app: slint::Weak<App>) {
    std::thread::spawn(move || {
        let port = std::env::var("RSIFY_DRIVE").ok().and_then(|p| p.parse::<u16>().ok());
        let link = port.and_then(|p| std::net::TcpStream::connect(("127.0.0.1", p)).ok());
        let input: Box<dyn BufRead> = match &link {
            Some(l) => Box::new(BufReader::new(l.try_clone().unwrap())),
            None => Box::new(BufReader::new(std::io::stdin())),
        };
        for line in input.lines().map_while(Result::ok) {
            let (app, link) = (app.clone(), link.as_ref().and_then(|l| l.try_clone().ok()));
            let _ = slint::invoke_from_event_loop(move || {
                let Some(app) = app.upgrade() else { return };
                let reply = run(&app, &line);
                match link {
                    Some(mut l) => drop(writeln!(l, "{reply}")),
                    None => println!("{reply}"),
                }
            });
        }
        let _ = slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        });
    });
}

fn run(app: &App, line: &str) -> String {
    let mut w = line.split(' ');
    let cmd = w.next().unwrap_or("");
    let rest = line[cmd.len()..].trim();
    let n = |i: usize| rest.split(' ').nth(i).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
    let send = |e| app.window().dispatch_event(e);
    let at = LogicalPosition::new(n(0), n(1));
    match cmd {
        "shot" => {
            let Ok(px) = app.window().take_snapshot() else { return "no picture".into() };
            let _ = image::save_buffer(rest, px.as_bytes(), px.width(), px.height(), image::ExtendedColorType::Rgba8);
        }
        "size" => app.window().set_size(LogicalSize::new(n(0), n(1))),
        "folder" => add_folder(rest.into()),
        "pick" => app.invoke_choose(n(0) as i32),
        "page" => {
            if let Some(k) = with(|s, _| s.lib.albums.get(n(0) as usize).map(|a| a.key.clone())).flatten() {
                crate::pages::visit(&format!("r:{k}"));
            }
        }
        "home" => crate::pages::visit("home"),
        "visit" => crate::pages::visit(rest),
        "back" => crate::pages::back(),
        "menu" => app.global::<crate::Lib>().invoke_song_menu(n(0) as i32, n(1) as i32, 500.0, 200.0),
        "cardmenu" => app.global::<crate::Lib>().invoke_card_menu(rest.into(), 500.0, 200.0),
        "pickmenu" => app.global::<crate::Lib>().invoke_menu_pick(rest.into()),
        "rename" => app.global::<crate::Lib>().invoke_rename(rest.into()),
        "newlist" => app.global::<crate::Lib>().invoke_new_list(),
        "undo" => app.global::<crate::Lib>().invoke_undo(),
        "playrow" => app.global::<crate::Lib>().invoke_play_row(n(0) as i32),
        "moverow" => app.global::<crate::Lib>().invoke_move_row(n(0) as i32, n(1) as i32),
        "filter" => app.global::<crate::Lib>().invoke_filter(rest.into()),
        "full" => app.global::<crate::Now>().invoke_open(rest.into()),
        "mini" => crate::deck::mini(rest == "1"),
        "deckmenu" => app.global::<crate::Now>().invoke_menu(rest.into(), 900.0, 300.0),
        "skip" => app.global::<crate::Now>().invoke_skip(n(0)),
        "line" => app.global::<crate::Now>().invoke_to_line(n(0) as i32),
        "flip" => app.global::<crate::Prefs>().invoke_flip(rest.into()),
        "band" => app.global::<crate::Prefs>().invoke_band(n(0) as i32, n(1)),
        "preset" => app.global::<crate::Prefs>().invoke_pick_preset(rest.into()),
        "fade" => app.global::<crate::Prefs>().invoke_set_fade(n(0)),
        "dropfolder" => app.global::<crate::Prefs>().invoke_drop_folder(rest.into()),
        "playep" => app.global::<crate::Cast>().invoke_play(n(0) as i32),
        "chapter" => app.global::<crate::Cast>().invoke_play_chapter(n(0) as i32),
        "save" => app.global::<crate::Cast>().invoke_save(n(0) as i32),
        "follow" => crate::cast::follow(rest.into()),
        "refresh" => crate::cast::refresh(0),
        "film" => return with(|s, _| s.film_stats()).unwrap_or_default(),
        "cast" => {
            let (c, n) = (app.global::<crate::Cast>(), app.global::<Now>());
            let eps = |m: slint::ModelRc<crate::Ep>| slint::Model::iter(&m).take(4).map(|e| format!("{}#{} {} {:.2} saved={:.2}{}", e.title, e.id, e.line, e.share, e.saved, if e.live { " LIVE" } else { "" })).collect::<Vec<_>>().join(" | ");
            let ch = slint::Model::iter(&c.get_chapters()).take(6).map(|e| format!("{} {}{}", e.title, e.end, if e.live { " LIVE" } else { "" })).collect::<Vec<_>>().join(" | ");
            return format!("keep=[{}] fresh=[{}] eps=[{}] of {} chapters=[{ch}] place={} left={} lead={} books={} spoken={} chapter={:?} speed={}", eps(c.get_keep()), eps(c.get_fresh()), eps(c.get_eps()), c.get_total(), c.get_place(), c.get_left(), c.get_lead().title, slint::Model::row_count(&c.get_books()), n.get_spoken(), n.get_chapter().as_str(), n.get_speed());
        }
        "pinhere" => app.global::<Lib>().invoke_pin_here(),
        "rpin" => app.global::<Lib>().invoke_card_menu(slint::Model::row_data(&app.global::<Lib>().get_pins(), rest.parse().unwrap_or(0)).unwrap_or_default().id, 90.0, 380.0),
        "wave" => return with(|s, _| s.wave_told()).unwrap_or_default(),
        "spot" => return with(|s, _| s.far_told()).unwrap_or_default(),
        "spotdo" => {
            let (p, (w, v)) = (app.global::<crate::Spot>(), rest.split_once(' ').unwrap_or((rest, "")));
            let i = v.parse().unwrap_or(0);
            match w {
                "card" => p.invoke_play_card(i),
                "shelf" => p.invoke_to_shelf(),
                "client" => p.invoke_set_client(v.into()),
                "sign" => p.invoke_sign_in(),
                "begin" => p.invoke_begin(),
                "paste" => p.invoke_paste_key(),
                "key" => p.invoke_set_key(v.into()),
                "tab" => p.invoke_pick_tab(v.into()),
                "search" => p.invoke_search(v.into()),
                "open" => p.invoke_open(i),
                "play" => p.invoke_play(i),
                "all" => p.invoke_play_all(),
                "queue" => p.invoke_queue(i),
                "more" => p.invoke_more(),
                "leave" => p.invoke_leave(),
                _ => return "what?".into(),
            }
            return format!("note={:?} step={}", p.get_note().as_str(), p.get_step());
        }
        "deck" => {
            let n = app.global::<crate::Now>();
            return format!("full={:?} mini={} word={} of {} timed={} sleep={:?} size={:?} at={}", n.get_full().as_str(), n.get_mini(), n.get_word(), slint::Model::row_count(&n.get_words()), n.get_timed(), n.get_sleep().as_str(), app.window().size(), n.get_at());
        }
        "where" => {
            let l = app.global::<crate::Lib>();
            return format!("view={} here={} total={} grid={} mine={} pins={} toast={:?} rows={}", app.get_view(), l.get_here(), l.get_total(), l.get_grid_total(),
                slint::Model::row_count(&l.get_mine()), slint::Model::row_count(&l.get_pins()), l.get_toast().as_str(),
                slint::Model::iter(&l.get_rows()).take(8).map(|r| r.title.to_string()).collect::<Vec<_>>().join("|"));
        }
        "move" => send(WindowEvent::PointerMoved { position: at }),
        "click" => {
            send(WindowEvent::PointerMoved { position: at });
            send(WindowEvent::PointerPressed { position: at, button: PointerEventButton::Left });
            send(WindowEvent::PointerReleased { position: at, button: PointerEventButton::Left });
        }
        "wheel" => send(WindowEvent::PointerScrolled { position: at, delta_x: 0.0, delta_y: n(2) }),
        "type" => {
            for c in rest.chars() {
                send(WindowEvent::KeyPressed { text: c.into() });
                send(WindowEvent::KeyReleased { text: c.into() });
            }
        }
        "search" => app.invoke_open_search(),
        "ask" => app.invoke_search(rest.into()),
        "take" => {
            if app.invoke_take(n(0) as i32) {
                app.invoke_close_search();
            }
        }
        "hits" => return slint::Model::iter(&app.get_hits()).map(|h| format!("{} ({})", h.title, h.sub)).collect::<Vec<_>>().join(" / "),
        "playrec" => app.invoke_play_rec(n(0) as i32),
        "queuerec" => {
            let id = with(|s, _| s.lib.tracks[s.lib.albums[n(0) as usize].tracks[0]].id);
            app.invoke_enqueue(id.unwrap_or(0) as i32);
        }
        "remove" => app.invoke_remove(n(0) as i32),
        "state" => {
            return with(|s, app| {
                format!(
                    "light={} count={} sel={} page={} now={:?} playing={} at={} left={} queue={} later={} scanning={} note={:?} device={:?}",
                    app.get_light(),
                    app.get_count(),
                    app.get_sel(),
                    app.get_page(),
                    app.get_now().title.as_str(),
                    app.get_playing(),
                    app.get_at(),
                    app.get_left(),
                    s.queue.len(),
                    slint::Model::row_count(&app.get_later()),
                    app.get_scanning(),
                    app.get_note().as_str(),
                    s.player.position().map(|p| p.1),
                )
            })
            .unwrap_or_default();
        }
        "volume" => {
            app.set_volume(n(0));
            app.global::<Now>().invoke_set_volume(n(0));
        }
        "open" => crate::tray::open(app),
        "update" => {
            let p = app.global::<crate::Prefs>();
            if rest == "press" { p.invoke_update_press() }
            return format!("{} [{}]", p.get_update_line(), p.get_update_do());
        }
        "seen" => return format!("visible={} playing={} size={:?}", app.window().is_visible(), app.get_playing(), app.window().size()),
        "win" => app.global::<Now>().invoke_win(rest.into()),
        "seek" => app.global::<Now>().invoke_seek(n(0)),
        "settings" => crate::pages::visit("settings"),
        "light-mode" => app.invoke_set_light(n(0) == 1.0),
        "queue" => app.invoke_enqueue(n(0) as i32),
        "toggle" => app.global::<Now>().invoke_toggle(),
        "next" => app.global::<Now>().invoke_next(),
        "prev" => app.global::<Now>().invoke_prev(),
        "quit" => {
            let _ = slint::quit_event_loop();
        }
        _ => return format!("unknown: {line}"),
    }
    "ok".into()
}
