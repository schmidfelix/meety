//! Import from Hex's meetings folder. Only reads there, never writes.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use rusqlite::Connection;
use serde::Deserialize;

use crate::db::{self, NewMeeting, NewSegment, Result};
use crate::filing::Linker;
use crate::{chat, trash, voices};

const POLL: Duration = Duration::from_secs(3);
/// Held while a pass is running.
pub static IMPORTING: Mutex<()> = Mutex::new(());

#[derive(Deserialize)]
struct Manifest {
    status: Option<String>,
    title: Option<String>,
    title_source: Option<String>,
    app: Option<String>,
    tags: Option<Vec<String>>,
    created_at_ms: i64,
    ended_at_ms: Option<i64>,
    duration_ms: Option<i64>,
    speakers: Option<Vec<Speaker>>,
    notes: Option<Notes>,
    error: Option<serde_json::Value>,
    system: Option<Track>,
}

/// What the others said.
#[derive(Deserialize)]
struct Track {
    /// After `created_at_ms`.
    first_arrival_us: Option<i64>,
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
pub struct Line {
    pub source: Source,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    pub speaker: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Microphone,
    System,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// At least one meeting is new or was updated.
    pub changed: bool,
    /// Readable messages about everything that cannot be imported right now.
    pub problems: Vec<String>,
}

/// Imports continuously and calls `notify` on the first pass, on changes, on new or resolved
/// problems and when the day changes ("Today"). Never returns.
// ponytail: polling, two stat calls per meeting and pass. FSEvents only once there are thousands of meetings.
pub fn watch(hex_dir: &Path, conn: &mut Connection, notify: impl Fn(&Connection, &Report)) {
    let mut last: Option<(Vec<String>, String)> = None;
    let mut linker = Linker::new();
    loop {
        // A new meeting is ready for the AI only once its event and guests are known.
        let importing = IMPORTING.lock();
        let mut report = scan(hex_dir, conn);
        report.changed |= linker.run(conn, report.changed);
        drop(importing);
        let today = conn.query_row("SELECT date('now', 'localtime')", [], |r| r.get(0)).unwrap_or_default();
        let seen = Some((report.problems.clone(), today));
        if report.changed || seen != last {
            notify(conn, &report);
            last = seen;
        }
        std::thread::sleep(POLL);
    }
}

/// One import pass. If a meeting fails, its existing data stays untouched and
/// the next pass tries again.
pub fn scan(hex_dir: &Path, conn: &mut Connection) -> Report {
    let mut report = Report::default();
    let entries = match fs::read_dir(hex_dir) {
        Ok(entries) => entries,
        // Before the first recording there is none.
        Err(e) if e.kind() == ErrorKind::NotFound => return report,
        Err(e) => {
            report.problems.push(format!("The Hex folder {} cannot be read: {e}", hex_dir.display()));
            return report;
        }
    };
    let known = match db::stamps(conn) {
        Ok(known) => known,
        Err(e) => {
            report.problems.push(format!("The Meety database cannot be read: {e}"));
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
    if known.get(id) == Some(&before) || !known.contains_key(id) && trash::is_deleted(conn, id)? {
        return Ok(false);
    }
    let manifest: Manifest = serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)
        .map_err(|e| format!("manifest.json is unreadable ({e})"))?;
    let status = manifest.status.as_deref().unwrap_or("missing");
    if status != "complete" {
        if is_lost(dir, status, &manifest) {
            return Err(format!("its state “{status}” in Hex is new to this version of Meety, so it is missing").into());
        }
        return Ok(false);
    }
    let transcript = fs::read_to_string(dir.join("transcript.ndjson"))
        .map_err(|e| format!("transcript.ndjson is unreadable ({e})"))?;
    let segments = parse_transcript(&transcript)?;
    if segments.is_empty() && db::segment_count(conn, id)? > 0 {
        return Err("transcript.ndjson is empty, keeping the existing transcript".into());
    }
    if stamp(dir) != before {
        return Ok(false); // Hex is writing right now, the next pass reads the finished state.
    }
    let first_ms = manifest.system.as_ref().and_then(|s| s.first_arrival_us).unwrap_or(0) / 1000;
    let start_ms = manifest.created_at_ms + first_ms;
    db::save(conn, &meeting(id, before, manifest, segments))?;
    // The meeting is there, with or without names.
    if let Err(e) = voices::settle(conn, id, start_ms) {
        eprintln!("Names from Meet: {e}");
    }
    if let Err(e) = chat::settle(conn, dir.parent().unwrap_or(dir), id) {
        eprintln!("References in its chats: {e}");
    }
    Ok(true)
}

/// States in which there is nothing to import, or not yet.
const UNFINISHED: [&str; 7] =
    ["starting", "recording", "transcribing", "interrupted", "failed", "discarded", "canceled"];

/// Hex does not say what states there are, and a new one must not make meetings go missing without a word. Without a
/// finished transcript, or with an error, there is nothing to miss.
fn is_lost(dir: &Path, status: &str, manifest: &Manifest) -> bool {
    let has_transcript = || fs::metadata(dir.join("transcript.ndjson")).is_ok_and(|m| m.len() > 0);
    !UNFINISHED.contains(&status) && manifest.error.as_ref().is_none_or(|e| e.is_null()) && has_transcript()
}

fn meeting(id: &str, source_stamp: String, m: Manifest, segments: Vec<NewSegment>) -> NewMeeting {
    // Also collapses the non-breaking spaces Hex takes over from window titles.
    let filled =
        |s: Option<String>| s.map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|s| !s.is_empty());
    // "default" means Hex only knew app and time. Then the title of its short notes says more.
    let default_title = m.title_source.as_deref() == Some("default");
    let (title, note_title) = (filled(m.title), filled(m.notes.and_then(|n| n.title)));
    let app = filled(m.app);
    let title = if default_title { note_title.or(title) } else { title.or(note_title) };
    // "Google Meet – Weekly": the app is already in `app`.
    let title = title.map(|t| {
        let rest =
            app.as_ref().and_then(|a| t.strip_prefix(a.as_str())?.trim_start().strip_prefix(['–', '—', '-', '|', ':']));
        rest.map(str::trim).filter(|r| !r.is_empty() && !default_title).unwrap_or(&t).to_owned()
    });
    let speakers = m.speakers.unwrap_or_default().into_iter().map(|s| {
        let name = filled(s.name).unwrap_or_else(|| s.id.clone());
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
        tags: m.tags.unwrap_or_default().into_iter().filter_map(|t| filled(Some(t))).collect(),
        speakers: speakers.collect(),
        segments,
    }
}

/// One unreadable line discards the whole transcript, as it is probably half written.
fn parse_transcript(ndjson: &str) -> Result<Vec<NewSegment>> {
    let mut segments = Vec::new();
    for (i, line) in ndjson.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let line: Line =
            serde_json::from_str(line).map_err(|e| format!("transcript.ndjson, line {} is unreadable ({e})", i + 1))?;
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

/// Modification time and size of both files.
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
    use crate::db::tests::hits;
    use std::cell::RefCell;
    use std::path::PathBuf;

    /// Goes with the thread that asked for it, that is with the test.
    struct TempDirs(Vec<PathBuf>);

    impl Drop for TempDirs {
        fn drop(&mut self) {
            self.0.iter().for_each(|dir| _ = fs::remove_dir_all(dir));
        }
    }

    thread_local!(static TEMP_DIRS: RefCell<TempDirs> = const { RefCell::new(TempDirs(Vec::new())) });

    pub fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meety-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TEMP_DIRS.with_borrow_mut(|dirs| dirs.0.push(dir.clone()));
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
        assert_eq!(speakers, ["Me", "Speaker 1", "Others"], "sorted by time");

        write(&hex, "m1", &MANIFEST.replace("Planung", "Plan"), LINES);
        assert!(scan(&hex, &mut conn).changed);
        assert_eq!(db::transcript(&conn, "m1").unwrap().version, 1, "new title, same transcript");

        let changed = LINES.replace("Möhren", "Radieschen");
        write(&hex, "m1", MANIFEST, &changed);
        assert!(scan(&hex, &mut conn).changed);
        assert_eq!(db::transcript(&conn, "m1").unwrap().version, 2);
        assert_eq!(db::meetings(&conn).unwrap().len(), 1);
        assert_eq!(db::transcript(&conn, "m1").unwrap().lines.len(), 3);
        assert_eq!(hits(&conn, "Möhren"), 0, "old text is no longer found");
        assert_eq!(hits(&conn, "Radieschen"), 1);

        fs::remove_dir_all(hex.join("m1")).unwrap();
        assert_eq!(scan(&hex, &mut conn), Report::default());
        assert_eq!(db::meetings(&conn).unwrap().len(), 1, "deleted in Hex, still in Meety");
    }

    #[test]
    fn a_deleted_meeting_does_not_come_back() {
        let (hex, mut conn) = setup("geloescht");
        scan(&hex, &mut conn);
        trash::delete(&mut conn, &["m1".into()], 1).unwrap();
        assert_eq!(scan(&hex, &mut conn), Report::default());
        trash::purge(&mut conn, Some(1)).unwrap();
        // Also when Hex changes it.
        write(&hex, "m1", MANIFEST, &LINES.replace("Möhren", "Radieschen"));
        assert_eq!(scan(&hex, &mut conn), Report::default());
        assert!(db::meetings(&conn).unwrap().is_empty() && hex.join("m1").is_dir(), "Hex keeps it");
    }

    #[test]
    fn a_removed_line_comes_back_only_with_undo() {
        let (hex, mut conn) = setup("line");
        scan(&hex, &mut conn);
        trash::remove_lines(&mut conn, "m1", 1, &[0], 1).unwrap();
        // Hex writes the transcript anew while there is undo.
        write(&hex, "m1", MANIFEST, &LINES.replace("\"start_ms\":1000", "\"start_ms\":1200").replace("20 %", "30 %"));
        assert!(scan(&hex, &mut conn).changed);
        assert_eq!((hits(&conn, "Möhren"), hits(&conn, "Kürbisse")), (0, 1));
        assert_eq!(trash::restore_lines(&mut conn, 1).unwrap().as_deref(), Some("m1"));
        assert!(scan(&hex, &mut conn).changed);
        assert_eq!((hits(&conn, "Möhren"), hits(&conn, "Kürbisse")), (1, 1));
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
        assert!(scan(&hex, &mut conn).problems.is_empty(), "recovers by itself");
        assert!(scan(&hex.join("fehlt"), &mut conn).problems.is_empty(), "nothing recorded yet");
        assert_eq!(scan(&hex.join("m1/manifest.json"), &mut conn).problems.len(), 1);
    }

    #[test]
    fn running_meetings_wait_and_default_titles_give_way() {
        let (hex, mut conn) = setup("laufend");
        write(&hex, "m1", &MANIFEST.replace("complete", "recording"), "");
        assert_eq!(scan(&hex, &mut conn), Report::default());

        let manifest = r#"{"title":"Meeting — 10:56","title_source":"default","status":"complete",
            "created_at_ms":1,"notes":{"title":"Saatgut bestellen"}}"#;
        write(&hex, "m1", manifest, "");
        assert!(scan(&hex, &mut conn).changed, "an empty transcript is fine on the first import");
        assert_eq!(db::meetings(&conn).unwrap()[0].title, "Saatgut bestellen");
    }

    #[test]
    fn a_new_state_in_hex_is_reported_and_an_unfinished_recording_is_not() {
        let (hex, mut conn) = setup("zustand");
        let mut problems = |status: &str, lines: &str, error: &str| {
            let state = format!("\"status\":\"{status}\",\"error\":{error}");
            write(&hex, "m1", &MANIFEST.replace("\"status\":\"complete\"", &state), lines);
            scan(&hex, &mut conn).problems
        };
        for status in UNFINISHED {
            assert!(problems(status, LINES, "null").is_empty(), "{status}");
        }
        assert!(problems("gone-wrong", LINES, "\"No microphone\"").is_empty(), "failed, whatever it is called");
        assert!(problems("dropped", "", "null").is_empty(), "nothing to miss");
        let found = problems("done", LINES, "null");
        assert!(found.len() == 1 && found[0].contains("m1") && found[0].contains("“done”"), "{found:?}");
        assert!(problems("complete", LINES, "null").is_empty());
        assert_eq!(db::meetings(&conn).unwrap().len(), 1);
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
        assert_eq!(speakers(&conn), ["Me", "Anna", "Raum Süd"]);
        db::rename_speaker(&conn, "m1", "s1", "").unwrap();
        assert_eq!(speakers(&conn), ["Me", "Speaker 1", "Raum Süd"]);
    }

    #[test]
    fn names_from_meet_are_offered_until_taken() {
        let (hex, mut conn) = setup("meet");
        let shown = |conn: &Connection| -> Vec<String> {
            db::transcript(conn, "m1").unwrap().lines.into_iter().map(|l| l.speaker).collect()
        };
        let count = |conn: &Connection| -> i64 {
            conn.query_row("SELECT (SELECT count(*) FROM heard) + (SELECT count(*) FROM heard_names)", [], |r| r.get(0))
                .unwrap()
        };
        let start = 1_767_260_000_000 + 200;
        let heard = |voice, from: i64, to: i64| voices::Heard { voice, start_ms: start + from, end_ms: start + to };
        let named = |voice, name: &str| voices::Named { voice, name: name.into(), sure: 0.8 };
        let manifest = MANIFEST.replace("\"app\":null", "\"app\":null,\"system\":{\"first_arrival_us\":200000}");
        write(&hex, "m1", &manifest, LINES);
        let all = [heard(1, 4_100, 5_000), heard(2, 6_100, 7_100)];
        voices::keep(&mut conn, "m1", &all, &[named(1, "Anna"), named(2, "Ben")]).unwrap();
        voices::keep(&mut conn, "old", &all, &[named(1, "Cem")]).unwrap();
        voices::keep(&mut conn, "other", &[heard(1, 1 << 40, 1 << 41)], &[]).unwrap();
        assert!(scan(&hex, &mut conn).changed);
        assert_eq!(count(&conn), 1, "gone with the import or after a few days");
        assert_eq!(shown(&conn), ["Me", "Speaker 1", "Others"], "nothing by itself");
        assert_eq!(voices::offer(&conn, "m1").unwrap(), ["Anna", "Ben"]);

        // What the user has named stays.
        db::rename_speaker(&conn, "m1", "s1", "Mia").unwrap();
        assert_eq!(voices::offer(&conn, "m1").unwrap(), ["Ben"]);
        voices::take(&conn, "m1", &voices::offer(&conn, "m1").unwrap()).unwrap();
        assert_eq!(shown(&conn), ["Me", "Mia", "Ben"]);
        db::rename_speaker(&conn, "m1", "meet:2", "Benno").unwrap();
        // Hex writes it anew.
        write(&hex, "m1", &manifest, &LINES.replace("Möhren", "Radieschen"));
        assert!(scan(&hex, &mut conn).changed);
        assert_eq!(shown(&conn), ["Me", "Mia", "Benno"]);
        voices::give_back(&conn, "m1").unwrap();
        assert_eq!(shown(&conn), ["Me", "Mia", "Others"]);
        voices::dismiss(&conn, "m1").unwrap();
        assert!(voices::offer(&conn, "m1").unwrap().is_empty());
        trash::delete(&mut conn, &["other".into()], 1).unwrap();
        assert_eq!(count(&conn), 0);
    }

    #[test]
    fn whom_hex_knows_keeps_the_name() {
        let (hex, mut conn) = setup("meet-known");
        write(&hex, "m1", &MANIFEST.replace("Speaker 1", "Mia"), LINES);
        let heard = voices::Heard { voice: 1, start_ms: 1_767_260_004_000, end_ms: 1_767_260_005_000 };
        // With a pause, or nobody could tell that it is the same call.
        let next = voices::Heard { voice: 2, start_ms: 1_767_260_006_000, end_ms: 1_767_260_007_000 };
        let named = voices::Named { voice: 1, name: "Anna".into(), sure: 0.8 };
        voices::keep(&mut conn, "m1", &[heard, next], &[named]).unwrap();
        scan(&hex, &mut conn);
        assert!(voices::offer(&conn, "m1").unwrap().is_empty());
    }

    #[test]
    fn a_name_given_in_hex_after_the_import_stays() {
        let (hex, mut conn) = setup("meet-later");
        // Hex may not call the voice anything.
        write(&hex, "m1", &MANIFEST.replace("\"name\":\"Speaker 1\",", ""), LINES);
        let heard = voices::Heard { voice: 1, start_ms: 1_767_260_004_000, end_ms: 1_767_260_005_000 };
        // With a pause, or nobody could tell that it is the same call.
        let next = voices::Heard { voice: 2, start_ms: 1_767_260_006_000, end_ms: 1_767_260_007_000 };
        let named = voices::Named { voice: 1, name: "Anna".into(), sure: 0.8 };
        voices::keep(&mut conn, "m1", &[heard, next], &[named]).unwrap();
        scan(&hex, &mut conn);
        assert_eq!(voices::offer(&conn, "m1").unwrap(), ["Anna"]);
        for (name, offered) in [("Speaker 12", true), ("Speaker 2 Mia", false), ("Mia", false)] {
            write(&hex, "m1", &MANIFEST.replace("Speaker 1", name), LINES);
            scan(&hex, &mut conn);
            assert_eq!(!voices::offer(&conn, "m1").unwrap().is_empty(), offered, "{name}");
        }
        voices::take(&conn, "m1", &["Anna".into()]).unwrap();
        assert_eq!(db::transcript(&conn, "m1").unwrap().lines[1].speaker, "Mia");
    }
}
