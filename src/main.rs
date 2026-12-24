#![deny(unsafe_code)] // audio.rs, calendar.rs, language.rs and login.rs are the only exceptions

mod actions;
mod ai;
mod audio;
mod briefing;
mod calendar;
mod call;
mod chat;
mod connectors;
mod copy;
mod db;
mod detail;
mod ending;
mod filing;
mod find;
mod first;
mod folder;
mod from_notes;
mod gate;
mod hex;
mod hotkey;
mod hud;
mod intro;
mod jobs;
mod language;
mod lines;
mod listen;
mod live;
mod login;
mod manage;
mod mcp;
mod meet;
mod moment;
mod names;
mod notice;
mod passage;
mod prep;
#[cfg(test)]
mod quality;
mod questions;
mod ready;
mod record;
mod reply_mail;
mod search;
mod settings;
mod setup;
mod spelling;
mod steps;
mod suggest;
mod summary;
mod takeover;
mod today;
mod trash;
mod trouble;
mod ui;
mod unsaved;
mod voices;

use std::env;
use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};

use rune::{App, Chrome, ColorScheme};

use crate::jobs::Store;

fn main() {
    let data_dir = dir("MEETY_DATA_DIR", "Meety");
    let hex_dir = dir("MEETY_HEX_DIR", "hex/meetings");

    let args: Vec<String> = env::args().skip(1).collect();
    let command = args.first().map(String::as_str);
    let turn = env::var("MEETY_TURN").ok().and_then(|t| t.parse().ok());
    let serve = |only| mcp::run(mcp::Source { dir: &data_dir, only, turn });
    match command {
        // One import pass without a window, for tests and diagnosis.
        Some("import") => {
            match db::open_new(&data_dir) {
                Ok(mut conn) => println!("{:#?}", hex::scan(&hex_dir, &mut conn)),
                Err(e) => {
                    eprintln!("Meety can’t open its database: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        // Check calendar access, also without a window.
        Some("calendar") => return calendar::diagnose(args.get(1).is_some_and(|a| a == "request")),
        // Read access for Claude over stdin and stdout, without a window and without importing.
        Some("mcp") if args.len() == 1 => return serve(mcp::Only::All),
        // The same for a chat about one folder. Anything unclear must not widen it to all meetings.
        Some("mcp") if args.len() == 3 && args[1] == "--folder" && args[2].parse::<i64>().is_ok() => {
            return serve(mcp::Only::Folder(args[2].parse().expect("checked above")));
        }
        // Or about the earlier meetings of an event.
        Some("mcp") if args.len() > 2 && args[1] == "--meetings" => {
            return serve(mcp::Only::Meetings(&args[2..]));
        }
        // The browser starts this for its extension, see meet.rs.
        origin if meet::started_by_browser(origin) => {
            return meet::run(origin.unwrap_or_default(), &data_dir, &hex_dir);
        }
        _ if starts_app(command, env::var_os("MEETY_DATA_DIR").is_some()) => {}
        _ => {
            let arg = command.unwrap_or_default();
            eprintln!(
                "Unknown command \"{arg}\". Available: import, calendar [request], mcp [--folder ID | --meetings ID...]. Without a command, the app starts."
            );
            std::process::exit(2);
        }
    }

    let reader = db::open_new(&data_dir).map(|conn| Arc::new(Mutex::new(conn)));
    let can_import = reader.is_ok();
    let mut app = App::new(ui::spec());
    let handle = app.handle();
    // For screenshots and for trying things out, independent of the system setting.
    let force_dark = match env::var("MEETY_APPEARANCE").as_deref() {
        Ok("light") => Some(false),
        Ok("dark") => Some(true),
        _ => None,
    };
    if let Some(dark) = force_dark {
        handle.set_color_scheme(if dark { ColorScheme::Dark } else { ColorScheme::Light });
    }
    let (wanted, requests) = channel();
    let (today, changed) = channel();
    let mut channels = Some((requests, changed));
    let chosen = db::open(&data_dir).ok().and_then(|conn| db::setting(&conn, live::CHOSEN).ok().flatten());
    let hex = live::Hex::new(&hex_dir, chosen.map(Into::into));
    let store = db::open(&data_dir).ok().map(Store::start);
    if let Some(store) = &store {
        // Deleted right before the last quit; there is no undo anymore.
        store.run(|conn| {
            if let Err(e) = trash::purge(conn, None) {
                eprintln!("Cannot remove deleted meetings: {e}");
            }
        });
        store.tidy();
        let dir = data_dir.clone();
        store.run(move |conn| meet::renew(&dir, conn));
    }
    let back = store.map(|store| ui::Back {
        app: handle.clone(),
        store,
        wanted,
        today,
        dir: data_dir.clone(),
        hex: hex.clone(),
        ask: Arc::new(jobs::ask_claude),
        planner: Arc::new(calendar::Planner::current()),
    });
    let overlay = back.as_ref().map(|back| hud::Overlay::new(&mut app, back)).unwrap_or_default();
    let app = record::menu(false).into_iter().fold(app, |app, item| app.menu_item(item));
    let hotkey = db::open(&data_dir).ok().and_then(|conn| db::setting(&conn, hotkey::KEY).ok().flatten());
    let hotkey = hotkey::Hotkey::new(hotkey.as_deref());
    let init = move || {
        let mut s = ui::State::new(reader, back, force_dark);
        s.record.hud = overlay;
        s.record.hotkey = hotkey;
        s
    };
    let shown = handle.clone();
    // Everything below runs whether there is a window or not. It would wait for the first one.
    let mut start = move || {
        if !can_import {
            return;
        }
        let Some((requests, changed)) = channels.take() else { return };
        handle.update(|s: &mut ui::State, _| {
            s.sync_hex();
            s.look_at_hex();
            s.check_login();
        });
        let (app, dir) = (handle.clone(), data_dir.clone());
        std::thread::spawn(move || match db::open(&dir) {
            Ok(mut conn) => {
                let notify = |id: &str, progress| {
                    let id = id.to_owned();
                    app.update(move |s: &mut ui::State, _| s.progress(&id, progress));
                };
                jobs::summarize_with(&mut conn, &requests, jobs::ask_claude, notify, ai::is_ready);
            }
            Err(e) => eprintln!("Cannot summarize: {e}"),
        });
        let (app, dir) = (handle.clone(), data_dir.clone());
        std::thread::spawn(move || match db::open(&dir) {
            Ok(mut conn) => suggest::watch(&mut conn, &jobs::ask_claude, || app.update(|s, _| s.reload())),
            Err(e) => eprintln!("Cannot suggest folders: {e}"),
        });
        let (app, dir) = (handle.clone(), data_dir.clone());
        std::thread::spawn(move || match db::open(&dir) {
            Ok(mut conn) => briefing::watch(&mut conn, &jobs::ask_claude, &changed, |list, over| {
                app.update(move |s: &mut ui::State, _| {
                    s.today.over = over;
                    s.set_today(list);
                });
            }),
            Err(e) => eprintln!("Cannot prepare for events: {e}"),
        });
        let (app, dir) = (handle.clone(), data_dir.clone());
        std::thread::spawn(move || match db::open(&dir) {
            Ok(mut conn) => actions::watch(&mut conn, &jobs::ask_claude, |id| {
                let id = id.to_owned();
                app.update(move |s: &mut ui::State, tx| {
                    s.steps_changed(&id);
                    s.notes_ready(&id, tx);
                });
            }),
            Err(e) => eprintln!("Cannot suggest actions: {e}"),
        });
        let (app, dir, watched) = (handle.clone(), data_dir.clone(), hex.clone());
        std::thread::spawn(move || match db::open(&dir) {
            Ok(conn) => {
                let synced = || app.update(|s: &mut ui::State, _| s.sync_hex());
                call::watch(&conn, &watched, synced, |due, trouble| {
                    app.update(move |s: &mut ui::State, _| s.remind(due, trouble));
                })
            }
            Err(e) => eprintln!("Cannot remind of calls: {e}"),
        });
        let (app, recorder) = (handle.clone(), hex.clone());
        std::thread::spawn(move || {
            live::watch(recorder, |event| app.update(move |s: &mut ui::State, tx| s.recorded(event, tx)))
        });
        let (handle, hex_dir, data_dir) = (handle.clone(), hex_dir.clone(), data_dir.clone());
        std::thread::spawn(move || {
            let mut conn = match db::open(&data_dir) {
                Ok(conn) => conn,
                Err(e) => return eprintln!("Cannot import: {e}"),
            };
            hex::watch(&hex_dir, &mut conn, |conn, report| {
                let (changed, mut problems) = (report.changed, report.problems.clone());
                let library = filing::library(conn).map_err(|e| problems.push(e.to_string())).ok();
                let access = calendar::access();
                handle.update(move |s, tx| s.imported(library, access, changed, problems, tx));
            });
        });
    };
    let app = if command.is_none() && login::may_be_opening() {
        start();
        login::unless_at_login(move || shown.open());
        app.windowless()
    } else {
        app
    };
    app.init(init)
        .chrome(Chrome { full_size_content: true, traffic_lights: Some((18.0, 25.0)), drag_regions: true })
        .transparent(true)
        .centered()
        .on_quit_request(|s, tx| s.may_quit(tx))
        // Closing the window hides it. The Dock icon brings it back by itself, only quitting ends the app.
        .keep_running()
        .on_close(|s, _| s.window_closed())
        .on_visibility(|s, visible, tx| {
            if visible {
                s.check_hex();
                s.look_at_hex();
                s.check_login();
                s.record_tick(tx);
                s.listen_tick(tx);
            }
        })
        .on_quit(|s, _| {
            s.quit();
            ai::quit();
        })
        .on_ready(move |_| start())
        .run();
}

/// Folder from the environment variable, otherwise below `~/Library/Application Support`.
fn dir(var: &str, default: &str) -> PathBuf {
    env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| env::home_dir().expect("home directory").join("Library/Application Support").join(default))
}

/// A typo must not open the window on the real data.
fn starts_app(arg: Option<&str>, own_data: bool) -> bool {
    match arg {
        None => true,
        // Older macOS versions pass a process number when started from the Finder; `--…` are Rune's
        // switches for screenshots and measurements, only with a data folder of their own.
        Some(arg) => arg.starts_with("-psn_") || own_data && arg.starts_with("--"),
    }
}

#[test]
fn typos_do_not_start_the_app() {
    assert!(starts_app(None, false) && starts_app(Some("-psn_0_1"), false) && starts_app(Some("--snap"), true));
    for arg in ["mpc", "", "--snap", "-h"] {
        assert!(!starts_app(Some(arg), false), "{arg}");
    }
}
