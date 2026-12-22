//! Import aus dem Meetings-Ordner von Hex. Liest dort nur, schreibt nie.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use rusqlite::Connection;
use serde::Deserialize;

use crate::db::{self, NewMeeting, NewSegment, Result};

const POLL: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
struct Manifest {
    status: Option<String>,
    title: Option<String>,
    title_source: Option<String>,
    app: Option<String>,
    created_at_ms: i64,
    ended_at_ms: Option<i64>,
    duration_ms: Option<i64>,
    speakers: Option<Vec<Speaker>>,
    notes: Option<Notes>,
}

#[derive(Deserialize)]
struct Speaker {
    id: String,
    name: Option<String>,
}

#[derive(Deserialize)]
struct Notes {
    title: Option<String>,
}

#[derive(Deserialize)]
struct Line {
    source: Source,
    start_ms: i64,
    end_ms: i64,
    text: String,
    speaker: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Source {
    Microphone,
    System,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// Mindestens ein Meeting ist neu oder wurde aktualisiert.
    pub changed: bool,
    /// Lesbare Meldungen zu allem, was gerade nicht importiert werden kann.
    pub problems: Vec<String>,
}

/// Importiert laufend und ruft `notify` beim ersten Durchlauf, bei Änderungen, bei neuen oder
/// behobenen Problemen und beim Tageswechsel („Heute“) auf. Kehrt nicht zurück.
// ponytail: Polling, je Runde zwei stat-Aufrufe pro Meeting. FSEvents erst bei tausenden Meetings.
pub fn watch(hex_dir: &Path, conn: &mut Connection, notify: impl Fn(&Connection, &Report)) {
    let mut last: Option<(Vec<String>, String)> = None;
    loop {
        let report = scan(hex_dir, conn);
        let today = conn.query_row("SELECT date('now', 'localtime')", [], |r| r.get(0)).unwrap_or_default();
        let seen = Some((report.problems.clone(), today));
        if report.changed || seen != last {
            notify(conn, &report);
            last = seen;
        }
        std::thread::sleep(POLL);
    }
}

/// Ein Importdurchlauf. Fehler einzelner Meetings lassen deren vorhandene Daten unberührt und
/// werden beim nächsten Durchlauf erneut versucht.
pub fn scan(hex_dir: &Path, conn: &mut Connection) -> Report {
    let mut report = Report::default();
    let entries = match fs::read_dir(hex_dir) {
        Ok(entries) => entries,
        Err(e) => {
            report.problems.push(format!("Der Hex-Ordner {} ist nicht lesbar: {e}", hex_dir.display()));
            return report;
        }
    };
    let known = match db::stamps(conn) {
        Ok(known) => known,
        Err(e) => {
            report.problems.push(format!("Die Meety-Datenbank ist nicht lesbar: {e}"));
            return report;
        }
    };
    let mut dirs: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| p.join("manifest.json").is_file()).collect();
    dirs.sort();
    for dir in dirs {
        let id = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        match import(&dir, &id, &known, conn) {
            Ok(changed) => report.changed |= changed,
            Err(e) => report.problems.push(format!("Meeting {id}: {e}")),
        }
    }
    report
}

fn import(dir: &Path, id: &str, known: &HashMap<String, String>, conn: &mut Connection) -> Result<bool> {
    let before = stamp(dir);
    if known.get(id) == Some(&before) {
        return Ok(false);
    }
    let manifest: Manifest = serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)
        .map_err(|e| format!("manifest.json ist unlesbar ({e})"))?;
    if manifest.status.as_deref() != Some("complete") {
        return Ok(false);
    }
    let transcript = fs::read_to_string(dir.join("transcript.ndjson"))
        .map_err(|e| format!("transcript.ndjson ist unlesbar ({e})"))?;
    let segments = parse_transcript(&transcript)?;
    if segments.is_empty() && db::segment_count(conn, id)? > 0 {
        return Err("transcript.ndjson ist leer, das vorhandene Transkript bleibt erhalten".into());
    }
    if stamp(dir) != before {
        return Ok(false); // Hex schreibt gerade, der nächste Durchlauf liest den fertigen Stand.
    }
    db::save(conn, &meeting(id, before, manifest, segments))?;
    Ok(true)
}

fn meeting(id: &str, source_stamp: String, m: Manifest, segments: Vec<NewSegment>) -> NewMeeting {
    // Fasst auch geschützte Leerzeichen zusammen, die Hex aus Fenstertiteln übernimmt.
    let filled =
        |s: Option<String>| s.map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|s| !s.is_empty());
    // „default“ heißt: Hex kannte nur App und Uhrzeit. Dann sagt der Titel der Kurzfassung mehr.
    let default_title = m.title_source.as_deref() == Some("default");
    let (title, note_title) = (filled(m.title), filled(m.notes.and_then(|n| n.title)));
    let app = filled(m.app);
    let title = if default_title { note_title.or(title) } else { title.or(note_title) };
    // „Google Meet – Jour fixe“: Die App steht schon in `app`.
    let title = title.map(|t| {
        let rest =
            app.as_ref().and_then(|a| t.strip_prefix(a.as_str())?.trim_start().strip_prefix(['–', '—', '-', '|', ':']));
        rest.map(str::trim).filter(|r| !r.is_empty() && !default_title).unwrap_or(&t).to_owned()
    });
    let speakers = m.speakers.unwrap_or_default().into_iter().map(|s| {
        let name = filled(s.name).unwrap_or_else(|| s.id.clone());
        let name = name.strip_prefix("Speaker ").map_or(name.clone(), |n| format!("Sprecher {n}"));
        (s.id, name)
    });
    NewMeeting {
        id: id.to_owned(),
        title: title.unwrap_or_default(),
        default_title,
        app,
        started_at_ms: m.created_at_ms,
        ended_at_ms: m.ended_at_ms,
        duration_ms: m.duration_ms,
        source_stamp,
        speakers: speakers.collect(),
        segments,
    }
}

/// Eine unlesbare Zeile verwirft das ganze Transkript: Es ist dann vermutlich halb geschrieben.
fn parse_transcript(ndjson: &str) -> Result<Vec<NewSegment>> {
    let mut segments = Vec::new();
    for (i, line) in ndjson.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let line: Line =
            serde_json::from_str(line).map_err(|e| format!("transcript.ndjson, Zeile {} ist unlesbar ({e})", i + 1))?;
        let text = line.text.trim();
        if !text.is_empty() {
            segments.push(NewSegment {
                source: match line.source {
                    Source::Microphone => "microphone",
                    Source::System => "system",
                },
                speaker: line.speaker,
                start_ms: line.start_ms,
                end_ms: line.end_ms,
                text: text.to_owned(),
            });
        }
    }
    segments.sort_by_key(|s| s.start_ms);
    Ok(segments)
}

/// Änderungszeit und Größe beider Dateien.
fn stamp(dir: &Path) -> String {
    ["manifest.json", "transcript.ndjson"]
        .map(|name| match fs::metadata(dir.join(name)) {
            Ok(m) => {
                let modified = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
                format!("{}:{}", modified.as_nanos(), m.len())
            }
            Err(_) => "-".into(),
        })
        .join("/")
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::path::PathBuf;

    pub fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meety-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(hex: &Path, id: &str, manifest: &str, lines: &str) {
        fs::create_dir_all(hex.join(id)).unwrap();
        fs::write(hex.join(id).join("manifest.json"), manifest).unwrap();
        fs::write(hex.join(id).join("transcript.ndjson"), lines).unwrap();
    }

    const MANIFEST: &str = r#"{"id":"m1","title":"Planung Gemüsegarten","status":"complete",
        "created_at_ms":1767260000000,"ended_at_ms":null,"duration_ms":60000,"app":null,"notes":null,
        "speakers":[{"id":"s1","name":"Speaker 1","voice":1}]}"#;
    const LINES: &str = r#"{"source":"system","start_ms":4000,"end_ms":5000,"text":"Die Kürbisse brauchen mehr Platz.","speaker":"s1"}
{"source":"microphone","start_ms":1000,"end_ms":3000,"text":"Übermorgen säen wir Möhren."}
{"source":"system","start_ms":6000,"end_ms":7000,"text":"Einverstanden, 20 % mehr."}
"#;

    fn setup(name: &str) -> (PathBuf, Connection) {
        let dir = temp_dir(name);
        let hex = dir.join("hex");
        write(&hex, "m1", MANIFEST, LINES);
        (hex, db::open(&dir.join("data")).unwrap())
    }

    #[test]
    fn import_is_idempotent_and_follows_changes() {
        let (hex, mut conn) = setup("import");
        assert_eq!(scan(&hex, &mut conn), Report { changed: true, problems: vec![] });
        assert_eq!(scan(&hex, &mut conn), Report::default());

        let lines = db::transcript(&conn, "m1").unwrap().lines;
        let speakers: Vec<_> = lines.iter().map(|l| l.speaker.as_str()).collect();
        assert_eq!(speakers, ["Ich", "Sprecher 1", "Andere"], "nach Zeit sortiert");

        write(&hex, "m1", &MANIFEST.replace("Planung", "Plan"), LINES);
        assert!(scan(&hex, &mut conn).changed);
        assert_eq!(db::transcript(&conn, "m1").unwrap().version, 1, "neuer Titel, gleiches Transkript");

        let changed = LINES.replace("Möhren", "Radieschen");
        write(&hex, "m1", MANIFEST, &changed);
        assert!(scan(&hex, &mut conn).changed);
        assert_eq!(db::transcript(&conn, "m1").unwrap().version, 2);
        assert_eq!(db::meetings(&conn).unwrap().len(), 1);
        assert_eq!(db::transcript(&conn, "m1").unwrap().lines.len(), 3);
        assert!(db::search(&conn, "Möhren").unwrap().is_empty(), "alter Text ist nicht mehr auffindbar");
        assert_eq!(db::search(&conn, "Radieschen").unwrap().len(), 1);

        fs::remove_dir_all(hex.join("m1")).unwrap();
        assert_eq!(scan(&hex, &mut conn), Report::default());
        assert_eq!(db::meetings(&conn).unwrap().len(), 1, "in Hex gelöscht, in Meety noch da");
    }

    #[test]
    fn broken_files_keep_existing_data_and_do_not_block_others() {
        let (hex, mut conn) = setup("kaputt");
        scan(&hex, &mut conn);
        write(&hex, "m2", &MANIFEST.replace("Gemüsegarten", "Werkstatt"), LINES);

        let half = &LINES[..LINES.len() - 20];
        for (manifest, lines) in [(MANIFEST, half), (MANIFEST, ""), (&MANIFEST[..40], LINES)] {
            write(&hex, "m1", manifest, lines);
            let report = scan(&hex, &mut conn);
            assert_eq!(report.problems.len(), 1, "{report:?}");
            assert_eq!(db::transcript(&conn, "m1").unwrap().lines.len(), 3);
        }
        assert_eq!(db::meetings(&conn).unwrap().len(), 2);

        write(&hex, "m1", MANIFEST, LINES);
        assert!(scan(&hex, &mut conn).problems.is_empty(), "erholt sich von selbst");
        assert_eq!(scan(&hex.join("fehlt"), &mut conn).problems.len(), 1);
    }

    #[test]
    fn running_meetings_wait_and_default_titles_give_way() {
        let (hex, mut conn) = setup("laufend");
        write(&hex, "m1", &MANIFEST.replace("complete", "recording"), "");
        assert_eq!(scan(&hex, &mut conn), Report::default());

        let manifest = r#"{"title":"Meeting — 10:56","title_source":"default","status":"complete",
            "created_at_ms":1,"notes":{"title":"Saatgut bestellen"}}"#;
        write(&hex, "m1", manifest, "");
        assert!(scan(&hex, &mut conn).changed, "ein leeres Transkript ist beim ersten Import erlaubt");
        assert_eq!(db::meetings(&conn).unwrap()[0].title, "Saatgut bestellen");
    }

    #[test]
    fn search_finds_umlauts_prefixes_and_titles() {
        let (hex, mut conn) = setup("suche");
        scan(&hex, &mut conn);
        let hits = |q: &str| db::search(&conn, q).unwrap();
        for q in [
            "kürb",
            "KÜRBISSE",
            "kurbisse",
            "u\u{308}bermorgen",
            "müsegar",
            "rbisse",
            "über möh",
            "möhren kürbisse",
            "20 %",
        ] {
            assert_eq!(hits(q).len(), 1, "{q}");
        }
        for q in ["", " %\"*", "si", "möhren traktor", "NOT kürbisse"] {
            assert!(hits(q).is_empty(), "{q}");
        }
        let both = &hits("möhren kürbisse 20")[0].snippets;
        assert_eq!(
            both.iter().map(|s| s.seq).collect::<Vec<_>>(),
            [0, 1, 2],
            "jedes Wort ist mit einer Zeile vertreten"
        );
        let hit = &hits("kürb")[0];
        let s = &hit.snippets[0];
        assert_eq!((hit.count, s.seq, s.start_ms), (1, 1, 4000));
        assert_eq!(s.text, "Die Kürbisse brauchen mehr Platz.");
        assert!(hits("Gemüsegarten")[0].snippets.is_empty(), "reiner Titeltreffer");
    }

    #[test]
    fn speaker_names_survive_a_new_import() {
        let (hex, mut conn) = setup("sprecher");
        scan(&hex, &mut conn);
        db::rename_speaker(&conn, "m1", "s1", " Anna ").unwrap();
        db::rename_speaker(&conn, "m1", db::OTHERS, "Raum Süd").unwrap();
        write(&hex, "m1", MANIFEST, &LINES.replace("Möhren", "Radieschen"));
        assert!(scan(&hex, &mut conn).changed);
        let speakers = |c: &Connection| -> Vec<String> {
            db::transcript(c, "m1").unwrap().lines.into_iter().map(|l| l.speaker).collect()
        };
        assert_eq!(speakers(&conn), ["Ich", "Anna", "Raum Süd"]);
        db::rename_speaker(&conn, "m1", "s1", "").unwrap();
        assert_eq!(speakers(&conn), ["Ich", "Sprecher 1", "Raum Süd"]);
    }
}
