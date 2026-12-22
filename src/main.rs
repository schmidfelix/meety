#![forbid(unsafe_code)]

mod db;
mod hex;
mod ui;

use std::env;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rune::{App, Chrome};

fn main() {
    let data_dir = dir("MEETY_DATA_DIR", "Meety");
    let hex_dir = dir("MEETY_HEX_DIR", "hex/meetings");

    // Ein Importdurchlauf ohne Fenster, für Tests und Diagnose.
    if env::args().nth(1).as_deref() == Some("import") {
        let report = hex::scan(&hex_dir, &mut db::open(&data_dir).expect("Datenbank"));
        println!("{report:#?}");
        return;
    }

    let reader = db::open(&data_dir).map(|conn| Arc::new(Mutex::new(conn)));
    let can_import = reader.is_ok();
    let app = App::new(ui::spec());
    let handle = app.handle();
    app.init(move || ui::State::new(reader))
        .chrome(Chrome { full_size_content: true, traffic_lights: Some((16.0, 18.0)), drag_regions: true })
        .on_ready(move |_| {
            if !can_import {
                return;
            }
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
    env::var_os(var).map(PathBuf::from).unwrap_or_else(|| {
        env::home_dir().expect("Home-Verzeichnis").join("Library/Application Support").join(default)
    })
}
