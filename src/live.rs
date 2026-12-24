//! The live mode without its interface: follows the recording in Hex, starts and stops it through the `hex` CLI,
//! reads the transcript while it grows and keeps the user's notes. Only reads the Hex folder, never writes to it.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::Value;

use crate::db::{self, Result, Segment, Transcript};
use crate::{ai, calendar, ending, gate, hex, summary, trash};

/// The setting with the `hex` the user chose.
pub const CHOSEN: &str = "hex_cli";

pub const NOT_RUNNING: &str = "Hex is not running. Open Hex and try again.";

const POLL: Duration = Duration::from_secs(1);
/// If a recording writes nothing for this long, ask Hex whether it still exists.
const QUIET: Duration = Duration::from_secs(30);

/// The CLI gives up by itself after 15 seconds. This is for when it does not.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 20 });

/// The manifest says that a recording is complete a moment before Hex takes the next one. Not for the transcription
/// itself, which `State::record_waiting` waits for: about 40 seconds after an hour, measured on an M6.
const SEAM: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });

/// Settings of Hex.
pub const INDICATOR: &str = "meetings.show_recording_indicator";
/// Every recording ends with its call, or only one Hex began by itself.
const STOP_ANY: &str = "labs.stop_any_call_recording";
const STOP_OWN: &str = "meetings.stop_when_call_ends";
pub const REMINDER: &str = "meetings.calendar.remind";

const ELSEWHERE: &str = "Hex itself still sends the transcript to its OpenCode model, which you can turn off in Hex.";

/// Why Hex could not record right now, only if it is beyond doubt.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Trouble {
    NotRunning,
    MeetingsOff,
}

/// How long something is kept, the shorter one first.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub enum Kept {
    Days(u32),
    Forever,
}

impl Kept {
    /// A value of Hex. `default`: what holds without one. `None`: one of a later version, about which nobody knows.
    pub fn read(value: &Value, default: Kept) -> Option<Kept> {
        match value.as_str() {
            None if value.is_null() => Some(default),
            Some("none") => Some(default),
            Some("day") => Some(Kept::Days(1)),
            Some("week") => Some(Kept::Days(7)),
            Some("month") => Some(Kept::Days(30)),
            Some("forever") => Some(Kept::Forever),
            _ => None,
        }
    }
}

/// Refused because a switch in Labs is off.
pub const DISABLED: &str = "disabled";

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Starting,
    Recording,
    Transcribing,
    /// The import picks it up within a few seconds, under the same id.
    Finished,
    /// With a readable reason. Hex can still finish some of them later.
    Failed(String),
}

impl Status {
    /// If this holds for no recording, Hex is idle.
    pub fn active(&self) -> bool {
        matches!(self, Status::Starting | Status::Recording | Status::Transcribing)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Recording {
    /// Also the id of the later meeting and of its notes.
    pub id: String,
    /// `None` while Hex only has a placeholder.
    pub title: Option<String>,
    pub started_at_ms: i64,
    pub status: Status,
}

#[derive(Clone, Debug)]
pub enum Event {
    /// Something about a recording that is active or was until now. No event at the start: Hex is idle.
    Changed(Recording),
    /// `lines` replace everything from line `from` on.
    Lines { id: String, from: usize, lines: Vec<Segment> },
    /// How far Hex has listened to the current recording, and to whom.
    Heard { id: String, heard: Heard },
}

/// When each side was last heard, in milliseconds of the recording.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Heard {
    /// Hex has worked through everything up to here. It may be behind, and then nobody was silent.
    pub until: i64,
    /// End of the last line of each side; 0 if there is none yet.
    pub me: i64,
    pub others: i64,
    /// How often I have waited for an answer since the others were last heard.
    pub waits: usize,
    /// Hex got nothing but digital silence from the microphone at some point.
    pub dead_mic: bool,
}

/// Who seems to be missing from the recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    Others,
    Me,
    Everyone,
}

// Someone who listens or talks for long is no fault. In the recordings these numbers come from, I spoke for up to
// 268 seconds in one go and never paused for 8 seconds in it, but did so two to seven times in five minutes of
// conversation. I listened for up to 734 seconds.
const MINUTE: i64 = 60_000;
const OTHERS_AFTER: i64 = 5 * MINUTE;
/// A pause of mine this long is one for an answer.
const WAIT: i64 = 8_000;
const WAITS: usize = 3;
const ME_AFTER: i64 = 15 * MINUTE;
/// The same if I was never heard: everyone says hello.
const ME_NEVER_AFTER: i64 = 10 * MINUTE;
/// Waiting for the others to join, or a break.
const EVERYONE_AFTER: i64 = 10 * MINUTE;

impl Heard {
    /// Who is missing, and for how long. `left_out`: until when the user had the microphone left out.
    pub fn missing(&self, left_out: i64) -> Option<(Missing, i64)> {
        let (me, others) = (self.until - self.me.max(left_out), self.until - self.others);
        if self.dead_mic && self.me == 0 && left_out == 0 {
            return Some((Missing::Me, me));
        }
        if me.min(others) >= EVERYONE_AFTER {
            return Some((Missing::Everyone, me.min(others)));
        }
        if others >= OTHERS_AFTER && self.waits >= WAITS {
            return Some((Missing::Others, others));
        }
        let long = if self.me.max(left_out) == 0 { ME_NEVER_AFTER } else { ME_AFTER };
        (me >= long && others < me).then_some((Missing::Me, me))
    }
}

// Controlling Hex

#[derive(Clone)]
pub struct Hex {
    /// The meetings folder.
    pub dir: PathBuf,
    pub cli: Cli,
}

#[derive(Clone)]
pub enum Cli {
    /// The one of the Hex on this Mac, looked up for every call as it may be installed while Meety runs. First the one
    /// the user chose, if any; all copies share it.
    Installed(Arc<Mutex<Option<PathBuf>>>),
    /// Only for trying things out. `None`: as if there was no Hex.
    Instead(Option<PathBuf>),
}

impl Hex {
    /// With a folder that is not Hex's own (`MEETY_HEX_DIR`), the real Hex is out of reach, so that trying things out
    /// never records anything. `MEETY_HEX_CLI` then names a stand-in, only in debug builds.
    pub fn new(dir: &Path, chosen: Option<PathBuf>) -> Self {
        let set = |name| std::env::var_os(name).map(PathBuf::from);
        let cli = if set("MEETY_HEX_DIR").is_some() {
            Cli::Instead(set("MEETY_HEX_CLI").filter(|_| cfg!(debug_assertions)))
        } else {
            Cli::Installed(Arc::new(Mutex::new(chosen)))
        };
        Hex { dir: dir.to_owned(), cli }
    }

    pub fn cli(&self) -> Option<PathBuf> {
        match &self.cli {
            Cli::Installed(chosen) => {
                let chosen = chosen.lock().unwrap().clone().filter(|p| p.is_file());
                let app = PathBuf::from("/Applications/Hex.app/Contents/MacOS/hex");
                chosen.or_else(|| ai::find_cli("hex")).or(Some(app).filter(|p| p.is_file()))
            }
            Cli::Instead(cli) => cli.clone(),
        }
    }

    /// From now on this one, an app or the command itself, if it is Hex. Returns the command, to be remembered.
    pub fn choose(&self, picked: &Path) -> std::result::Result<PathBuf, String> {
        let is_app = picked.extension() == Some("app".as_ref());
        let cli = if is_app { picked.join("Contents/MacOS/hex") } else { picked.to_owned() };
        let says = run(Command::new(&cli).arg("--version"));
        if !says.is_ok_and(|(status, output)| status.success() && output.starts_with(b"hex ")) {
            let name = picked.file_name().unwrap_or_default().to_string_lossy();
            return Err(format!("“{name}” is not Hex. Choose Hex.app, or the hex command."));
        }
        if let Cli::Installed(chosen) = &self.cli {
            *chosen.lock().unwrap() = Some(cli.clone());
        }
        Ok(cli)
    }

    /// Starts a recording and returns its id. `None`: Hex is still at it, the id then comes from `watch`.
    /// Blocks for up to 15 seconds, and `SEAM` more if Hex is just finishing the last one.
    pub fn start(&self, title: Option<&str>) -> std::result::Result<Option<String>, String> {
        let title = title.map(clean).filter(|t| !t.is_empty()).map(|t| format!("--title={t}"));
        let mut args = vec!["meetings", "record", "--json"];
        args.extend(title.as_deref());
        let since = Instant::now();
        let reply = loop {
            match self.call(&args) {
                Err(e) if e.code == "busy" && since.elapsed() < SEAM => std::thread::sleep(SEAM / 20),
                reply => break reply.map_err(|e| e.message)?,
            }
        };
        if reply["changed"] == false {
            return Err("Hex is already recording a meeting.".into());
        }
        Ok(reply["id"].as_str().map(str::to_owned))
    }

    /// Stops exactly this recording; Hex refuses if another one is running. Blocks for up to 15 seconds.
    pub fn stop(&self, id: &str) -> std::result::Result<(), String> {
        // Without an id, Hex would stop whatever is running.
        if id.is_empty() {
            return Err("This recording has not started yet.".into());
        }
        self.call(&["meetings", "stop", "--json", &format!("--id={id}")]).map(|_| ()).map_err(|e| e.message)
    }

    /// The installed version can leave the microphone out of a recording. Only asks for the help text.
    pub fn can_mute(&self) -> bool {
        let Some(cli) = self.cli() else { return false };
        run(Command::new(cli).args(["meetings", "mute", "--help"])).is_ok_and(|(status, _)| status.success())
    }

    /// Leaves the microphone out of exactly this recording, or takes it back in. The call itself goes on unchanged.
    pub fn mute(&self, id: &str, out: bool) -> std::result::Result<(), Refusal> {
        let command = if out { "mute" } else { "unmute" };
        self.call(&["meetings", command, "--json", &format!("--id={id}")]).map(|_| ()).map_err(|mut e| {
            if e.code == DISABLED {
                e.message =
                    "Hex can do this once “Mute the microphone while recording” is on in Hex, under Labs.".into();
            }
            e
        })
    }

    /// Whether Hex leaves the microphone out of this recording. `None`: it does not say, as its switch in Labs is off.
    pub fn muted(&self, id: &str) -> std::result::Result<Option<bool>, String> {
        let reply = self.call(&["status", "--json"]).map_err(|e| e.message)?;
        let meeting = &reply["meeting"];
        Ok(meeting["microphone_muted"].as_bool().filter(|_| meeting["id"] == id))
    }

    /// A setting of Hex that is on or off.
    pub fn setting(&self, key: &str) -> std::result::Result<bool, String> {
        let reply = self.call(&["settings", "get", key, "--json"]).map_err(|e| e.message)?;
        reply["settings"][0]["value"].as_bool().ok_or("Hex gave no clear answer. An update of Hex may help.".into())
    }

    /// How long Hex keeps the sound of a recording from now on, after which it goes to the Trash. `None`: no clear answer.
    /// Runs the CLI, so not for the UI thread.
    pub fn keeps_sound(&self) -> Option<Kept> {
        let kept = |key: &str, default: Kept| {
            let reply = self.call(&["settings", "get", key, "--json"]).ok()?;
            Kept::read(reply["settings"][0].get("value")?, default)
        };
        // With the whole recording, its sound goes as well.
        let all = kept("meetings.retention", Kept::Days(7))?;
        let sound = kept("meetings.audio_retention", all)?;
        Some(if sound < all { sound } else { all })
    }

    /// The shortcut Hex dictates with, such as "option" or "control+space".
    pub fn dictation(&self) -> Option<String> {
        let reply = self.call(&["settings", "get", "dictation_hotkey", "--json"]).ok()?;
        reply["settings"][0]["value"].as_str().map(str::to_owned)
    }

    /// Where Hex sends every transcript for notes of its own, if that leaves this Mac: a sentence for where the user keeps
    /// something from Claude, as Meety can't prevent it for a single meeting. Runs the CLI, so not for the UI thread.
    pub fn sends_elsewhere(&self) -> Option<&'static str> {
        (self.sends() == Some(true)).then_some(ELSEWHERE)
    }

    /// Whether it does. `None`: Hex does not answer, or with a value of a later version, about which nobody knows.
    pub fn sends(&self) -> Option<bool> {
        let reply = self.call(&["settings", "get", "meetings.summaries", "--json"]).ok()?;
        match reply["settings"][0]["value"].as_str()? {
            "opencode" => Some(true),
            "off" | "mac" => Some(false),
            _ => None,
        }
    }

    pub fn trouble(&self) -> Option<Trouble> {
        match self.call(&["status", "--json"]) {
            Err(e) if e.message == NOT_RUNNING => Some(Trouble::NotRunning),
            Ok(reply) if reply["features"]["meetings"] == false => Some(Trouble::MeetingsOff),
            _ => None,
        }
    }

    /// The app of the call this recording is of, `Some(None)` if Hex names none.
    pub fn app(&self, id: &str) -> Option<Option<String>> {
        #[derive(Deserialize)]
        struct Started {
            app: Option<String>,
        }
        let manifest = fs::read(self.dir.join(id).join("manifest.json")).ok()?;
        serde_json::from_slice::<Started>(&manifest).ok().map(|s| s.app)
    }

    /// Whether Hex ends this recording by itself once the call is over. In doubt it does.
    pub fn ends(&self, id: &str) -> ending::Hex {
        let (Some(app), Ok(any), Ok(own)) = (self.app(id), self.setting(STOP_ANY), self.setting(STOP_OWN)) else {
            return ending::Hex::Any;
        };
        // It names the app of a call only if it found the call itself, and then it follows the app.
        match app {
            Some(_) if any || own => ending::Hex::Any,
            None if any => ending::Hex::Native,
            _ => ending::Hex::Never,
        }
    }

    pub fn set(&self, key: &str, on: bool) -> std::result::Result<(), String> {
        self.set_to(key, if on { "true" } else { "false" })
    }

    pub fn set_to(&self, key: &str, value: &str) -> std::result::Result<(), String> {
        self.call(&["settings", "set", key, value, "--json"]).map(|_| ()).map_err(|e| e.message)
    }

    pub fn call(&self, args: &[&str]) -> std::result::Result<Value, Refusal> {
        let refusal = |code: &str, message: String| Refusal { code: code.into(), message };
        let Some(cli) = self.cli() else {
            let hint = "Hex was not found. Install it (https://anoma.ly/hex) and open it once.";
            return Err(refusal("missing", hint.into()));
        };
        let (status, output) = run(Command::new(cli).args(args)).map_err(|e| match e.kind() {
            std::io::ErrorKind::TimedOut => refusal("silent", "Hex does not answer. Try again in a moment.".into()),
            _ => refusal("missing", format!("Hex could not be reached: {e}")),
        })?;
        let reply: Value = serde_json::from_slice(&output).unwrap_or_default();
        let detail = reply["message"].as_str().unwrap_or_default();
        let code = match reply["code"].as_str() {
            Some(code) => code,
            None if status.success() && reply["status"].is_string() => return Ok(reply),
            None if status.code() == Some(3) => "not-running",
            None => "",
        };
        let message = match code {
            "not-running" => NOT_RUNNING.into(),
            "feature-off" => "Meetings are turned off in Hex. Turn them on there under Meetings.".into(),
            "not-ready" => "Hex is not set up yet. Open Hex and finish the setup.".into(),
            "not-recording" => "Hex is not recording a meeting right now.".into(),
            "busy" => format!("Hex is busy. Try again in a moment. ({detail})"),
            "meeting-mismatch" => {
                "This recording is not the one Hex is making right now, so nothing was changed.".into()
            }
            _ if detail.is_empty() => "Hex gave no clear answer. An update of Hex may help.".into(),
            _ => format!("Hex reported an error: {detail}"),
        };
        Err(refusal(code, message))
    }

    /// Whether Hex still works on this recording. In doubt, it does.
    fn alive(&self, id: &str) -> bool {
        match self.call(&["status", "--json"]) {
            Ok(reply) => {
                let meeting = &reply["meeting"];
                meeting["state"] != "idle" && meeting["id"].as_str().is_none_or(|other| other == id)
            }
            Err(e) => e.code != "not-running",
        }
    }
}

fn run(command: &mut Command) -> std::io::Result<(ExitStatus, Vec<u8>)> {
    let command = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    ai::finish(command.spawn()?, PATIENCE)
}

#[derive(Debug, PartialEq)]
pub struct Refusal {
    pub code: String,
    pub message: String,
}

pub fn clean(s: &str) -> String {
    s.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

// Following the recording

#[derive(Deserialize)]
struct Manifest {
    status: String,
    title: Option<String>,
    title_source: Option<String>,
    created_at_ms: i64,
    error: Option<Value>,
    imported: Option<Value>,
    microphone: Option<Track>,
}

#[derive(Deserialize)]
struct Track {
    warning: Option<String>,
}

/// Reports every recording, no matter who started it, and its transcript. Never returns.
// ponytail: polling, one stat call per meeting and second, without a process. FSEvents only once there are thousands.
pub fn watch(hex: Hex, mut notify: impl FnMut(Event)) {
    let mut watcher = Watcher::new(hex);
    loop {
        watcher.pass(&mut notify);
        std::thread::sleep(POLL);
    }
}

type Stamp = (SystemTime, u64);

struct Watcher {
    hex: Hex,
    quiet: Duration,
    /// What the manifests said, with their modification time and size.
    known: HashMap<String, (Stamp, Recording)>,
    /// Recordings whose microphone Hex warns about.
    dead_mics: HashSet<String>,
    /// What was last told about the current recording.
    heard: Heard,
    /// When Hex was last asked about a quiet recording.
    asked: SystemTime,
    tail: Option<(String, Tail)>,
}

impl Watcher {
    fn new(hex: Hex) -> Self {
        Watcher {
            hex,
            quiet: QUIET,
            known: HashMap::new(),
            dead_mics: HashSet::new(),
            heard: Heard::default(),
            asked: UNIX_EPOCH,
            tail: None,
        }
    }

    fn pass(&mut self, notify: &mut impl FnMut(Event)) {
        // Unreadable for a moment does not mean that all recordings are gone.
        let Ok(entries) = fs::read_dir(&self.hex.dir).and_then(|e| e.collect::<std::io::Result<Vec<_>>>()) else {
            return;
        };
        let mut present = Vec::new();
        for entry in entries {
            let Ok(id) = entry.file_name().into_string() else { continue };
            present.push(id.clone());
            let path = entry.path().join("manifest.json");
            let Ok(meta) = fs::metadata(&path) else { continue };
            let stamp = (meta.modified().unwrap_or(UNIX_EPOCH), meta.len());
            if self.known.get(&id).is_some_and(|(s, _)| *s == stamp) {
                continue;
            }
            // Half written: the next pass tries again.
            if let Some((new, dead_mic)) = fs::read(&path).ok().and_then(|bytes| recording(&id, &bytes)) {
                if dead_mic && new.status.active() {
                    self.dead_mics.insert(id);
                }
                self.learn(stamp, new, notify);
            }
        }
        for id in self.known.keys().filter(|id| !present.contains(id)).cloned().collect::<Vec<_>>() {
            if let Some((_, old)) = self.known.remove(&id).filter(|(_, r)| r.status.active()) {
                let reason = "Hex discarded this recording, for example because nothing was said.";
                notify(Event::Changed(Recording { status: Status::Failed(reason.into()), ..old }));
            }
        }

        let newest = self.known.values().filter(|(_, r)| r.status.active()).max_by_key(|(_, r)| r.started_at_ms);
        let Some((stamp, current)) = newest.cloned() else {
            self.tail = None;
            return;
        };
        if self.tail.as_ref().is_none_or(|(id, _)| *id != current.id) {
            self.tail = Some((current.id.clone(), Tail::new(&self.hex.dir, &current.id)));
            self.heard = Heard::default();
        }
        if let Some((id, tail)) = &mut self.tail {
            if let Some(from) = tail.poll() {
                notify(Event::Lines { id: id.clone(), from, lines: tail.lines[from..].to_vec() });
            }
            let heard = Heard { dead_mic: self.dead_mics.contains(id), ..tail.heard };
            if std::mem::replace(&mut self.heard, heard) != heard {
                notify(Event::Heard { id: id.clone(), heard });
            }
        }
        // After a crash of Hex, the manifest claims to be recording until Hex starts again.
        if age(self.asked) >= self.quiet && age(last_write(&self.hex.dir.join(&current.id))) >= self.quiet {
            self.asked = SystemTime::now();
            if !self.hex.alive(&current.id) {
                let reason = "Hex quit during this recording. It finishes the transcript the next time it is opened.";
                self.learn(stamp, Recording { status: Status::Failed(reason.into()), ..current }, notify);
            }
        }
    }

    fn learn(&mut self, stamp: Stamp, new: Recording, notify: &mut impl FnMut(Event)) {
        let old = self.known.insert(new.id.clone(), (stamp, new.clone())).map(|(_, old)| old);
        // Old meetings are no news, not even if Hex renames them.
        let news = match &old {
            Some(old) => *old != new && (new.status.active() || old.status != new.status),
            None => new.status.active(),
        };
        if news {
            notify(Event::Changed(new));
        }
    }
}

/// The recording that is running, from a single look at the folder and without asking Hex. After a crash of Hex its
/// manifest still says so, but nothing is written anymore.
pub fn recording_now(dir: &Path) -> Option<Recording> {
    let day = Duration::from_secs(24 * 60 * 60);
    let running = fs::read_dir(dir).ok()?.flatten().filter_map(|entry| {
        let path = entry.path().join("manifest.json");
        if age(fs::metadata(&path).ok()?.modified().ok()?) > day {
            return None;
        }
        let (rec, _) = recording(entry.file_name().to_str()?, &fs::read(path).ok()?)?;
        (rec.status == Status::Recording).then_some(rec)
    });
    running.max_by_key(|r| r.started_at_ms).filter(|r| age(last_write(&dir.join(&r.id))) < QUIET)
}

fn age(time: SystemTime) -> Duration {
    time.elapsed().unwrap_or_default()
}

fn last_write(dir: &Path) -> SystemTime {
    let files = fs::read_dir(dir).into_iter().flatten().flatten();
    files.filter_map(|f| f.metadata().ok()?.modified().ok()).max().unwrap_or(UNIX_EPOCH)
}

/// The recording, and whether Hex warns about its microphone. `None` for anything that is not a recording, such as an
/// imported audio file.
fn recording(id: &str, manifest: &[u8]) -> Option<(Recording, bool)> {
    let m: Manifest = serde_json::from_slice(manifest).ok()?;
    if m.imported.is_some_and(|i| !i.is_null() && i != false) {
        return None;
    }
    let status = match m.status.as_str() {
        "starting" => Status::Starting,
        "recording" => Status::Recording,
        "transcribing" => Status::Transcribing,
        "complete" => Status::Finished,
        "interrupted" => Status::Failed("The recording was interrupted. Hex may still finish its transcript.".into()),
        _ => Status::Failed(match m.error.as_ref().and_then(Value::as_str) {
            Some(error) => format!("Hex could not finish this recording: {error}"),
            None => "Hex could not finish this recording.".into(),
        }),
    };
    let title = m.title.filter(|_| m.title_source.as_deref() != Some("default"));
    let title = title.map(|t| clean(&t)).filter(|t| !t.is_empty());
    let dead_mic = m.microphone.and_then(|t| t.warning).as_deref() == Some("digital_silence");
    Some((Recording { id: id.into(), title, started_at_ms: m.created_at_ms, status }, dead_mic))
}

// Live transcript

/// Reads the growing `transcript.rolling.ndjson`. Hex appends to it and now and then replaces it as a whole, for
/// example once it can tell the speakers apart.
struct Tail {
    path: PathBuf,
    /// Inode, modification time and size at the last look.
    seen: (u64, Option<SystemTime>, u64),
    /// Bytes read, always up to the end of a line, and the last few of them: if those are still there, nothing was
    /// rewritten.
    offset: u64,
    last: Vec<u8>,
    lines: Vec<Segment>,
    /// Who spoke from when to when, in the order it was written.
    spoken: Vec<(bool, i64, i64)>,
    heard: Heard,
}

impl Tail {
    fn new(dir: &Path, id: &str) -> Self {
        let path = dir.join(id).join("transcript.rolling.ndjson");
        Tail {
            path,
            seen: (0, None, 0),
            offset: 0,
            last: vec![],
            lines: vec![],
            spoken: vec![],
            heard: Heard::default(),
        }
    }

    /// The first line that is new or different, if there is one.
    fn poll(&mut self) -> Option<usize> {
        let mut file = File::open(&self.path).ok()?;
        let meta = file.metadata().ok()?;
        let seen = (meta.ino(), meta.modified().ok(), meta.len());
        if seen == self.seen {
            return None;
        }
        let mut read = |from: u64| {
            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(from)).ok()?;
            file.read_to_end(&mut bytes).ok()?;
            Some(bytes)
        };
        let known = self.offset - self.last.len() as u64;
        let mut bytes = if seen.0 == self.seen.0 && self.offset > 0 { read(known)? } else { vec![] };
        let appended = !self.last.is_empty() && bytes.starts_with(&self.last);
        if !appended {
            bytes = read(0)?;
        }
        self.seen = seen;
        // The last line may be half written.
        let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        if end == 0 {
            // Being rewritten right now: keep showing what was there, but read everything next time.
            (self.offset, self.last) = (0, vec![]);
            return None;
        }
        let (start, skip, mut lines) =
            if appended { (known, self.last.len(), self.lines.clone()) } else { (0, 0, vec![]) };
        if !appended {
            self.spoken.clear();
        }
        self.listen(&bytes[skip..end]);
        for line in parse(&bytes[skip..end]) {
            // Microphone and system arrive separately, so a line can belong before the last one.
            let at = lines.partition_point(|l| l.start_ms <= line.start_ms);
            lines.insert(at, line);
        }
        (0..).zip(&mut lines).for_each(|(seq, l)| l.seq = seq);
        self.offset = start + end as u64;
        self.last = bytes[end.saturating_sub(64)..end].to_vec();

        let same = |a: &Segment, b: &Segment| (a.start_ms, &a.key, &a.text) == (b.start_ms, &b.key, &b.text);
        let from = self.lines.iter().zip(&lines).take_while(|(a, b)| same(a, b)).count();
        let changed = from < self.lines.len().max(lines.len());
        self.lines = lines;
        changed.then_some(from)
    }

    /// Takes in new lines for `heard`, and how far Hex has got: it notes that for silence as well.
    fn listen(&mut self, ndjson: &[u8]) {
        #[derive(Deserialize)]
        struct Covered {
            covered_ms: Sides,
        }
        #[derive(Deserialize)]
        struct Sides {
            system: Option<i64>,
            microphone: Option<i64>,
        }
        for line in ndjson.split(|b| *b == b'\n') {
            if let Ok(line) = serde_json::from_slice::<hex::Line>(line) {
                if !line.text.trim().is_empty() {
                    let me = matches!(line.source, hex::Source::Microphone);
                    self.spoken.push((me, line.start_ms, line.end_ms));
                }
            } else if let Ok(Covered { covered_ms: c }) = serde_json::from_slice(line) {
                self.heard.until = self.heard.until.max(c.system.max(c.microphone).unwrap_or(0));
            }
        }
        let last = |of: bool| self.spoken.iter().filter(|s| s.0 == of).map(|s| s.2).max().unwrap_or(0);
        (self.heard.me, self.heard.others) = (last(true), last(false));
        let mut since: Vec<_> = self.spoken.iter().filter(|s| s.0 && s.1 >= self.heard.others).collect();
        since.sort_unstable_by_key(|s| s.1);
        self.heard.waits = since.windows(2).filter(|w| w[1].1 - w[0].2 >= WAIT).count();
    }
}

/// Skips whatever is no transcript line, such as Hex's notes on how far it got.
fn parse(ndjson: &[u8]) -> Vec<Segment> {
    let line = |bytes: &[u8]| {
        let line: hex::Line = serde_json::from_slice(bytes).ok()?;
        let (key, speaker) = match (line.source, line.speaker) {
            (hex::Source::Microphone, _) => (db::ME.into(), "Me".into()),
            (hex::Source::System, None) => (db::OTHERS.into(), "Others".into()),
            // This is what Hex calls them in the end, too.
            (hex::Source::System, Some(key)) => {
                let name = key.strip_prefix('s').map_or(key.clone(), |n| format!("Speaker {n}"));
                (key, name)
            }
        };
        let text = line.text.trim().to_owned();
        (!text.is_empty()).then_some(Segment { seq: 0, key, speaker, start_ms: line.start_ms, text })
    };
    ndjson.split(|b| *b == b'\n').filter_map(line).collect()
}

/// The transcript so far, in place of `db::transcript` for questions during the meeting. Version 0: its lines are
/// provisional, so never store references to them.
pub fn transcript(hex_dir: &Path, id: &str) -> Transcript {
    let mut tail = Tail::new(hex_dir, id);
    tail.poll();
    Transcript { lines: tail.lines, ..Transcript::default() }
}

// Notes

#[derive(Clone, Debug, PartialEq)]
pub struct Notes {
    pub html: String,
    /// As written during the meeting, if they were changed after the import.
    pub original: Option<String>,
    /// The summary does not know them in this form.
    pub changed: bool,
    /// Set by the user before there was a meeting.
    pub title: Option<String>,
    /// What they were when the recording began, if they were written for its event.
    pub prep: Option<String>,
}

/// Notes without a meeting, because the recording failed, was discarded, never started or is still running.
#[derive(Clone, Debug, PartialEq)]
pub struct Loose {
    pub id: String,
    pub title: Option<String>,
    pub day: String,
    /// `HH:MM`
    pub time: String,
    pub at_ms: i64,
    /// When Hex was last asked to record for them.
    pub tried_at_ms: Option<i64>,
    pub html: String,
    pub event: Option<Planned>,
}

/// The event notes were written for.
#[derive(Clone, Debug, PartialEq)]
pub struct Planned {
    pub id: String,
    pub title: String,
    pub start_ms: i64,
    pub end_ms: i64,
    /// Recordings they do not belong to, as the user said.
    pub not_for: Vec<String>,
}

const EVENT: &str = "event-";

/// The id of the notes for an event as long as no recording has taken them along.
pub fn event_notes(event: &str) -> String {
    format!("{EVENT}{event}")
}

/// These notes wait for the recording of an event. Unlike a draft, they only join one that is certain to be it.
pub fn is_event(id: &str) -> bool {
    event_of(id).is_some()
}

/// The event these notes wait for.
pub fn event_of(notes: &str) -> Option<&str> {
    notes.strip_prefix(EVENT)
}

/// A new id for notes that begin before Hex has given the recording one.
pub fn draft_id() -> String {
    format!("draft-{}", micros())
}

/// Now, as an id.
pub fn micros() -> i64 {
    age(UNIX_EPOCH).as_micros() as i64
}

pub fn is_draft(id: &str) -> bool {
    id.starts_with("draft-")
}

pub fn notes(conn: &Connection, id: &str) -> Result<Option<Notes>> {
    let sql = "SELECT html, original, html <> coalesce(used, ''), title, prep FROM notes WHERE id = ?1";
    let notes = |r: &rusqlite::Row| {
        Ok(Notes { html: r.get(0)?, original: r.get(1)?, changed: r.get(2)?, title: r.get(3)?, prep: r.get(4)? })
    };
    Ok(conn.query_row(sql, [id], notes).optional()?)
}

/// `id` is that of the recording, of the meeting or of a draft. On disk once this returns `Ok`; after an error, keep
/// the text and try again.
pub fn save_notes(conn: &Connection, id: &str, html: &str) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    trash::replaced(&tx, id)?;
    tx.execute(
        "INSERT INTO notes (id, html) VALUES (?1, ?2)
         ON CONFLICT (id) DO UPDATE SET html = excluded.html, original = coalesce(original,
             CASE WHEN html <> '' AND EXISTS (SELECT 1 FROM meetings WHERE meetings.id = ?1) THEN html END)
         WHERE html <> excluded.html",
        [id, html],
    )?;
    Ok(tx.commit()?)
}

/// Assigns a draft, along with its title, to the recording it was written for. `false`: there is no such draft, or
/// the recording already has notes; the draft then stays among the loose ones. Those of an event join them.
pub fn adopt_draft(conn: &Connection, draft: &str, id: &str) -> Result<bool> {
    assign(conn, draft, id, !is_draft(draft))
}

/// The same, where a draft can `join` the notes of the recording as well.
pub fn assign(conn: &Connection, draft: &str, id: &str, join: bool) -> Result<bool> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let adopted = match join {
        true => join_notes(&tx, draft, id)?,
        false => tx.execute("UPDATE OR IGNORE notes SET id = ?2 WHERE id = ?1", [draft, id])? > 0,
    };
    // Even if the text stays apart, there is to be no AI.
    gate::hand_over(&tx, draft, id)?;
    tx.commit()?;
    Ok(adopted)
}

/// The same for notes the user or their event assigns, also from a recording of it that failed. Their chats come along, and they go
/// above what the recording has already.
fn join_notes(tx: &Transaction, notes: &str, id: &str) -> Result<bool> {
    let text = |id: &str| -> Result<Option<String>> {
        Ok(tx.query_row("SELECT html FROM notes WHERE id = ?1", [id], |r| r.get(0)).optional()?)
    };
    let prep = text(notes)?;
    let found = prep.is_some();
    if let Some(prep) = prep {
        let html = text(id)?.filter(|own| !own.is_empty()).map(|own| summary::text_of(&prep).to_owned() + &own);
        let html = html.as_ref().unwrap_or(&prep);
        tx.execute("UPDATE notes SET prep = ?2, html = ?3 WHERE id = ?1", [notes, &prep, html])?;
        tx.execute(
            "UPDATE notes SET original = old.original, used = old.used,
                 title = coalesce(old.title, notes.title), folder_id = coalesce(old.folder_id, notes.folder_id)
             FROM notes AS old WHERE notes.id = ?1 AND old.id = ?2",
            [notes, id],
        )?;
        trash::replaced(tx, id)?;
        tx.execute("DELETE FROM notes WHERE id = ?1", [id])?;
        tx.execute("UPDATE notes SET id = ?2 WHERE id = ?1", [notes, id])?;
    }
    tx.execute("UPDATE chats SET meeting_id = ?2 WHERE meeting_id = ?1", [notes, id])?;
    Ok(found)
}

/// Records what these notes were written for, as it is in the calendar now. Without notes, nothing happens.
pub fn plan(conn: &Connection, notes: &str, event: &calendar::Event) -> Result<()> {
    let series = event.all_series().cloned().collect::<Vec<_>>().join("\n");
    let changed = conn.execute(
        "UPDATE notes SET event_id = ?2, event_title = ?3, event_start_ms = ?4, event_end_ms = ?5, event_series = ?6
         WHERE id = ?1
             AND (event_id, event_title, event_start_ms, event_end_ms, event_series) IS NOT (?2, ?3, ?4, ?5, ?6)",
        params![notes, event.id, event.title, event.start_ms, event.end_ms, series],
    )?;
    if changed > 0 {
        gate::follow(conn)?;
    }
    // It may have been turned off under the id of another copy.
    match gate::of_event(conn, event)? {
        Some(marked) if marked != notes => gate::hand_over(conn, &marked, notes),
        _ => Ok(()),
    }
}

/// The notes waiting for an event, whichever of its copies they were written for.
pub fn waiting_for(conn: &Connection, event: &calendar::Event) -> Result<Option<String>> {
    let mut q = conn.prepare("SELECT id, coalesce(event_id, substr(id, 7)) FROM notes WHERE id LIKE 'event-%'")?;
    let all = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let all: Vec<(String, String)> = all.collect::<rusqlite::Result<_>>()?;
    Ok(all.into_iter().find(|(_, of)| event.is(of)).map(|(id, _)| id))
}

/// The user said that these notes do not belong to this recording.
pub fn set_not_for(conn: &Connection, notes: &str, recording: &str) -> Result<()> {
    // One id per line.
    let sql = "UPDATE notes SET not_for = coalesce(not_for || char(10), '') || ?2 WHERE id = ?1";
    conn.execute(sql, [notes, recording])?;
    Ok(())
}

/// Prepares the notes for a recording about to start, or tried again; it is to land in `folder` and belong to `event`.
/// The folder may be gone by now.
pub fn begin(conn: &Connection, draft: &str, folder: Option<i64>, event: Option<&str>) -> Result<()> {
    conn.execute(
        "INSERT INTO notes (id, folder_id, event_id, tried_at_ms)
             VALUES (?1, (SELECT id FROM folders WHERE id = ?2), ?3, CAST(unixepoch('subsec') * 1000 AS INTEGER))
         ON CONFLICT (id) DO UPDATE SET created_at_ms = excluded.tried_at_ms, tried_at_ms = excluded.tried_at_ms,
             event_id = coalesce(event_id, excluded.event_id)",
        params![draft, folder, event],
    )?;
    gate::follow(conn)?;
    Ok(())
}

/// Notes belong to a recording that turns up this shortly after the attempt to start it, not to any later one.
pub const RECENT_MS: i64 = 60_000;

/// For a recording that turned up without Meety knowing whose it is, for example because it quit while Hex was still
/// starting: takes the draft it was asked to record for right before, if there is one.
pub fn adopt_recent(conn: &Connection, id: &str, started_at_ms: i64) -> Result<bool> {
    let sql = "SELECT id FROM notes WHERE id LIKE 'draft-%' AND abs(tried_at_ms - ?1) < ?2
               ORDER BY abs(tried_at_ms - ?1) LIMIT 1";
    let draft: Option<String> = conn.query_row(sql, [started_at_ms, RECENT_MS], |r| r.get(0)).optional()?;
    draft.map_or(Ok(false), |draft| adopt_draft(conn, &draft, id))
}

/// Changes between the notes and their other version: the original, or what replaced it.
pub fn swap_notes(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("UPDATE notes SET html = original, original = html WHERE id = ?1 AND original IS NOT NULL", [id])?;
    Ok(())
}

/// The current summary was made with these notes.
pub fn notes_used(conn: &Connection, id: &str, html: &str) -> Result<()> {
    conn.execute("UPDATE notes SET used = ?2 WHERE id = ?1", [id, html])?;
    Ok(())
}

/// Newest first.
pub fn loose_notes(conn: &Connection) -> Result<Vec<Loose>> {
    let mut q = conn.prepare(
        "SELECT id, title, at, html, strftime('%H:%M', at / 1000, 'unixepoch', 'localtime'),
             event_id, event_title, event_start_ms, event_end_ms, not_for, tried_at_ms
         FROM (SELECT *, CASE WHEN id LIKE 'event-%' THEN coalesce(event_start_ms, created_at_ms)
                   ELSE created_at_ms END AS at FROM notes)
         WHERE id NOT IN (SELECT id FROM meetings) ORDER BY at DESC, id DESC",
    )?;
    let mut rows = q.query([])?;
    let mut loose = Vec::new();
    while let Some(r) = rows.next()? {
        let html: String = r.get(3)?;
        if !summary::plain(&html).trim().is_empty() {
            let at_ms = r.get(2)?;
            loose.push(Loose {
                id: r.get(0)?,
                title: r.get(1)?,
                day: db::day_of(conn, at_ms)?,
                time: r.get(4)?,
                at_ms,
                tried_at_ms: r.get(10)?,
                html,
                event: match (r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?) {
                    (Some(id), Some(title), Some(start_ms), Some(end_ms)) => {
                        Some(Planned { id, title, start_ms, end_ms, not_for: db::split_lines(r.get(9)?) })
                    }
                    _ => None,
                },
            });
        }
    }
    Ok(loose)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::hex::tests::temp_dir;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in for the CLI: notes its arguments and answers with `reply`.
    pub fn fake(name: &str) -> Hex {
        let root = temp_dir(name);
        let cli = root.join("hex");
        let script = "#!/bin/sh\ncd \"$(dirname \"$0\")\" || exit\nfor a; do printf '%s|' \"$a\"; done >> args\n\
                      echo >> args\ncat reply\nexit $(cat code)\n";
        fs::write(&cli, script).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(root.join("meetings")).unwrap();
        Hex { dir: root.join("meetings"), cli: Cli::Instead(Some(cli)) }
    }

    #[test]
    fn takes_the_hex_that_was_chosen_and_nothing_else() {
        let fake = fake("live-choose");
        let cli = fake.cli().unwrap();
        let hex = Hex { cli: Cli::Installed(Arc::default()), ..fake.clone() };
        let copy = hex.clone();
        answer(&fake, 0, "something else 1.0");
        assert!(hex.choose(&cli).unwrap_err().contains("is not Hex"));
        assert!(hex.choose(Path::new("/nowhere/Hex.app")).is_err());
        assert_ne!(copy.cli(), Some(cli.clone()));
        answer(&fake, 0, "hex 1.0");
        assert_eq!(hex.choose(&cli), Ok(cli.clone()));
        assert_eq!(copy.cli(), Some(cli.clone()), "the reminders and the recorder use it, too");
        // The app stands for the command in it.
        let app = cli.with_file_name("My Hex.app");
        let inner = app.join("Contents/MacOS/hex");
        fs::create_dir_all(inner.parent().unwrap()).unwrap();
        fs::write(inner.with_file_name("reply"), "hex 1.0").unwrap();
        fs::write(inner.with_file_name("code"), "0").unwrap();
        fs::copy(&cli, &inner).unwrap();
        assert_eq!(hex.choose(&app), Ok(inner.clone()));
        // Gone again: back to looking for it.
        fs::remove_dir_all(&app).unwrap();
        assert_ne!(hex.cli(), Some(inner));
    }

    pub fn answer(hex: &Hex, code: i32, reply: &str) {
        let root = hex.dir.parent().unwrap();
        fs::write(root.join("reply"), reply).unwrap();
        fs::write(root.join("code"), code.to_string()).unwrap();
        fs::write(root.join("args"), "").unwrap();
    }

    pub fn asked(hex: &Hex) -> String {
        fs::read_to_string(hex.dir.parent().unwrap().join("args")).unwrap()
    }

    fn manifest(hex: &Hex, id: &str, status: &str) {
        fs::create_dir_all(hex.dir.join(id)).unwrap();
        let json = format!(r#"{{"id":"{id}","status":"{status}","title":"Beet {status}","created_at_ms":5}}"#);
        fs::write(hex.dir.join(id).join("manifest.json"), json).unwrap();
    }

    fn line(source: &str, start: i64, text: &str) -> String {
        format!("{{\"source\":\"{source}\",\"start_ms\":{start},\"end_ms\":{start},\"text\":\"{text}\"}}\n")
    }

    fn append(path: &Path, text: &str) {
        fs::OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn starts_and_stops_only_the_named_recording() {
        let hex = fake("steuern");
        answer(&hex, 0, r#"{"version":6,"status":"done","changed":true,"id":"7-1","message":"x"}"#);
        assert_eq!(hex.start(Some(" --Beet\n planen ")), Ok(Some("7-1".into())));
        assert_eq!(asked(&hex), "meetings|record|--json|--title=--Beet planen|\n");
        assert_eq!(hex.start(Some(" ")), Ok(Some("7-1".into())));
        assert!(asked(&hex).ends_with("\nmeetings|record|--json|\n"));

        answer(&hex, 0, r#"{"version":6,"status":"done","changed":true}"#);
        assert_eq!(hex.start(None), Ok(None), "still starting");
        assert_eq!(hex.stop("7-1"), Ok(()));
        assert!(asked(&hex).ends_with("\nmeetings|stop|--json|--id=7-1|\n"));
        answer(&hex, 0, "{}");
        assert!(hex.stop("").is_err());
        assert_eq!(asked(&hex), "", "without an id, Hex would stop any recording");

        let refused = |code, reply: &str| {
            answer(&hex, code, reply);
            hex.start(None).unwrap_err()
        };
        assert!(refused(0, r#"{"status":"done","changed":false,"id":"8-1"}"#).contains("already recording"));
        assert!(refused(3, "").contains("not running"));
        assert!(refused(1, r#"{"status":"error","code":"not-running"}"#).contains("not running"));
        assert!(refused(1, r#"{"status":"error","code":"feature-off","message":"x"}"#).contains("turned off"));
        assert!(refused(1, r#"{"status":"error","code":"busy","message":"still going"}"#).contains("still going"));
        assert!(refused(1, r#"{"status":"error","code":"new","message":"why"}"#).contains("why"));
        assert!(refused(0, "nonsense").contains("no clear answer"));
        let missing = Hex { cli: Cli::Instead(None), ..hex.clone() };
        assert!(missing.start(None).unwrap_err().contains("not found"));
    }

    #[test]
    fn the_next_recording_begins_as_soon_as_hex_is_free() {
        let hex = fake("naht");
        answer(&hex, 1, r#"{"status":"error","code":"busy","message":"still transcribing"}"#);
        let root = hex.dir.parent().unwrap().to_owned();
        let free = std::thread::spawn(move || {
            // On a busy computer the first request alone takes longer than any fixed wait.
            while fs::read_to_string(root.join("args")).unwrap().is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(200));
            for (file, text) in [("code", "0"), ("reply", r#"{"status":"done","changed":true,"id":"7-2"}"#)] {
                fs::write(root.join("new"), text).unwrap();
                fs::rename(root.join("new"), root.join(file)).unwrap();
            }
        });
        // In between, the old reply with the new code is still a refusal.
        assert_eq!(hex.start(None), Ok(Some("7-2".into())));
        free.join().unwrap();
        assert!(asked(&hex).lines().count() > 1);
    }

    /// One pass; events as "id status" or "id from: texts".
    #[test]
    fn knows_whether_hex_sends_transcripts_elsewhere() {
        let hex = fake("woanders");
        for (value, sends) in [("opencode", Some(true)), ("mac", Some(false)), ("off", Some(false)), ("new", None)] {
            answer(
                &hex,
                0,
                &format!(r#"{{"status":"settings","settings":[{{"key":"meetings.summaries","value":"{value}"}}]}}"#),
            );
            assert_eq!((hex.sends(), hex.sends_elsewhere().is_some()), (sends, sends == Some(true)), "{value}");
        }
        answer(&hex, 1, "");
        assert!(hex.sends().is_none() && hex.sends_elsewhere().is_none(), "nothing is claimed without an answer");
    }

    #[test]
    fn says_only_what_is_certain() {
        let hex = fake("bereit");
        let trouble = |code, reply: &str| {
            answer(&hex, code, reply);
            hex.trouble()
        };
        assert_eq!(trouble(0, r#"{"status":"status","features":{"meetings":true}}"#), None);
        assert_eq!(trouble(0, r#"{"status":"status","features":{"meetings":false}}"#), Some(Trouble::MeetingsOff));
        assert_eq!(trouble(3, ""), Some(Trouble::NotRunning));
        for unclear in [(0, r#"{"status":"status"}"#), (0, "nonsense"), (1, r#"{"status":"error","code":"new"}"#)] {
            assert_eq!(trouble(unclear.0, unclear.1), None);
        }
        assert_eq!(Hex { cli: Cli::Instead(None), ..hex.clone() }.trouble(), None);
    }

    #[test]
    fn leaves_the_microphone_out_of_the_named_recording() {
        let hex = fake("mikrofon");
        answer(&hex, 2, "");
        assert!(!hex.can_mute(), "a Hex from before this command");
        answer(&hex, 0, r#"{"status":"done","changed":true}"#);
        assert!(hex.can_mute());
        assert_eq!((hex.mute("7-1", true), hex.mute("7-1", false)), (Ok(()), Ok(())));
        assert!(asked(&hex).ends_with("\nmeetings|mute|--json|--id=7-1|\nmeetings|unmute|--json|--id=7-1|\n"));
        answer(&hex, 1, r#"{"status":"error","code":"disabled","message":"x"}"#);
        assert!(hex.mute("7-1", true).unwrap_err().message.contains("under Labs"));

        let status = |meeting: &str| {
            answer(&hex, 0, &format!(r#"{{"status":"ready","meeting":{meeting}}}"#));
            hex.muted("7-1").unwrap()
        };
        assert_eq!(status(r#"{"state":"recording","id":"7-1","microphone_muted":true}"#), Some(true));
        assert_eq!(status(r#"{"state":"recording","id":"7-1"}"#), None, "its switch in Labs is off");
        assert_eq!(status(r#"{"state":"recording","id":"8-1","microphone_muted":true}"#), None, "another recording");
    }

    fn pass(w: &mut Watcher) -> Vec<String> {
        let mut out = Vec::new();
        w.pass(&mut |event| {
            out.push(match event {
                Event::Changed(r) => match r.status {
                    Status::Failed(why) => format!("{} Failed: {why}", r.id),
                    status => format!("{} {status:?}", r.id),
                },
                Event::Lines { id, from, lines } => {
                    let texts: Vec<_> = lines.iter().map(|l| l.text.as_str()).collect();
                    format!("{id} {from}: {}", texts.join(","))
                }
                Event::Heard { .. } => return,
            })
        });
        out
    }

    #[test]
    fn a_hex_that_hangs_is_given_up_on() {
        let hex = fake("haengt");
        let cli = hex.cli().unwrap();
        // What it started keeps the output open.
        fs::write(cli.with_extension("new"), "#!/bin/sh\nsleep 9 &\nsleep 9\n").unwrap();
        fs::set_permissions(cli.with_extension("new"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(cli.with_extension("new"), &cli).unwrap();
        let start = std::time::Instant::now();
        assert!(hex.start(None).unwrap_err().contains("does not answer"));
        assert!(!hex.can_mute());
        assert!(start.elapsed() < PATIENCE * 3, "{:?}", start.elapsed());
    }

    #[test]
    fn follows_recordings_started_anywhere() {
        let hex = fake("folgen");
        answer(&hex, 3, "");
        for (id, status) in [("old", "complete"), ("bad", "failed")] {
            manifest(&hex, id, status);
        }
        let mut w = Watcher::new(hex.clone());
        assert!(pass(&mut w).is_empty(), "idle");
        manifest(&hex, "a", "starting");
        assert_eq!(pass(&mut w), ["a Starting"]);
        manifest(&hex, "a", "recording");
        append(&hex.dir.join("a/transcript.rolling.ndjson"), &line("system", 1, "eins"));
        assert_eq!(pass(&mut w), ["a Recording", "a 0: eins"]);
        assert!(pass(&mut w).is_empty());
        fs::write(hex.dir.join("a/manifest.json"), "{\"status\":").unwrap();
        assert!(pass(&mut w).is_empty(), "half written");
        manifest(&hex, "a", "transcribing");
        assert_eq!(pass(&mut w), ["a Transcribing"]);
        manifest(&hex, "a", "complete");
        assert_eq!(pass(&mut w), ["a Finished"]);
        fs::remove_dir_all(hex.dir.join("a")).unwrap();
        assert!(pass(&mut w).is_empty(), "an old meeting was deleted");

        manifest(&hex, "b", "recording");
        pass(&mut w);
        fs::remove_dir_all(hex.dir.join("b")).unwrap();
        assert!(pass(&mut w)[0].starts_with("b Failed: Hex discarded"));
        assert_eq!(asked(&hex), "", "all of this without starting a process");
    }

    #[test]
    fn notices_that_hex_quit_during_a_recording() {
        let hex = fake("absturz");
        manifest(&hex, "a", "recording");
        let mut w = Watcher::new(hex.clone());
        w.quiet = Duration::ZERO;
        for (code, reply) in [
            (0, r#"{"status":"status","meeting":{"state":"recording","id":"a"}}"#),
            (0, r#"{"status":"status","meeting":{"state":"transcribing","id":null}}"#),
            (1, "no answer in time"),
        ] {
            answer(&hex, code, reply);
            assert!(!pass(&mut w).iter().any(|e| e.contains("Failed")), "{reply}");
            assert_eq!(asked(&hex), "status|--json|\n");
        }
        answer(&hex, 3, "");
        assert!(pass(&mut w)[0].starts_with("a Failed: Hex quit"));
        assert!(pass(&mut w).is_empty(), "said once");
        manifest(&hex, "a", "transcribing");
        answer(&hex, 0, r#"{"status":"status","meeting":{"state":"transcribing","id":null}}"#);
        assert_eq!(pass(&mut w), ["a Transcribing"], "Hex is back and finishes it");
    }

    #[test]
    fn tells_who_is_missing_from_who_is_only_silent() {
        const MIN: i64 = MINUTE;
        let now = |until: i64, me: i64, others: i64, waits| Heard {
            until: until * MIN,
            me: me * MIN,
            others: others * MIN,
            waits,
            dead_mic: false,
        };
        let missing = |h: Heard, left_out: i64| h.missing(left_out * MIN).map(|(who, ms)| (who, ms / MIN));
        assert_eq!(missing(Heard::default(), 0), None);
        assert_eq!(missing(now(4, 4, 0, 9), 0), None);
        assert_eq!(missing(now(6, 6, 0, 2), 0), None, "I am giving a talk");
        assert_eq!(missing(now(6, 6, 0, 3), 0), Some((Missing::Others, 6)));
        assert_eq!(missing(now(30, 30, 24, 3), 0), Some((Missing::Others, 6)), "gone in the middle of it");
        assert_eq!(missing(now(9, 0, 0, 0), 0), None, "waiting for the others to join");
        assert_eq!(missing(now(10, 0, 0, 0), 0), Some((Missing::Everyone, 10)));
        assert_eq!(missing(now(40, 30, 29, 0), 0), Some((Missing::Everyone, 10)));
        assert_eq!(missing(now(10, 0, 10, 0), 0), Some((Missing::Me, 10)), "never said hello");
        assert_eq!(missing(now(24, 10, 24, 0), 0), None, "I am listening");
        assert_eq!(missing(now(25, 10, 25, 0), 0), Some((Missing::Me, 15)));
        assert_eq!(missing(now(40, 10, 40, 0), 40), None, "left out on purpose");
        assert_eq!(missing(now(54, 10, 54, 0), 40), None, "and only just back");
        assert_eq!(missing(now(40, 10, 20, 0), 40), None, "a break");
        let dead = |h| Heard { dead_mic: true, ..h };
        assert_eq!(missing(dead(now(1, 0, 1, 0)), 0), Some((Missing::Me, 1)), "Hex knows it first");
        assert_eq!(missing(dead(now(9, 8, 9, 0)), 0), None, "the warning stays in the manifest, the sound is back");
    }

    #[test]
    fn hears_as_far_as_hex_has_got() {
        let hex = fake("gehoert");
        let dir = hex.dir.join("a");
        let path = dir.join("transcript.rolling.ndjson");
        let says = |source: &str, start: i64, end: i64| {
            format!("{{\"source\":\"{source}\",\"start_ms\":{start},\"end_ms\":{end},\"text\":\"Beet\"}}\n")
        };
        let covered = |ms: &str| format!("{{\"covered_ms\":{{\"system\":{ms},\"microphone\":90000}}}}\n");
        manifest(&hex, "a", "recording");
        let mut w = Watcher::new(hex.clone());
        pass(&mut w);
        append(&path, &(covered("null") + &says("system", 0, 2000) + &says("microphone", 3000, 9000)));
        pass(&mut w);
        let heard = Heard { until: 90_000, me: 9000, others: 2000, waits: 0, dead_mic: false };
        assert_eq!(w.heard, heard);
        // 8 seconds after the end of the line before, then right away.
        append(&path, &(says("microphone", 17_000, 20_000) + &says("microphone", 21_000, 30_000)));
        pass(&mut w);
        assert_eq!(w.heard, Heard { me: 30_000, waits: 1, ..heard });
        append(&path, &covered("120000"));
        pass(&mut w);
        assert_eq!(w.heard.until, 120_000, "silence is news too, without any line");
        append(&path, &says("system", 31_000, 32_000));
        pass(&mut w);
        assert_eq!((w.heard.others, w.heard.waits), (32_000, 0));

        let json = r#"{"status":"recording","created_at_ms":5,"microphone":{"warning":"digital_silence"}}"#;
        fs::write(dir.join("manifest.json"), json).unwrap();
        pass(&mut w);
        assert!(w.heard.dead_mic);
        manifest(&hex, "b", "recording");
        let json = r#"{"status":"recording","created_at_ms":6}"#;
        fs::write(hex.dir.join("b/manifest.json"), json).unwrap();
        pass(&mut w);
        assert_eq!(w.heard, Heard::default(), "another recording");
    }

    #[test]
    fn reads_only_what_is_new_and_survives_rewriting() {
        let dir = temp_dir("mitlesen");
        fs::create_dir(dir.join("a")).unwrap();
        let path = dir.join("a/transcript.rolling.ndjson");
        let mut t = Tail::new(&dir, "a");
        let texts = |t: &Tail| t.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join(",");
        assert_eq!(t.poll(), None, "no file yet");
        let covered = "{\"covered_ms\":{\"system\":9,\"microphone\":9}}\n";
        append(&path, &format!("{covered}{}{}", line("system", 10, "eins"), line("system", 30, "drei")));
        assert_eq!(t.poll(), Some(0));
        assert_eq!(t.poll(), None);

        let (four, five) = (line("microphone", 40, "vier ä"), line("system", 20, "zwei"));
        // Cut in the middle of a character.
        let cut = four.find('ä').unwrap() + 1;
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(&four.as_bytes()[..cut]).unwrap();
        assert_eq!(t.poll(), None, "half a line");
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(&four.as_bytes()[cut..]).unwrap();
        assert_eq!(t.poll(), Some(2));
        append(&path, &five);
        assert_eq!(t.poll(), Some(1), "belongs further up");
        assert_eq!(texts(&t), "eins,zwei,drei,vier ä");
        assert_eq!(t.lines.iter().map(|l| l.seq).collect::<Vec<_>>(), [0, 1, 2, 3]);

        // Replaced as a whole, with the speakers told apart and the same text otherwise.
        let new = line("system", 10, "eins") + &line("system", 20, "zwei").replace('}', ",\"speaker\":\"s2\"}");
        fs::write(dir.join("new"), &new).unwrap();
        fs::rename(dir.join("new"), &path).unwrap();
        assert_eq!(t.poll(), Some(1));
        assert_eq!((texts(&t).as_str(), t.lines[1].speaker.as_str()), ("eins,zwei", "Speaker 2"));
        // Rewritten in place: first empty, then longer than before.
        fs::write(&path, "").unwrap();
        assert_eq!(t.poll(), None);
        assert_eq!(texts(&t), "eins,zwei", "nothing flickers");
        fs::write(&path, line("microphone", 1, "ganz neu") + &new + &new).unwrap();
        assert_eq!(t.poll(), Some(0));
        assert_eq!(t.lines.len(), 5);
        assert_eq!(transcript(&dir, "a").lines.len(), 5);
        assert!(transcript(&dir, "none").lines.is_empty());
    }

    #[test]
    fn notes_find_their_meeting_and_are_never_lost() {
        let dir = temp_dir("notizen");
        let mut conn = db::open(&dir).unwrap();
        let draft = draft_id();
        save_notes(&conn, &draft, "<p>eins</p>").unwrap();
        db::rename_meeting(&mut conn, &draft, "Mein Titel").unwrap();
        // The app crashes here.
        conn = db::open(&dir).unwrap();
        assert_eq!(loose_notes(&conn).unwrap()[0].title.as_deref(), Some("Mein Titel"));
        assert!(adopt_draft(&conn, &draft, "m1").unwrap());
        save_notes(&conn, "m1", "<p>eins zwei</p>").unwrap();
        save_notes(&conn, "lost", "<p>verworfen</p>").unwrap();
        save_notes(&conn, "blank", "<p></p>").unwrap();
        save_notes(&conn, "draft-2", "<p>anderer Entwurf</p>").unwrap();
        assert!(!adopt_draft(&conn, "draft-2", "m1").unwrap(), "never replaces notes");

        db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
        assert_eq!(db::meetings(&conn).unwrap()[0].title, "Mein Titel");
        let get = |c: &Connection| notes(c, "m1").unwrap().unwrap();
        assert_eq!(
            get(&conn),
            Notes { html: "<p>eins zwei</p>".into(), original: None, changed: true, title: None, prep: None }
        );
        for html in ["<p>eins zwei</p>", "<p>später</p>", "<p>noch später</p>"] {
            save_notes(&conn, "m1", html).unwrap();
        }
        let original = Some("<p>eins zwei</p>".to_owned());
        assert_eq!(
            get(&conn),
            Notes { html: "<p>noch später</p>".into(), original, changed: true, title: None, prep: None }
        );
        // A title removed later does not come back with the next import.
        db::rename_meeting(&mut conn, "m1", "").unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
        assert_ne!(db::meetings(&conn).unwrap()[0].title, "Mein Titel");
        let mut loose: Vec<_> = loose_notes(&conn).unwrap().into_iter().map(|l| l.id).collect();
        loose.sort();
        assert_eq!(loose, ["draft-2", "lost"]);
    }
}
