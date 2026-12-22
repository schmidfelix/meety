#![deny(unsafe_code)] // Ausnahme nur in calendar.rs

#[allow(dead_code)] // Werkzeuge und Notizen folgen in Etappe 4 und 5.
mod ai;
#[allow(dead_code)] // Zuordnung und Feldzugriffe nutzt erst Etappe 3
mod calendar;
mod db;
mod detail;
mod hex;
mod jobs;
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

    // Ein Importdurchlauf ohne Fenster, für Tests und Diagnose.
    if env::args().nth(1).as_deref() == Some("import") {
        let report = hex::scan(&hex_dir, &mut db::open(&data_dir).expect("Datenbank"));
        println!("{report:#?}");
        return;
    }

    // Kalenderzugriff prüfen, ebenfalls ohne Fenster.
    if env::args().nth(1).as_deref() == Some("kalender") {
        return calendar::diagnose(env::args().nth(2).as_deref() == Some("fragen"));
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
                    let meetings = db::meetings(conn).map_err(|e| problems.push(e.to_string())).ok();
                    handle.update(move |s, _| s.imported(meetings, changed, problems));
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
