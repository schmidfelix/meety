//! Hintergrundarbeit: der Schreiber für alles, was der Nutzer ändert, und die KI, die Meetings
//! nacheinander zusammenfasst.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use rune::TextEdit;
use rusqlite::Connection;

use crate::db::{self, Result};
use crate::{ai, summary};

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// Führt Aufträge der Oberfläche der Reihe nach auf einer eigenen Verbindung aus. Weil auch das Laden
/// hier läuft, liest es nie einen Stand von vor dem letzten Speichern.
#[derive(Clone)]
pub struct Store(Sender<Job>);

impl Store {
    pub fn start(mut conn: Connection) -> Self {
        let (tx, rx) = channel::<Job>();
        std::thread::spawn(move || rx.into_iter().for_each(|job| job(&mut conn)));
        Store(tx)
    }

    pub fn run(&self, job: impl FnOnce(&mut Connection) + Send + 'static) {
        let _ = self.0.send(Box::new(job));
    }

    /// Wartet, bis alles bisher Beauftragte auf der Platte ist, etwa beim Beenden.
    pub fn flush(&self) {
        let (tx, rx) = channel();
        self.run(move |_| {
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(Duration::from_secs(5));
    }
}

/// Ein laufender Auftrag, geteilt zwischen KI und Oberfläche.
#[derive(Clone, Default)]
pub struct Run {
    pub cancel: Arc<AtomicBool>,
    /// Der Nutzer schreibt gerade selbst an diesem Meeting; sein Text bleibt dann vorn.
    pub touched: Arc<AtomicBool>,
}

#[allow(clippy::large_enum_variant)] // Wird einzeln verschickt, nie gesammelt.
pub enum Progress {
    Started(Run),
    /// Bisheriger Text.
    Text(TextEdit),
    /// Gespeichert, auch ein Fehler.
    Done,
}

/// So viele Fehler hintereinander sprechen gegen das einzelne Meeting als Ursache (kein Netz, Limit).
const FAILURES: u32 = 2;
const REST: Duration = Duration::from_secs(60 * 60);
const POLL: Duration = Duration::from_secs(3);

/// Fasst nacheinander zusammen, was ansteht; Aufträge aus `wanted` zuerst. Kehrt zurück, wenn niemand
/// mehr Aufträge schicken kann.
pub fn summarize(
    conn: &mut Connection,
    wanted: &Receiver<String>,
    ask: impl Fn(&str, &AtomicBool, &mut dyn FnMut(&str)) -> std::result::Result<String, String>,
    notify: impl Fn(&str, Progress),
) {
    let (mut failures, mut rest_until, mut wait) = (0, Instant::now(), Duration::ZERO);
    loop {
        let id = match wanted.recv_timeout(wait) {
            Ok(id) => Some(id),
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) if Instant::now() < rest_until => None,
            Err(RecvTimeoutError::Timeout) => {
                drop(crate::hex::IMPORTING.lock());
                db::next_pending(conn).ok().flatten()
            }
        };
        wait = if id.is_some() { Duration::ZERO } else { POLL };
        let Some(id) = id else { continue };
        match generate(conn, &id, &ask, &notify) {
            Ok(ok) => failures = if ok { 0 } else { failures + 1 },
            // Ohne Datenbank ist nicht festzuhalten, dass es einen Versuch gab. Also Pause.
            Err(e) => {
                eprintln!("Zusammenfassung {id}: {e}");
                failures = FAILURES;
            }
        }
        rest_until = Instant::now() + if failures >= FAILURES { REST } else { Duration::ZERO };
        notify(&id, Progress::Done);
    }
}

/// `false`: Die KI hat nicht geliefert, der Grund steht in der Datenbank.
fn generate(
    conn: &mut Connection,
    id: &str,
    ask: &impl Fn(&str, &AtomicBool, &mut dyn FnMut(&str)) -> std::result::Result<String, String>,
    notify: &impl Fn(&str, Progress),
) -> Result<bool> {
    let transcript = db::transcript(conn, id)?;
    let meeting = db::meetings(conn)?.into_iter().find(|m| m.id == id).ok_or("Das Meeting gibt es nicht mehr.")?;
    db::begin_summary(conn, id, transcript.version)?;
    let run = Run::default();
    notify(id, Progress::Started(run.clone()));

    let seqs: Vec<i64> = transcript.lines.iter().map(|l| l.seq).collect();
    let document = |text: &str, done| {
        let lines = ai::lines(ai::split_summary(text).markdown, "", seqs.len(), done);
        summary::document(&lines, transcript.version, &seqs)
    };
    let mut so_far = String::new();
    let mut shown = Instant::now();
    let answer = ask(&prompt(&meeting, &transcript.lines), &run.cancel, &mut |delta| {
        so_far += delta;
        // Flüssig genug zum Mitlesen, ohne den Text für jedes Wortstück neu zu setzen.
        if shown.elapsed() > Duration::from_millis(60) {
            shown = Instant::now();
            notify(id, Progress::Text(document(&so_far, false).0));
        }
    });
    match answer {
        Ok(text) => {
            let ai::Summary { title, keywords, .. } = ai::split_summary(&text);
            let (edit, from_ai) = document(&text, true);
            let html = summary::to_html(&edit, &from_ai);
            db::finish_summary(conn, id, &html, title, keywords, run.touched.load(Ordering::SeqCst))?;
            Ok(true)
        }
        Err(e) => {
            db::fail_summary(conn, id, &e)?;
            // Selbst abgebrochen ist kein Zeichen für eine Störung.
            Ok(e == ai::CANCELLED)
        }
    }
}

fn prompt(m: &db::Meeting, lines: &[db::Segment]) -> String {
    let clean = |s: &str| s.replace(['\n', '\r', '<'], " ");
    let lines: Vec<_> = lines
        .iter()
        .map(|l| {
            let s = l.start_ms.max(0) / 1000;
            format!("[{:02}:{:02}] {}: {}", s / 60, s % 60, l.speaker, l.text)
        })
        .collect();
    let transcript = ai::numbered_transcript(lines.iter().map(String::as_str));
    let planned = m.planned.as_ref().map_or(String::new(), |p| format!("Kalendertitel: {}\n", clean(p)));
    // Einladungen schreiben andere: nur Namen, nicht beliebig viele und lange.
    let names: Vec<String> = m.attendees.iter().take(30).map(|n| clean(n).chars().take(60).collect()).collect();
    let invited = if names.is_empty() { String::new() } else { format!("Eingeladen: {}\n", names.join(", ")) };
    format!("{planned}{invited}Datum: {}\n{}", clean(&m.day), ai::block("transkript", &transcript))
}

/// Der echte Aufruf.
pub fn ask_claude(
    input: &str,
    cancel: &AtomicBool,
    on_text: &mut dyn FnMut(&str),
) -> std::result::Result<String, String> {
    // Für Bilder und Handversuche ohne KI: streamt den Inhalt einer Datei. Beginnt sie mit „FEHLER“, ist
    // ihr Rest die Fehlermeldung.
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("MEETY_TEST_ANTWORT") {
        let answer = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        for word in answer.split_inclusive(' ') {
            if cancel.load(Ordering::Relaxed) {
                return Err(ai::CANCELLED.into());
            }
            std::thread::sleep(Duration::from_millis(8));
            if !answer.starts_with("FEHLER") {
                on_text(word);
            }
        }
        return answer.strip_prefix("FEHLER").map_or(Ok(answer.clone()), |e| Err(e.trim().into()));
    }
    let request = ai::Request {
        system: include_str!("../prompts/zusammenfassung.md"),
        input,
        model: "sonnet",
        effort: "low",
        mcp: None,
    };
    ai::run(&request, cancel, |event| {
        if let ai::Event::Delta(text) = event {
            on_text(&text);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Lässt die Schleife kurz über drei Meetings laufen und gibt die Eingaben aller Aufrufe zurück.
    fn run(name: &str, answer: std::result::Result<String, String>) -> (Connection, Vec<String>) {
        let mut conn = db::open(&crate::hex::tests::temp_dir(name)).unwrap();
        for i in 1..=3 {
            db::save(&mut conn, &db::tests::meeting(&format!("m{i}"), i)).unwrap();
        }
        let (tx, wanted) = channel();
        // Reichlich Zeit für unerwünschte weitere Aufrufe, dann endet die Schleife.
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(tx);
        });
        let asked = RefCell::new(Vec::new());
        let ask = |input: &str, _: &AtomicBool, on_text: &mut dyn FnMut(&str)| {
            asked.borrow_mut().push(input.to_owned());
            on_text("TITEL: Bera");
            answer.clone()
        };
        summarize(&mut conn, &wanted, ask, |_, _| {});
        (conn, asked.take())
    }

    #[test]
    fn summarizes_one_after_the_other() {
        let answer = "TITEL: Beratung\nSUCHE: Rabatt, Angebot\n\n### Preis\n- Nachlass steht ⟦1⟧";
        let (conn, asked) = run("reihe", Ok(answer.into()));
        assert_eq!(asked.len(), 3);
        assert!(asked[0].contains("<transkript>\n1 [00:00] Andere: Der Preisnachlass"), "{}", asked[0]);
        for m in db::meetings(&conn).unwrap() {
            assert_eq!(m.title, "Beratung");
            let html = db::summary(&conn, &m.id).unwrap().html.unwrap();
            let edit = summary::load(&html);
            let (_, id) = summary::sources_at(&edit, edit.text.find("steht").unwrap()).remove(0);
            let source = summary::Source::parse(&id).unwrap();
            assert_eq!((source.version, source.seqs), (1, vec![0]));
        }
        assert_eq!(db::next_pending(&conn).unwrap(), None);
    }

    #[test]
    fn repeated_failures_pause_the_queue() {
        let (conn, asked) = run("stoerung", Err("Kein Netz".into()));
        assert_eq!(asked.len(), 2, "danach Pause statt weiterer Aufrufe");
        assert_eq!(db::summary(&conn, "m3").unwrap().error.as_deref(), Some("Kein Netz"));
        assert_eq!(db::next_pending(&conn).unwrap().as_deref(), Some("m1"), "das dritte bleibt vorgemerkt");
    }
}
