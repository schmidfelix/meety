#![deny(unsafe_code)] // Ausnahme nur in calendar.rs

#[allow(dead_code)] // Werkzeuge und Notizen folgen in Etappe 4 und 5.
mod ai;
mod calendar;
mod db;
mod detail;
mod filing;
mod hex;
mod jobs;
mod manage;
mod mcp;
mod summary;
mod ui;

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
    match command {
        // Ein Importdurchlauf ohne Fenster, für Tests und Diagnose.
        Some("import") => {
            let report = hex::scan(&hex_dir, &mut db::open(&data_dir).expect("Datenbank"));
            return println!("{report:#?}");
        }
        // Kalenderzugriff prüfen, ebenfalls ohne Fenster.
        Some("kalender") => return calendar::diagnose(args.get(1).is_some_and(|a| a == "fragen")),
        // Lesender Zugriff für Claude über stdin und stdout, ohne Fenster und ohne Import.
        Some("mcp") => return mcp::run(&data_dir),
        _ if starts_app(command, env::var_os("MEETY_DATA_DIR").is_some()) => {}
        _ => {
            let arg = command.unwrap_or_default();
            eprintln!(
                "Unbekannter Aufruf „{arg}“. Es gibt: import, kalender [fragen], mcp. Ohne Angabe startet die App."
            );
            std::process::exit(2);
        }
    }

    let reader = db::open(&data_dir).map(|conn| Arc::new(Mutex::new(conn)));
    let can_import = reader.is_ok();
    let app = App::new(ui::spec());
    let handle = app.handle();
    // Für Bildschirmfotos und zum Ausprobieren, unabhängig von der Systemeinstellung.
    let force_dark = match env::var("MEETY_APPEARANCE").as_deref() {
        Ok("hell") => Some(false),
        Ok("dunkel") => Some(true),
        _ => None,
    };
    if let Some(dark) = force_dark {
        handle.set_color_scheme(if dark { ColorScheme::Dark } else { ColorScheme::Light });
    }
    let (wanted, requests) = channel();
    let mut requests = Some(requests);
    let back = db::open(&data_dir).ok().map(|conn| ui::Back { app: handle.clone(), store: Store::start(conn), wanted });
    app.init(move || ui::State::new(reader, back, force_dark))
        .chrome(Chrome { full_size_content: true, traffic_lights: Some((18.0, 25.0)), drag_regions: true })
        .transparent(true)
        .centered()
        .on_quit(|s, _| s.quit())
        .on_close(|s, _| s.quit())
        .on_ready(move |_| {
            if !can_import {
                return;
            }
            let Some(requests) = requests.take() else { return };
            let (app, dir) = (handle.clone(), data_dir.clone());
            std::thread::spawn(move || match db::open(&dir) {
                Ok(mut conn) => jobs::summarize(&mut conn, &requests, jobs::ask_claude, |id, progress| {
                    let id = id.to_owned();
                    app.update(move |s, _| s.progress(&id, progress));
                }),
                Err(e) => eprintln!("Zusammenfassen nicht möglich: {e}"),
            });
            let (handle, hex_dir, data_dir) = (handle.clone(), hex_dir.clone(), data_dir.clone());
            std::thread::spawn(move || {
                let mut conn = match db::open(&data_dir) {
                    Ok(conn) => conn,
                    Err(e) => return eprintln!("Import nicht möglich: {e}"),
                };
                hex::watch(&hex_dir, &mut conn, |conn, report| {
                    let (changed, mut problems) = (report.changed, report.problems.clone());
                    let library = filing::library(conn).map_err(|e| problems.push(e.to_string())).ok();
                    let access = calendar::access();
                    handle.update(move |s, _| s.imported(library, access, changed, problems));
                });
            });
        })
        .run();
}

/// Ordner aus der Umgebungsvariable, sonst unter `~/Library/Application Support`.
fn dir(var: &str, default: &str) -> PathBuf {
    env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| env::home_dir().expect("Home-Verzeichnis").join("Library/Application Support").join(default))
}

/// Ein Tippfehler darf nicht das Fenster auf den echten Daten öffnen.
fn starts_app(arg: Option<&str>, own_data: bool) -> bool {
    match arg {
        None => true,
        // Ältere macOS-Versionen übergeben beim Start aus dem Finder eine Prozessnummer; `--…` sind
        // Schalter von Rune für Bilder und Messungen, nur mit eigenem Datenordner.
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
