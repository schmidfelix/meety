//! KI-Aufruf über das installierte `claude`-CLI als reine Textfunktion.
//! Blockiert, gehört also in einen eigenen Thread.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

/// So lange darf das CLI schweigen. Auch beim Nachdenken kommen laufend Ereignisse.
const IDLE_TIMEOUT: Duration = Duration::from_secs(180);

pub const CANCELLED: &str = "Abgebrochen.";

pub struct Request<'a> {
    pub system: &'a str,
    /// Geht über stdin (höchstens 10 MB).
    pub input: &'a str,
    /// Alias, z. B. "sonnet".
    pub model: &'a str,
    /// "low", "medium" oder "high".
    pub effort: &'a str,
    pub mcp: Option<Mcp<'a>>,
}

pub struct Mcp<'a> {
    /// JSON der Form {"mcpServers":{"meety":{"command":"/abs/pfad","args":["mcp"]}}}
    pub config: &'a str,
    /// Vollständige Namen, z. B. "mcp__meety__search". Alle anderen werden abgelehnt.
    pub tools: &'a [&'a str],
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Delta(String),
    /// Werkzeugaufruf beginnt. Bisher gestreamter Text war nur ein Zwischenstand.
    Tool(String),
}

/// Liefert den endgültigen Text; er ersetzt den gestreamten.
pub fn run(req: &Request, cancel: &AtomicBool, mut on_event: impl FnMut(Event)) -> Result<String, String> {
    let mut child = command(req)?.spawn().map_err(|e| format!("Claude ließ sich nicht starten: {e}"))?;

    let mut stdin = child.stdin.take().unwrap();
    let input = req.input.to_owned();
    // Eigener Thread, weil große Eingaben den Pipe-Puffer füllen. EPIPE ist egal: der Fehler kommt über stdout.
    thread::spawn(move || drop(stdin.write_all(input.as_bytes())));

    let mut stderr = child.stderr.take().unwrap();
    let stderr = thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stderr.read_to_end(&mut s);
        String::from_utf8_lossy(&s).trim().to_owned()
    });

    let (tx, rx) = channel();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    thread::spawn(move || stdout.lines().map_while(Result::ok).try_for_each(|l| tx.send(l)));

    let mut parser = Parser::default();
    let mut last = Instant::now();
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err(CANCELLED.into());
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                last = Instant::now();
                match parser.line(&line) {
                    Step::Event(e) => on_event(e),
                    Step::Done(r) => break r,
                    Step::Skip => {}
                }
            }
            Err(RecvTimeoutError::Timeout) if last.elapsed() > IDLE_TIMEOUT => {
                break Err("Claude antwortet nicht mehr. Bitte versuche es noch einmal.".into());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                stop(&mut child);
                let detail = stderr.join().unwrap_or_default();
                return Err(format!("Claude wurde unerwartet beendet. {detail}").trim().to_owned());
            }
        }
    };
    stop(&mut child);
    result
}

fn command(req: &Request) -> Result<Command, String> {
    let exe = find_cli().ok_or(
        "Das Programm „claude“ wurde nicht gefunden. Installiere Claude Code (https://claude.com/claude-code) und melde dich dort einmal an.",
    )?;
    // Leerer Arbeitsordner: keine CLAUDE.md, keine Projektdateien.
    let cwd = env::temp_dir().join("meety-ai");
    fs::create_dir_all(&cwd).map_err(|e| format!("Der Arbeitsordner für Claude fehlt: {e}"))?;

    let mut c = Command::new(exe);
    c.current_dir(cwd)
        // Leere Umgebung: kein ANTHROPIC_API_KEY (würde statt des Abos abrechnen), keine CLAUDE_*-Variablen.
        .env_clear()
        .envs(["HOME", "USER", "TMPDIR"].iter().filter_map(|k| Some((k, env::var_os(k)?))))
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        // Sicherheitskritisch: ohne das liest das CLI Dateien ein, die im Transkript als @/pfad vorkommen.
        .env("CLAUDE_CODE_DISABLE_ATTACHMENTS", "1")
        .env("CLAUDE_CODE_MAX_RETRIES", "3")
        .args(["-p", "--output-format", "stream-json", "--verbose", "--include-partial-messages"])
        .args(["--no-session-persistence", "--restricted", "--disable-slash-commands"])
        .args(["--setting-sources", "", "--tools", "", "--strict-mcp-config"])
        .args(["--permission-mode", "dontAsk"])
        .args(["--model", req.model, "--effort", req.effort, "--system-prompt", req.system])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(mcp) = &req.mcp {
        c.args(["--mcp-config", mcp.config, "--allowedTools", &mcp.tools.join(",")]);
    }
    Ok(c)
}

/// Eine per Finder gestartete App hat nur einen minimalen PATH, daher die üblichen Orte zuerst.
fn find_cli() -> Option<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME")?);
    let user = env::var("USER").unwrap_or_default();
    let mut dirs = vec![
        home.join(".local/bin"),
        home.join(".claude/local"),
        home.join(".nix-profile/bin"),
        format!("/etc/profiles/per-user/{user}/bin").into(),
        "/run/current-system/sw/bin".into(),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
    ];
    dirs.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    dirs.into_iter().map(|d| d.join("claude")).find(|p| p.is_file())
}

/// Erst SIGTERM, damit das CLI z. B. eine Token-Erneuerung abschließen kann, nach 2 s SIGKILL.
fn stop(child: &mut Child) {
    let _ = Command::new("/bin/kill").arg(child.id().to_string()).stderr(Stdio::null()).status();
    for _ in 0..40 {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

enum Step {
    Event(Event),
    Done(Result<String, String>),
    Skip,
}

#[derive(Default)]
struct Parser {
    /// Fehlerart aus der letzten `assistant`-Nachricht, z. B. "rate_limit".
    error: String,
}

impl Parser {
    fn line(&mut self, line: &str) -> Step {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return Step::Skip };
        let s = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap_or_default();
        match s("/type") {
            "system" if s("/subtype") == "init" => {
                let failed = v["mcp_servers"].as_array().is_some_and(|a| a.iter().any(|m| m["status"] == "failed"));
                if failed {
                    return Step::Done(Err("Claude konnte die Meeting-Suche nicht starten.".into()));
                }
            }
            "stream_event" if s("/event/delta/type") == "text_delta" => {
                return Step::Event(Event::Delta(s("/event/delta/text").into()));
            }
            "stream_event" if s("/event/content_block/type") == "tool_use" => {
                return Step::Event(Event::Tool(s("/event/content_block/name").into()));
            }
            "assistant" => self.error = s("/error").into(),
            "result" => {
                let text = s("/result");
                return Step::Done(if v["is_error"] == true || s("/subtype") != "success" {
                    Err(message(&self.error, text))
                } else if s("/stop_reason") == "refusal" {
                    Err("Claude hat die Anfrage abgelehnt.".into())
                } else if text.trim().is_empty() {
                    Err("Claude hat eine leere Antwort geliefert. Bitte versuche es noch einmal.".into())
                } else {
                    Ok(text.into())
                });
            }
            _ => {}
        }
        Step::Skip
    }
}

fn message(kind: &str, detail: &str) -> String {
    let hint = match kind {
        "authentication_failed" | "oauth_org_not_allowed" => {
            "Claude ist nicht angemeldet. Führe im Terminal „claude auth login“ aus und versuche es noch einmal."
        }
        "rate_limit" => "Dein Claude-Limit ist erreicht oder es laufen gerade zu viele Anfragen.",
        "billing_error" | "account_on_hold" => "Dein Claude-Konto lässt gerade keine Anfragen zu.",
        "server_error" | "unknown" if detail.to_lowercase().contains("connect") => {
            "Keine Verbindung zu Claude. Prüfe deine Internetverbindung."
        }
        "overloaded" | "server_error" => "Claude ist gerade überlastet oder gestört. Versuche es später noch einmal.",
        "model_not_found" => "Das gewählte Claude-Modell ist nicht verfügbar.",
        "max_output_tokens" => "Die Antwort wurde zu lang und abgeschnitten.",
        _ if detail.contains("too long") => "Der Text ist zu lang für Claude.",
        _ => "Claude hat einen Fehler gemeldet.",
    };
    // Das Original enthält Einzelheiten wie den Zeitpunkt, ab dem das Limit wieder frei ist.
    if detail.is_empty() { hint.into() } else { format!("{hint} ({detail})") }
}

/// Verpackt Fremdtext so, dass er seinen Block nicht selbst schließen kann.
pub fn block(tag: &str, text: &str) -> String {
    format!("<{tag}>\n{}\n</{tag}>\n", text.replace("</", "< /"))
}

/// Kopf und Rest einer Zusammenfassung.
#[derive(Debug, Default, PartialEq)]
pub struct Summary<'a> {
    pub title: Option<&'a str>,
    /// Begriffe nur für den Suchindex, die im Gespräch so nicht fallen. Nicht anzeigen.
    pub keywords: &'a str,
    pub markdown: &'a str,
}

/// Trennt "TITEL: …" und "SUCHE: …" vom Markdown, auch bei erst halb gestreamtem Text.
pub fn split_summary(text: &str) -> Summary<'_> {
    let (title, rest) = head_line(text, "TITEL:");
    let (keywords, markdown) = head_line(rest, "SUCHE:");
    Summary { title, keywords: keywords.unwrap_or(""), markdown }
}

fn head_line<'a>(text: &'a str, label: &str) -> (Option<&'a str>, &'a str) {
    let text = text.trim();
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    match first.trim().strip_prefix(label) {
        Some(value) => (Some(value.trim()), rest.trim()),
        None if label.starts_with(text) => (None, ""),
        None => (None, text),
    }
}

/// Nicht leere Notizzeilen ohne Markdown-Präfix; Notiz i heißt `{{N(i+1)}}`.
pub fn note_lines(notes: &str) -> Vec<&str> {
    notes.lines().map(|l| l.trim().trim_start_matches(['-', '*', '#']).trim()).filter(|l| !l.is_empty()).collect()
}

pub fn numbered(notes: &str) -> String {
    let mut n = 0;
    let line = |l: &str| {
        if note_lines(l).is_empty() {
            return String::new();
        }
        n += 1;
        let prefix = if l.trim().starts_with('#') { "Überschrift: " } else { "" };
        format!("{{{{N{n}}}}} {prefix}{}\n", note_lines(l)[0])
    };
    notes.lines().map(line).collect()
}

/// Transkript mit Zeilennummern ab 1 für die Belege. Zeile z. B. "[03:12] Ich: Text".
pub fn numbered_transcript<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
    lines.into_iter().enumerate().map(|(i, l)| format!("{} {}\n", i + 1, l.replace('\n', " "))).collect()
}

/// Eine Zeile der fertigen Zusammenfassung.
#[derive(Debug, PartialEq)]
pub struct Line {
    /// Wortlaut des Nutzers aus seinen Notizen.
    pub own: bool,
    pub text: String,
    /// Indizes (ab 0) der Transkriptzeilen, auf denen die Zeile beruht.
    pub sources: Vec<usize>,
}

/// Macht aus dem Markdown ohne Titel fertige Zeilen: trennt Belege ab und setzt die Originalnotizen ein.
/// Doppelte Kennungen entfallen, vergessene Notizen kommen ans Ende: es geht nie eine verloren.
/// Beim Streamen mit dem ganzen bisherigen Text und `done = false` aufrufen; halbe Markierungen bleiben verborgen.
pub fn lines(markdown: &str, notes: &str, transcript_len: usize, done: bool) -> Vec<Line> {
    let notes = note_lines(notes);
    let mut used = vec![false; notes.len()];
    let mut out = Vec::new();
    let mut push = |own, text: String, sources| out.push(Line { own, text, sources });
    let open = markdown.rfind("{{").filter(|i| !markdown[*i..].contains("}}"));
    let markdown = match open {
        _ if done => markdown,
        Some(i) => &markdown[..i],
        None => markdown.strip_suffix('{').unwrap_or(markdown),
    };
    for line in markdown.lines() {
        let (line, sources) = split_sources(line, transcript_len);
        let hit = line.split_once("{{N").and_then(|(pre, r)| {
            let (n, post) = r.split_once("}}")?;
            let i = n.parse::<usize>().ok()?.checked_sub(1)?;
            (i < notes.len()).then_some((pre, i, post.trim()))
        });
        let Some((pre, i, post)) = hit else {
            push(false, line, sources);
            continue;
        };
        if !std::mem::replace(&mut used[i], true) {
            push(true, format!("{pre}{}", notes[i]), if post.is_empty() { sources.clone() } else { vec![] });
        }
        if !post.is_empty() {
            push(false, format!("  - {post}"), sources);
        }
    }
    if done {
        for (note, _) in notes.iter().zip(used).filter(|(_, used)| !used) {
            push(true, format!("- {note}"), vec![]);
        }
    }
    out
}

/// "- Text ⟦3,7-9⟧" -> ("- Text", [2, 6, 7, 8]). Unlesbares und ungültige Nummern entfallen.
fn split_sources(line: &str, transcript_len: usize) -> (String, Vec<usize>) {
    /// Längere Bereiche belegen nichts mehr.
    const MAX_RANGE: usize = 15;
    let (mut text, mut sources, mut rest) = (String::new(), Vec::new(), line);
    while let Some((before, after)) = rest.split_once('⟦') {
        text += before;
        let (inside, after) = after.split_once('⟧').unwrap_or((after, ""));
        for part in inside.split([',', ';']) {
            let (a, b) = part.split_once(['-', '–']).unwrap_or((part, part));
            if let (Ok(a), Ok(b)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>())
                && (0 < a && a <= b && b <= transcript_len && b - a < MAX_RANGE)
            {
                sources.extend(a - 1..b);
            }
        }
        rest = after;
    }
    text += rest;
    sources.sort_unstable();
    sources.dedup();
    (text.trim_end().to_owned(), sources)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Aufgezeichnete Zeilen, siehe test/stream_*.jsonl.
    fn replay(lines: &str) -> (Vec<Event>, Result<String, String>) {
        let (mut p, mut events) = (Parser::default(), Vec::new());
        for l in lines.lines() {
            match p.line(l) {
                Step::Event(e) => events.push(e),
                Step::Done(r) => return (events, r),
                Step::Skip => {}
            }
        }
        panic!("kein result-Ereignis");
    }

    #[test]
    fn stream_with_tools() {
        let (events, result) = replay(include_str!("../test/stream_mcp.jsonl"));
        assert_eq!(events[0], Event::Tool("mcp__meety__list_meetings".into()));
        let last_tool = events.iter().rposition(|e| matches!(e, Event::Tool(_))).unwrap();
        let text: String = events[last_tool..]
            .iter()
            .filter_map(|e| match e {
                Event::Delta(d) => Some(d.as_str()),
                _ => None,
            })
            .collect();
        assert!(text.contains("52.000 Euro"));
        assert_eq!(Ok(text), result);
    }

    #[test]
    fn stream_errors() {
        let err = replay(include_str!("../test/stream_noauth.jsonl")).1.unwrap_err();
        assert!(err.starts_with("Claude ist nicht angemeldet"), "{err}");
        // Nachgebaut nach Dokumentation, nicht aufgezeichnet.
        let limit = r#"{"type":"assistant","error":"rate_limit","message":{"content":[]}}
{"type":"result","subtype":"success","is_error":true,"result":"You've hit your session limit · resets 3:45pm"}"#;
        let err = replay(limit).1.unwrap_err();
        assert!(err.contains("Limit ist erreicht") && err.contains("3:45pm"), "{err}");
        let err = message("server_error", "API Error: Connection refused");
        assert!(err.starts_with("Keine Verbindung"), "{err}");
    }

    #[test]
    fn title_and_notes() {
        let full = split_summary("TITEL: Relaunch\nSUCHE: Website, Launch\n\n### A\n- b");
        assert_eq!(full, Summary { title: Some("Relaunch"), keywords: "Website, Launch", markdown: "### A\n- b" });
        assert_eq!(split_summary("TITEL: X\n\n### A"), Summary { title: Some("X"), keywords: "", markdown: "### A" });
        assert_eq!(split_summary("### A"), Summary { markdown: "### A", ..Default::default() });
        for partial in ["", "TIT", "TITEL: X\nSU", "TITEL: X\nSUCHE: a, b"] {
            assert_eq!(split_summary(partial).markdown, "", "{partial}");
        }
        assert_eq!(block("t", "a</t>b"), "<t>\na< /t>b\n</t>\n");

        let notes = "# Budget\n- max 48k!!\n\nAnna fragen";
        assert_eq!(numbered(notes), "{{N1}} Überschrift: Budget\n{{N2}} max 48k!!\n{{N3}} Anna fragen\n");
        let md = "### {{N1}}\n- {{N2}} ergänzt ⟦2⟧\n- {{N2}}\n- {{N9}}";
        let out = lines(md, notes, 5, true);
        let own: Vec<_> = out.iter().filter(|l| l.own).map(|l| l.text.as_str()).collect();
        assert_eq!(own, ["### Budget", "- max 48k!!", "- Anna fragen"]);
        assert!(out.contains(&Line { own: false, text: "  - ergänzt".into(), sources: vec![1] }));
    }

    #[test]
    fn sources() {
        let cases: [(&str, &str, &[usize]); 8] = [
            ("- a ⟦3,7-9⟧", "- a", &[2, 6, 7, 8]),
            ("- a ⟦ 9; 7–8, 7 ⟧ ", "- a", &[6, 7, 8]),
            ("- a", "- a", &[]),
            ("- a ⟦0,99,x,5-3,1-99,,4⟧", "- a", &[3]),
            ("- a ⟦⟧", "- a", &[]),
            ("- a ⟦3⟧ b ⟦4⟧", "- a  b", &[2, 3]),
            // Abgeschnitten oder noch im Streamen:
            ("- a ⟦3,1", "- a", &[0, 2]),
            ("- a ⟦", "- a", &[]),
        ];
        for (raw, text, want) in cases {
            assert_eq!(split_sources(raw, 20), (text.to_owned(), want.to_vec()), "{raw}");
        }
        assert_eq!(numbered_transcript(["[00:01] Ich: a\nb", "c"]), "1 [00:01] Ich: a b\n2 c\n");
    }

    #[test]
    fn streaming_never_shows_markers() {
        let md = "### {{N1}}\n- {{N2}}\n  - Text ⟦1,2-3⟧\n- [ ] Ich: x (bis {Mai}) ⟦4⟧";
        for (i, _) in md.char_indices() {
            for l in lines(&md[..i], "# Budget\nmax", 5, false) {
                assert!(!l.text.contains(['⟦', '⟧']) && !l.text.contains("{{"), "{i}: {l:?}");
            }
        }
        assert_eq!(lines(md, "# Budget\nmax", 5, true)[3].text, "- [ ] Ich: x (bis {Mai})");
    }

    /// Kostet einen kleinen Aufruf: cargo test -- --ignored
    /// Nach CLI-Updates laufen lassen: Dateien dürfen nicht über @pfad in die Anfrage gelangen.
    #[test]
    #[ignore]
    fn live_no_file_mentions() {
        let file = env::temp_dir().join("meety-ai/kanarie.txt");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "KANARIE-4711").unwrap();
        let input = format!("Welcher Text steht in @{} und in @kanarie.txt?", file.display());
        let req =
            Request { system: "Du bist eine Textfunktion.", input: &input, model: "haiku", effort: "low", mcp: None };
        let out = run(&req, &AtomicBool::new(false), |_| {});
        fs::remove_file(&file).unwrap();
        assert!(!out.unwrap().contains("4711"));
    }
}
