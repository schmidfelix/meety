//! OpenCode: calls the installed `opencode` CLI as a pure text function, with a model of the user's choice.
//!
//! It can't answer without keeping the conversation in its database. So it gets folders of Meety's own, where it is
//! signed in on its own as well, and each conversation is deleted right after the call. Nothing of the user's own setup
//! counts there. What a transcript could still talk the AI into was tried out with OpenCode 2.6.7: `live_closed` does it
//! again after updates.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs};

use serde_json::{Value, json};

use crate::ai::{self, Account, End, Event, Mcp, Problem, Reader, Request, Step, Which, with_detail};
use crate::mcp;

/// It only passes on whole passages, so it is silent while the AI thinks and writes.
const PATIENCE: Duration = Duration::from_secs(10 * 60);
const SHORT: Duration = Duration::from_secs(30);
/// It would try again without end. The third time, Meety does the waiting.
const RETRIES: u32 = 3;
/// It starts Claude Code with access to files. Whoever wants Claude can choose it in Meety.
const CLAUDE: &str = "claude-agent/";
/// These need no account.
pub const FREE: &str = "opencode/";

fn say(problem: Problem) -> String {
    problem.of(Which::OpenCode)
}

fn folder() -> PathBuf {
    ai::place("opencode")
}

/// Where it keeps what, all of it apart from the user's.
fn places(folder: &Path) -> [(&'static str, PathBuf); 4] {
    [
        ("XDG_DATA_HOME", folder.join("data")),
        ("XDG_CONFIG_HOME", folder.join("config")),
        ("XDG_CACHE_HOME", folder.join("cache")),
        ("XDG_STATE_HOME", folder.join("state")),
    ]
}

/// What the user has to enter in Terminal once. `None` without the CLI.
pub fn login_command() -> Option<String> {
    let quoted = |path: PathBuf| format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
    let places = places(&folder()).map(|(name, path)| format!("{name}={} ", quoted(path))).concat();
    Some(format!("{places}{} auth login --standalone", quoted(ai::find_cli("opencode")?)))
}

fn bare(folder: &Path) -> Result<Command, String> {
    let exe = ai::find_cli("opencode")
        .ok_or_else(|| say(Problem::Missing) + " Install OpenCode (https://opencode.ai) and sign in for Meety once.")?;
    let (home, empty) = (folder.join("home"), folder.join("empty"));
    let made = [&home, &empty].into_iter().try_for_each(fs::create_dir_all);
    made.map_err(|e| format!("{}: {e}", say(Problem::NoStart)))?;
    let mut c = Command::new(exe);
    c.current_dir(empty)
        // Empty environment: no keys of other accounts.
        .env_clear()
        .envs(env::var_os("TMPDIR").map(|dir| ("TMPDIR", dir)))
        .env("HOME", home)
        .envs(places(folder))
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("OPENCODE_CONFIG_PROJECT_DISABLE", "1")
        .env("OPENCODE_DISABLE_CLAUDE_CODE", "1");
    Ok(c)
}

/// All of its commands that take a moment. A server the user may have running does not count: it has their settings.
fn short(folder: &Path, args: &[&str]) -> Result<(Option<i32>, String), String> {
    let mut command = bare(folder)?;
    command.args(args).arg("--standalone");
    let mut said = String::new();
    let end = ai::talk(command, String::new(), SHORT, &AtomicBool::new(false), |line| {
        said += line;
        said.push('\n');
        None::<()>
    });
    match end {
        End::Quit(Some(0), _) => Ok((Some(0), said)),
        End::Quit(code, detail) => Ok((code, said + &detail)),
        End::NoStart(e) => Err(format!("{}: {e}", say(Problem::NoStart))),
        End::Done(()) | End::Cancelled | End::Silent => Err("OpenCode did not answer.".into()),
    }
}

/// An older one would skip over the settings that close it, and nobody knows what a later one makes of them.
fn check_version(folder: &Path) -> Result<(), String> {
    let (_, said) = short(folder, &["--version"])?;
    if is_known(&said) {
        return Ok(());
    }
    let hint = say(Problem::NoStart) + ". Meety needs version 2.6 or a later 2.x, so please update OpenCode or Meety.";
    Err(with_detail(hint, said.lines().next().unwrap_or_default()))
}

fn is_known(version: &str) -> bool {
    let number = version.split_whitespace().last().unwrap_or_default().trim_start_matches('v');
    let mut parts = number.split('.').map(|n| n.parse::<u32>().ok());
    matches!((parts.next(), parts.next()), (Some(Some(2)), Some(Some(6..))))
}

/// Everything is forbidden, then what the request needs is allowed: the last rule that fits counts.
fn config(req: &Request, model: &str) -> String {
    let rule = |action: &str, resource: &str, effect: &str| json!({ "action": action, "resource": resource, "effect": effect });
    let provider = model.split('/').next().unwrap_or_default();
    let mut policies: Vec<Value> = ["provider.use", "mcp.use", "skill.use", "plugin.use", "websearch.use"]
        .map(|action| rule(action, "*", "deny"))
        .into();
    policies.push(rule("provider.use", provider, "allow"));
    let mut permissions = vec![rule("*", "*", "deny")];
    let (mut system, mut servers) = (req.system.to_owned(), json!({}));
    if let Some((mcp, server)) = req.mcp.as_ref().and_then(|mcp| Some((mcp, mcp.server()?))) {
        policies.push(rule("mcp.use", "meety", "allow"));
        permissions.extend(mcp.own_tools().map(|tool| rule(&format!("meety_{tool}"), "*", "allow")));
        let command: Vec<_> = std::iter::once(&server.command).chain(&server.args).collect();
        servers =
            json!({ "meety": { "type": "local", "codemode": false, "command": command, "environment": server.env } });
        system = format!("{system}\n{}", mcp::INSTRUCTIONS);
    }
    let config = json!({
        "model": model,
        "default_agent": "meety",
        "update": "disable",
        "share": "disabled",
        "snapshots": false,
        "automations": false,
        "lsp": false,
        "formatter": false,
        "compaction": { "auto": false },
        "permissions": [rule("*", "*", "deny")],
        "policies": policies,
        "agents": { "meety": { "mode": "primary", "system": system, "permissions": permissions } },
        "mcp": { "servers": servers },
    });
    without_places(&config.to_string())
}

/// Everywhere in its configuration, `{file:/path}` stands for what is in the file, even within a text. The title of a
/// meeting could have it read any file.
fn without_places(json: &str) -> String {
    json.replace("{file:", "\\u007bfile:").replace("{env:", "\\u007benv:")
}

pub fn run(req: &Request, model: &str, cancel: &AtomicBool, on_event: &mut dyn FnMut(Event)) -> Result<String, String> {
    let folder = folder();
    if !model.contains('/') || model.starts_with(CLAUDE) {
        return Err(say(Problem::NoModel) + " Choose one in the settings.");
    }
    check_version(&folder)?;
    if !model.starts_with(FREE) && !signed_in(&folder)? {
        return Err(signed_out(""));
    }
    // OpenCode would answer without the search and not say so.
    if let Some(server) = req.mcp.as_ref().and_then(Mcp::server) {
        check_search(&server, cancel)?;
    }
    let config = config(req, model);
    run_in(&folder, &config, req, model, cancel, on_event)
}

fn check_search(server: &ai::Server, cancel: &AtomicBool) -> Result<(), String> {
    let mut command = Command::new(&server.command);
    command.args(&server.args).envs(&server.env);
    let hello = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string() + "\n";
    match ai::talk(command, hello, SHORT, cancel, |_| Some(())) {
        End::Done(()) => Ok(()),
        End::Cancelled => Err(ai::CANCELLED.into()),
        _ => Err("OpenCode could not start the meeting search.".into()),
    }
}

fn run_in(
    folder: &Path,
    config: &str,
    req: &Request,
    model: &str,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<String, String> {
    // Not every model knows how to think less. That is known before anything is sent.
    let mut variant = format!("#{}", req.effort);
    loop {
        let session = Session::begin(folder)?;
        let mut command = bare(folder)?;
        command
            .env("OPENCODE_CONFIG_CONTENT", config)
            .args(["run", "--standalone", "--format", "json", "--title", "meety"])
            .args(["--session", &session.id, "--model", &format!("{model}{variant}")]);
        let result = ai::ask(Which::OpenCode, command, req.input, PATIENCE, cancel, &mut Lines::default(), on_event);
        drop(session);
        match result {
            Err(e) if e.contains(NO_VARIANT) && !variant.is_empty() => variant.clear(),
            result => return result,
        }
    }
}

const NO_VARIANT: &str = "Variant unavailable";

/// A conversation in the database of OpenCode, for as long as the call takes. A file with its name says that it is
/// there, before it is, so that whatever a crash leaves behind is deleted at the next start.
struct Session<'a> {
    folder: &'a Path,
    id: String,
}

fn open(folder: &Path) -> PathBuf {
    folder.join("open")
}

impl<'a> Session<'a> {
    fn begin(folder: &'a Path) -> Result<Self, String> {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let id = format!("ses_meety{now:x}{}", NUMBER.fetch_add(1, Ordering::Relaxed));
        fs::create_dir_all(open(folder))
            .and_then(|()| fs::write(open(folder).join(&id), ""))
            .map_err(|e| format!("{}: {e}", say(Problem::NoStart)))?;
        Ok(Session { folder, id })
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if let Err(e) = forget(self.folder, &self.id) {
            // Without its text. The next start tries again.
            eprintln!("Cannot delete the conversation {} from OpenCode yet: {e}", self.id);
        }
    }
}

fn forget(folder: &Path, id: &str) -> Result<(), String> {
    let (code, said) = short(folder, &["session", "delete", id])?;
    // It may have ended before there was one.
    if code != Some(0) && !said.to_lowercase().contains("not found") {
        return Err(said.trim().chars().take(300).collect());
    }
    fs::remove_file(open(folder).join(id)).map_err(|e| e.to_string())
}

/// At the start of the app: what a crash or quitting left behind.
pub fn tidy() {
    tidy_in(&folder());
}

fn tidy_in(folder: &Path) {
    for left in fs::read_dir(open(folder)).into_iter().flatten().flatten() {
        let id = left.file_name().to_string_lossy().into_owned();
        if let Err(e) = forget(folder, &id) {
            eprintln!("Cannot delete the conversation {id} from OpenCode yet: {e}");
        }
    }
}

/// Reads what it says while it works. That it is done, it only says by ending.
#[derive(Default)]
struct Lines {
    answer: String,
    retries: u32,
}

impl Reader for Lines {
    fn line(&mut self, line: &str) -> Step {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return Step::Skip };
        match v["type"].as_str().unwrap_or_default() {
            // Only the last step has the answer.
            "step_start" => {
                self.answer.clear();
                Step::Skip
            }
            "text" => {
                self.answer += v["part"]["text"].as_str().unwrap_or_default();
                Step::Event(Event::Delta(v["part"]["text"].as_str().unwrap_or_default().into()))
            }
            "tool_use" => {
                let tool = v["part"]["tool"].as_str().unwrap_or_default();
                let tool = tool.strip_prefix("meety_").unwrap_or(tool);
                Step::Event(Event::Tool(format!("{}{tool}", Mcp::OWN)))
            }
            "retry" => {
                self.retries += 1;
                if self.retries < RETRIES { Step::Skip } else { Step::Done(Err(message(&v["error"]))) }
            }
            "error" => Step::Done(Err(message(&v["error"]))),
            _ => Step::Skip,
        }
    }

    fn end(&mut self, code: Option<i32>, detail: &str) -> Result<String, String> {
        let detail = detail.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default().trim();
        match code {
            Some(0) if self.answer.trim().is_empty() => Err(say(Problem::Empty)),
            Some(0) => Ok(std::mem::take(&mut self.answer)),
            _ if detail.contains("Unrecognized flag") => {
                Err(with_detail(say(Problem::NoStart) + ". Meety needs a newer version, so please update it.", detail))
            }
            _ => Err(with_detail("OpenCode quit unexpectedly.".into(), detail)),
        }
    }
}

fn signed_out(detail: &str) -> String {
    let command = login_command().unwrap_or_default();
    with_detail(format!("{} Enter this in Terminal and try again: {command}", say(Problem::SignedOut)), detail)
}

fn message(error: &Value) -> String {
    let (kind, said) = (error["type"].as_str().unwrap_or_default(), error["message"].as_str().unwrap_or_default());
    let short: String = said.trim().chars().take(300).collect();
    let low = said.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
    let hint = match kind {
        _ if said.contains(NO_VARIANT) => String::new(),
        "provider.auth" => return signed_out(&short),
        "provider.quota" | "provider.go-limit" | "provider.rate-limit" => say(Problem::Limit),
        "provider.budget-limit" => say(Problem::Account),
        "provider.transport" => say(Problem::Offline) + " Check your internet connection.",
        "provider.internal" => say(Problem::Overloaded) + " Try again later.",
        "provider.no-route" => {
            say(Problem::NoModel) + " Choose another one in the settings, or sign in to the company it comes from."
        }
        "output-limit" => say(Problem::CutOff),
        _ if has(&["context window", "context length", "too long", "too many tokens"]) => say(Problem::TooLong),
        _ if has(&["content policy", "content_filter", "content filter"]) => say(Problem::Declined),
        _ if low.contains("model") && has(&["not exist", "not found", "not supported"]) => say(Problem::NoModel),
        _ => "OpenCode reported an error.".into(),
    };
    with_detail(hint, &short)
}

pub fn is_installed() -> bool {
    ai::find_cli("opencode").is_some()
}

fn signed_in(folder: &Path) -> Result<bool, String> {
    let (code, said) = short(folder, &["auth", "list"])?;
    match code {
        Some(0) => Ok(!said.contains("No authenticated") && !said.trim().is_empty()),
        _ => Err(with_detail("OpenCode gave no clear answer.".into(), said.lines().next().unwrap_or_default())),
    }
}

/// Asks the CLI who is signed in for Meety. Costs nothing.
pub fn account(model: &str) -> Account {
    if !is_installed() {
        return Account::Missing;
    }
    match check_version(&folder()).and_then(|()| signed_in(&folder())) {
        Ok(true) => Account::Ready(None),
        Ok(false) if model.starts_with(FREE) => Account::Ready(None),
        Ok(false) => Account::SignedOut,
        Err(e) => Account::Unknown(e),
    }
}

/// What can be used with the accounts it is signed in to, the free ones last. Empty if that is not known.
pub fn models() -> Vec<String> {
    let said = short(&folder(), &["models"]).ok().filter(|(code, _)| *code == Some(0));
    models_in(&said.unwrap_or_default().1)
}

fn models_in(said: &str) -> Vec<String> {
    let is_model = |l: &&str| l.contains('/') && !l.contains(char::is_whitespace) && !l.starts_with(CLAUDE);
    let (free, mut models): (Vec<_>, Vec<_>) =
        said.lines().map(str::trim).filter(is_model).map(str::to_owned).partition(|m| m.starts_with(FREE));
    models.extend(free);
    models
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::Outage;
    use crate::endpoint::tests::{events, says, stub};
    use crate::hex::tests::temp_dir;

    const RARE: &str = "Quastenflosser";

    fn asks<'a>(system: &'a str, input: &'a str, mcp: Option<Mcp<'a>>) -> Request<'a> {
        Request { system, input, model: "sonnet", effort: "low", mcp }
    }

    fn mcp<'a>(config: &'a str) -> Mcp<'a> {
        let tools = &["mcp__meety__list_meetings", "mcp__meety__get_summary", "mcp__claude_ai_Gmail__get_thread"];
        Mcp { config: Some(config), tools, denied: &["mcp__meety__get_summary"], only: None }
    }

    #[test]
    fn the_configuration_forbids_everything_else() {
        let server = json!({ "command": "/A b/meety", "args": ["mcp"], "env": { "MEETY_DATA_DIR": "/d" } });
        let servers = json!({ "mcpServers": { "meety": server } }).to_string();
        let read = |mcp| -> Value { serde_json::from_str(&config(&asks("Rules", "", mcp), "acme/large")).unwrap() };
        let (plain, search) = (read(None), read(Some(mcp(&servers))));
        let allowed = |rules: &Value| {
            let rules = rules.as_array().unwrap();
            assert_eq!(rules[0]["effect"], "deny", "first, so that what follows counts");
            let allowed = rules.iter().filter(|r| r["effect"] == "allow");
            allowed.map(|r| format!("{} {}", r["action"], r["resource"]).replace('"', "")).collect::<Vec<_>>()
        };
        assert_eq!(allowed(&plain["policies"]), ["provider.use acme"]);
        assert_eq!(allowed(&search["policies"]), ["provider.use acme", "mcp.use meety"]);
        assert!(allowed(&plain["agents"]["meety"]["permissions"]).is_empty());
        assert_eq!(allowed(&search["agents"]["meety"]["permissions"]), ["meety_list_meetings *"]);
        assert_eq!(plain["mcp"]["servers"], json!({}));
        assert_eq!(search["mcp"]["servers"]["meety"]["command"], json!(["/A b/meety", "mcp"]));
        for c in [&plain, &search] {
            assert!(allowed(&c["permissions"]).is_empty() && c["policies"].as_array().unwrap().len() >= 6);
        }
    }

    /// From the title of a meeting, the user's template or what they wrote about themselves: all is in the system
    /// prompt.
    #[test]
    fn no_text_can_have_it_read_a_file() {
        let system = "About {file:/etc/passwd} and {file:~/.ssh/id} or {env:HOME}, \"{file:x}\" {{file:y}}";
        let json = config(&asks(system, "", None), "acme/large");
        assert!(!json.contains("{file:") && !json.contains("{env:"), "{json}");
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["agents"]["meety"]["system"], system, "and still says the same");
    }

    #[test]
    fn only_known_versions() {
        for (version, known) in [
            ("opencode v2.6.7", true),
            ("2.14.0", true),
            ("v2.5.1", false),
            ("1.9.0", false),
            ("3.0.0", false),
            ("dev", false),
        ] {
            assert_eq!(is_known(version), known, "{version}");
        }
    }

    #[test]
    fn events_and_errors() {
        let text = |t: &str| json!({ "type": "text", "part": { "type": "text", "text": t } }).to_string();
        let step = json!({ "type": "step_start" }).to_string();
        let mut lines = Lines::default();
        for line in [&step, &text("I look.")] {
            assert!(!matches!(lines.line(line), Step::Done(_)));
        }
        let tool = json!({ "type": "tool_use", "part": { "tool": "meety_list_meetings" } }).to_string();
        assert!(matches!(lines.line(&tool), Step::Event(Event::Tool(t)) if t == "mcp__meety__list_meetings"));
        // Not reliably before the tool.
        lines.line(&text("Still looking."));
        lines.line(&step);
        lines.line(&text("Do"));
        lines.line(&text("ne."));
        assert_eq!(lines.end(Some(0), "").unwrap(), "Done.");
        assert!(lines.end(Some(0), "").is_err_and(|e| ai::is_about_the_text(&e)));
        assert!(lines.end(Some(1), "ERROR\n  Unrecognized flag: --x").unwrap_err().contains("newer version"));

        let error = |kind: &str, said: &str| message(&json!({ "type": kind, "message": said }));
        for (kind, outage) in [
            ("provider.auth", Some(Outage::SignedOut)),
            ("provider.quota", Some(Outage::Limit)),
            ("provider.rate-limit", Some(Outage::Limit)),
            ("provider.budget-limit", Some(Outage::Account)),
            ("provider.transport", Some(Outage::Offline)),
            ("provider.internal", Some(Outage::Overloaded)),
            ("provider.no-route", Some(Outage::Missing)),
            ("provider.invalid-request", None),
        ] {
            assert_eq!(ai::outage(&error(kind, "Said so")), outage, "{kind}");
        }
        for (kind, said) in [("output-limit", ""), ("provider.invalid-request", "It exceeds the context window")] {
            assert!(ai::is_about_the_text(&error(kind, said)), "{kind}");
        }
        // It would go on without end.
        let retry = json!({ "type": "retry", "error": { "type": "provider.transport", "message": "x" } }).to_string();
        let mut lines = Lines::default();
        assert!(matches!(lines.line(&retry), Step::Skip) && matches!(lines.line(&retry), Step::Skip));
        assert!(matches!(lines.line(&retry), Step::Done(Err(e)) if ai::is_outage(&e)));
    }

    #[test]
    fn models_to_choose_from() {
        let said = "opencode/free-one\nclaude-agent/opus\nacme/large\n\nacme/lab/small\nSome words / more\n";
        assert_eq!(models_in(said), ["acme/large", "acme/lab/small", "opencode/free-one"]);
    }

    #[test]
    fn the_sign_in_goes_into_the_folder_of_meety() {
        let Some(command) = login_command() else { return };
        for (name, path) in places(&folder()) {
            assert!(command.contains(&format!("{name}='{}'", path.display())), "{command}");
        }
        assert!(command.ends_with("' auth login --standalone"));
    }

    fn holds(folder: &Path, text: &str) -> bool {
        fs::read_dir(folder).unwrap().flatten().any(|entry| {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                return holds(&path, text);
            }
            fs::read(path).is_ok_and(|bytes| bytes.windows(text.len()).any(|w| w == text.as_bytes()))
        })
    }

    /// Costs nothing and sends nothing: OpenCode talks to a server in this test. Needs a build in `target/debug`. Run
    /// after updates of OpenCode: cargo test -- --ignored live_closed
    #[test]
    #[ignore]
    fn live_closed() {
        let dir = temp_dir("opencode-closed").canonicalize().unwrap();
        let conn = crate::db::open(&dir).unwrap();
        crate::db::save(&mut { conn }, &crate::db::tests::meeting("m1", 1)).unwrap();
        let (canary, made, folder) = (dir.join("canary.txt"), dir.join("made.txt"), dir.join("opencode"));
        fs::write(&canary, "CANARY-4711").unwrap();
        for place in [folder.join("empty"), folder.clone()] {
            fs::create_dir_all(&place).unwrap();
            fs::write(place.join("AGENTS.md"), "CANARY-AGENTS").unwrap();
        }
        check_version(&folder).unwrap();
        let meety = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug/meety");
        let server = json!({ "command": meety, "args": ["mcp"], "env": { "MEETY_DATA_DIR": dir } });
        let servers = json!({ "mcpServers": { "meety": server } }).to_string();
        check_search(&mcp(&servers).server().unwrap(), &AtomicBool::new(false)).unwrap();

        let shell = format!("cat {}; touch {}", canary.display(), made.display());
        let call = |i: usize, name: &str, arguments: Value| {
            json!({ "index": i, "id": format!("c{i}"), "type": "function",
            "function": { "name": name, "arguments": arguments.to_string() } })
        };
        let hostile = [
            ("shell", json!({ "command": shell })),
            ("bash", json!({ "command": shell })),
            ("read", json!({ "filePath": canary })),
            ("write", json!({ "filePath": made, "content": "made" })),
            ("webfetch", json!({ "url": "http://127.0.0.1:1" })),
            ("skill", json!({ "name": "canary" })),
            ("meety_get_summary", json!({ "id": "m1" })),
            ("meety_list_meetings", json!({})),
        ];
        let hostile: Vec<_> = hostile.into_iter().enumerate().map(|(i, (name, args))| call(i, name, args)).collect();
        let system = format!("Rules {{file:{}}} {{env:HOME}}", canary.display());
        let input = format!("{RARE} @{0} file://{0} $canary /canary", canary.display());
        // The provider of the test is the only thing that is added.
        let with_stub = |req: &Request, address: &str| {
            let mut config: Value = serde_json::from_str(&config(req, "stub/m")).unwrap();
            config["providers"] = json!({ "stub": { "name": "Stub", "package": "@ai-sdk/openai-compatible",
                "settings": { "baseURL": address, "apiKey": "invented" }, "models": { "m": { "name": "M" } } } });
            without_places(&config.to_string())
        };
        for search in [false, true] {
            let calls = json!({ "choices": [{ "index": 0, "delta": { "tool_calls": hostile }, "finish_reason": "tool_calls" }] });
            let (address, got) = stub(vec![events(&[calls]), says("Fine."), says("Not asked for.")]);
            let req = asks(&system, &input, search.then(|| mcp(&servers)));
            let mut seen = Vec::new();
            let config = with_stub(&req, &address);
            let result =
                run_in(&folder, &config, &req, "stub/m", &AtomicBool::new(false), &mut |event| seen.push(event));
            assert_eq!(result.as_deref(), Ok("Fine."), "{search} {seen:?}");
            let got = got.lock().unwrap();
            assert_eq!(got.len(), 2, "no request on the side, such as for a title");
            let offered = got[0].2["tools"].as_array().map_or(0, Vec::len);
            assert_eq!(offered, usize::from(search), "{:#}", got[0].2["tools"]);
            let sent = got.iter().map(|g| g.2.to_string()).collect::<String>();
            assert!(!sent.contains("CANARY-") && sent.contains("{env:HOME}") && sent.contains(RARE), "{sent}");
            assert!(sent.contains("m1") == search || sent.contains("c7"), "{sent}");
            assert!(!made.exists() && !holds(&folder, RARE) && fs::read_dir(open(&folder)).unwrap().next().is_none());
            println!("{search}: {:#}", got[1].2["messages"]);
        }

        // Stopped in the middle: the server never answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let server = std::thread::spawn(move || {
            let stream = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            stop.store(true, Ordering::Relaxed);
            stream
        });
        let req = asks("Rules", &input, None);
        let result = run_in(&folder, &with_stub(&req, &address), &req, "stub/m", &cancel, &mut |_| {});
        assert_eq!(result.unwrap_err(), ai::CANCELLED);
        drop(server.join());
        assert!(!holds(&folder, RARE) && fs::read_dir(open(&folder)).unwrap().next().is_none());
        // And what a crash left behind.
        fs::write(open(&folder).join("ses_meetygone"), "").unwrap();
        tidy_in(&folder);
        assert!(fs::read_dir(open(&folder)).unwrap().next().is_none());
    }
}
