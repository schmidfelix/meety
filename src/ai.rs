//! Calls the AI the user has chosen as a pure text function: the installed `claude` CLI here, the
//! others in `codex.rs`, `opencode.rs` and `endpoint.rs`. Puts prompts together and takes answers apart. Blocks, so it belongs in a thread of its own.

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use crate::codex;
use crate::db;
use crate::endpoint::{self, Endpoint};
use crate::opencode;

/// How long the CLI may stay silent. Events keep coming even while it thinks.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(180);

pub const CANCELLED: &str = "Cancelled.";
pub const NO_NOTES: &str = "There is nothing in your notes to summarize.";

/// Which AI does the work. The first start suggests one, then only the user changes it: it decides which company gets the
/// transcripts, so Meety never falls back from one to another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Which {
    #[default]
    Claude,
    /// Through the `codex` CLI.
    ChatGpt,
    OpenCode,
    Endpoint,
}

impl Which {
    pub const ALL: [Which; 4] = [Which::Claude, Which::ChatGpt, Which::OpenCode, Which::Endpoint];

    /// In the middle of a sentence.
    pub fn name(self) -> &'static str {
        match self {
            Which::Claude => "Claude",
            Which::ChatGpt => "ChatGPT",
            Which::OpenCode => "OpenCode",
            Which::Endpoint => "your endpoint",
        }
    }
}

/// The choice, and what each of them needs. What was set for the others stays for the way back.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Choice {
    pub which: Which,
    /// The model for ChatGPT. Empty: the one Codex takes by itself.
    pub chatgpt: String,
    /// The model for OpenCode, such as `company/model`. Empty: none chosen yet.
    pub opencode: String,
    pub endpoint: Endpoint,
}

impl Choice {
    /// Under this name, the database holds the choice.
    pub const KEY: &str = "ai";

    /// Without one it is Claude, as before there was a choice. One that can't be read is an error: anything else could
    /// send transcripts where the user does not want them.
    pub fn of(conn: &Connection) -> db::Result<Self> {
        let Some(json) = db::setting(conn, Self::KEY)? else { return Ok(Self::default()) };
        Ok(serde_json::from_str(&json).map_err(|e| format!("The choice of the AI can’t be read: {e}"))?)
    }

    #[cfg(test)]
    pub fn save(&self, conn: &Connection) -> db::Result<()> {
        db::set_setting(conn, Self::KEY, Some(&serde_json::to_string(self)?))
    }

    pub fn receiver(&self) -> Receiver {
        match self.which {
            Which::Claude => Receiver::Anthropic,
            Which::ChatGpt => Receiver::OpenAi,
            Which::OpenCode => {
                let provider = self.opencode.split_once('/').map(|(provider, _)| provider);
                Receiver::Provider(provider.map(|p| if p == "opencode" { "OpenCode" } else { p }.to_owned()))
            }
            Which::Endpoint if self.endpoint.is_local() => Receiver::ThisMac,
            Which::Endpoint => Receiver::Server(Some(self.endpoint.host().to_owned()).filter(|h| !h.is_empty())),
        }
    }

    /// Requests go to the same place, whatever was changed for the others.
    pub fn is_same(&self, other: &Self) -> bool {
        self.which == other.which
            && match self.which {
                Which::Claude => true,
                Which::ChatGpt => self.chatgpt == other.chatgpt,
                Which::OpenCode => self.opencode == other.opencode,
                Which::Endpoint => self.endpoint.is_same(&other.endpoint),
            }
    }
}

/// Who gets what is sent. As text it stands behind “sent to”.
#[derive(Clone, Debug, PartialEq)]
pub enum Receiver {
    Anthropic,
    OpenAi,
    /// `None`: no model chosen yet.
    Provider(Option<String>),
    /// `None`: no address yet.
    Server(Option<String>),
    ThisMac,
}

impl std::fmt::Display for Receiver {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Receiver::Anthropic => f.write_str("Anthropic"),
            Receiver::OpenAi => f.write_str("OpenAI"),
            Receiver::Provider(None) => f.write_str("the provider of its model"),
            Receiver::Provider(Some(name)) => write!(f, "{name}, the provider of its model"),
            Receiver::Server(None) => f.write_str("its server"),
            Receiver::Server(Some(host)) => f.write_str(host),
            Receiver::ThisMac => f.write_str("a program on this Mac"),
        }
    }
}

/// What can go wrong with every AI. As text it is what the user reads, and what is recorded with a meeting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Problem {
    Declined,
    Empty,
    CutOff,
    TooLong,
    /// The program is not there, or no address was given.
    Missing,
    /// There is nothing at this address that answers like an AI.
    NoAddress,
    NoModel,
    NoStart,
    SignedOut,
    Limit,
    Account,
    Offline,
    Overloaded,
}

impl Problem {
    const ABOUT_THE_TEXT: [Problem; 4] = [Problem::Declined, Problem::Empty, Problem::CutOff, Problem::TooLong];
    const OUTAGES: [(Problem, Outage); 9] = [
        (Problem::Missing, Outage::Missing),
        (Problem::NoAddress, Outage::Missing),
        (Problem::NoModel, Outage::Missing),
        (Problem::NoStart, Outage::Missing),
        (Problem::SignedOut, Outage::SignedOut),
        (Problem::Account, Outage::Account),
        (Problem::Limit, Outage::Limit),
        (Problem::Offline, Outage::Offline),
        (Problem::Overloaded, Outage::Overloaded),
    ];

    pub fn of(self, which: Which) -> String {
        let name = which.name();
        match (self, which) {
            (Problem::Declined, _) => format!("{} declined the request.", begin(name)),
            (Problem::Empty, _) => format!("{} returned an empty answer. Please try again.", begin(name)),
            (Problem::CutOff, _) => "The answer got too long and was cut off.".into(),
            (Problem::TooLong, _) => format!("The text is too long for {name}."),
            (Problem::Missing, Which::Claude) => "The program “claude” was not found.".into(),
            (Problem::Missing, Which::ChatGpt) => "The program “codex” was not found.".into(),
            (Problem::Missing, Which::OpenCode) => "The program “opencode” was not found.".into(),
            (Problem::Missing, Which::Endpoint) => "Your endpoint is not set up yet.".into(),
            (Problem::NoAddress, _) => format!("The address of {name} does not lead to an AI."),
            (Problem::NoModel, _) => format!("The selected model is not available with {name}."),
            (Problem::NoStart, _) => format!("{} could not be started", begin(name)),
            (Problem::SignedOut, Which::Endpoint) => "Your endpoint did not accept the key.".into(),
            (Problem::SignedOut, _) => format!("{name} is not signed in."),
            (Problem::Limit, Which::Endpoint) => {
                "You have reached the limit of your endpoint, or too many requests are running right now.".into()
            }
            (Problem::Limit, _) => {
                format!("You have reached your {name} limit, or too many requests are running right now.")
            }
            (Problem::Account, Which::Endpoint) => {
                "The account of your endpoint does not allow requests right now.".into()
            }
            (Problem::Account, _) => format!("Your {name} account does not allow requests right now."),
            (Problem::Offline, _) => format!("No connection to {name}."),
            (Problem::Overloaded, _) => format!("{} is overloaded right now.", begin(name)),
        }
    }

    /// Whichever AI it was: the user may have chosen another one since.
    fn is(self, error: &str) -> bool {
        Which::ALL.into_iter().any(|which| error.starts_with(&self.of(which)))
    }
}

/// For the beginning of a sentence.
pub fn begin(name: &str) -> String {
    let mut rest = name.chars();
    rest.next().map(|c| c.to_uppercase().chain(rest).collect()).unwrap_or_default()
}

/// Clearly the network, the account or its limits: nothing was answered, and the same request will work some day. Only
/// this may be tried again without end. Any other error may well come from the text and cost a call each time.
pub fn is_outage(error: &str) -> bool {
    outage(error).is_some()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outage {
    /// The program is not there or does not start, or the endpoint is not set up right.
    Missing,
    SignedOut,
    Account,
    Limit,
    Offline,
    Overloaded,
}

/// Which one it is, see `is_outage`.
pub fn outage(error: &str) -> Option<Outage> {
    Problem::OUTAGES.into_iter().find(|(problem, _)| problem.is(error)).map(|(_, outage)| outage)
}

/// The error certainly comes from what was asked, so asking the same again is no use.
pub fn is_about_the_text(error: &str) -> bool {
    error.starts_with(NO_NOTES) || Problem::ABOUT_THE_TEXT.into_iter().any(|problem| problem.is(error))
}

pub struct Request<'a> {
    pub system: &'a str,
    /// Goes through stdin (10 MB at most).
    pub input: &'a str,
    /// Alias such as "sonnet", for Claude only. The others have their own in `Choice`.
    pub model: &'a str,
    /// "low", "medium" or "high"; an endpoint may not know it, so it is not told.
    pub effort: &'a str,
    pub mcp: Option<Mcp<'a>>,
}

pub struct Mcp<'a> {
    /// JSON like {"mcpServers":{"meety":{"command":"/abs/path","args":["mcp"]}}}
    pub config: Option<&'a str>,
    /// Full names such as "mcp__meety__search". All others are refused.
    pub tools: &'a [&'a str],
    /// Hidden from the AI, or refused although in `tools`.
    pub denied: &'a [&'a str],
    /// CLI settings that say which connectors of the Claude account to let in besides `config`. `None`: none.
    pub only: Option<&'a str>,
}

/// The server in `Mcp::config`, taken apart: how it is started, and for whoever does without starting it.
#[derive(Debug, Deserialize)]
pub struct Server {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl Mcp<'_> {
    /// What every tool of Meety's own server begins with.
    pub const OWN: &str = "mcp__meety__";

    pub fn server(&self) -> Option<Server> {
        let config: Value = serde_json::from_str(self.config?).ok()?;
        serde_json::from_value(config["mcpServers"]["meety"].clone()).ok()
    }

    /// The tools of that server that may be used, without what they begin with.
    pub fn own_tools(&self) -> impl Iterator<Item = &str> {
        self.tools.iter().filter(|t| !self.denied.contains(t)).filter_map(|t| t.strip_prefix(Self::OWN))
    }
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Delta(String),
    /// A tool call begins. Text streamed so far was only an interim state.
    Tool(String),
}

/// Process ids of the running calls. `None`: the app is quitting.
static RUNNING: Mutex<Option<Vec<u32>>> = Mutex::new(Some(Vec::new()));

/// When quitting: ends all calls, which would otherwise go on without anyone to read the answer.
pub fn quit() {
    let running = RUNNING.lock().unwrap().take();
    running.iter().flatten().for_each(|pid| terminate(*pid));
}

/// Waits for the process to end. An error now would only come from quitting, and recorded with a meeting it would keep
/// the app from trying again after the next start.
fn wait_for_the_end() -> ! {
    loop {
        thread::park();
    }
}

/// Asks the chosen AI and no other. Returns the final text; it replaces the streamed one.
pub fn run(
    req: &Request,
    choice: &Choice,
    cancel: &AtomicBool,
    mut on_event: impl FnMut(Event),
) -> Result<String, String> {
    let result = match choice.which {
        Which::Claude => {
            let mut read = Parser::default();
            command(req).and_then(|c| ask(choice.which, c, req.input, IDLE_TIMEOUT, cancel, &mut read, &mut on_event))
        }
        Which::ChatGpt => codex::run(req, &choice.chatgpt, cancel, &mut on_event),
        Which::OpenCode => opencode::run(req, &choice.opencode, cancel, &mut on_event),
        Which::Endpoint => endpoint::run(req, &choice.endpoint, cancel, &mut on_event),
    };
    if RUNNING.lock().unwrap().is_none() { wait_for_the_end() } else { result }
}

/// Makes sense of what a CLI says.
pub trait Reader {
    fn line(&mut self, line: &str) -> Step;
    /// It ended by itself and no line was the last word. `detail`: what it wrote to stderr.
    fn end(&mut self, code: Option<i32>, detail: &str) -> Result<String, String>;
}

/// One call of a CLI that says line by line what it does.
pub fn ask(
    which: Which,
    command: Command,
    input: &str,
    patience: Duration,
    cancel: &AtomicBool,
    read: &mut dyn Reader,
    on_event: &mut dyn FnMut(Event),
) -> Result<String, String> {
    let end = talk(command, input.to_owned(), patience, cancel, |line| match read.line(line) {
        Step::Event(e) => {
            on_event(e);
            None
        }
        Step::Done(result) => Some(result),
        Step::Skip => None,
    });
    match end {
        End::Done(result) => result,
        End::Cancelled => Err(CANCELLED.into()),
        End::NoStart(e) => Err(format!("{}: {e}", Problem::NoStart.of(which))),
        End::Silent => Err(format!("{} stopped responding. Please try again.", begin(which.name()))),
        End::Quit(code, detail) => read.end(code, &detail),
    }
}

/// How a program ended.
pub enum End<T> {
    /// It said what was asked for.
    Done(T),
    Cancelled,
    NoStart(std::io::Error),
    Silent,
    /// By itself, with its exit code and what it wrote to stderr.
    Quit(Option<i32>, String),
}

/// Runs a program until `read` has got what it wants from its lines.
pub fn talk<T>(
    mut command: Command,
    input: String,
    patience: Duration,
    cancel: &AtomicBool,
    mut read: impl FnMut(&str) -> Option<T>,
) -> End<T> {
    let mut child = {
        let mut running = RUNNING.lock().unwrap();
        let Some(running) = running.as_mut().filter(|_| !cancel.load(Ordering::Relaxed)) else {
            return End::Cancelled;
        };
        let child = match command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
            Ok(child) => child,
            Err(e) => return End::NoStart(e),
        };
        running.push(child.id());
        child
    };

    let mut stdin = child.stdin.take().unwrap();
    // Separate thread because large inputs fill the pipe buffer. EPIPE does not matter: the error comes through stdout.
    thread::spawn(move || drop(stdin.write_all(input.as_bytes())));

    let mut stderr = child.stderr.take().unwrap();
    let (errors, detail) = channel();
    thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stderr.read_to_end(&mut s);
        let _ = errors.send(String::from_utf8_lossy(&s).trim().to_owned());
    });

    let (tx, rx) = channel();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    thread::spawn(move || {
        let mut lines = stdout.split(b'\n').map_while(Result::ok);
        lines.try_for_each(|l| tx.send(String::from_utf8_lossy(&l).trim_end_matches('\r').to_owned()))
    });

    let mut last = Instant::now();
    let end = loop {
        if cancel.load(Ordering::Relaxed) {
            break End::Cancelled;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                last = Instant::now();
                if let Some(done) = read(&line) {
                    break End::Done(done);
                }
            }
            Err(RecvTimeoutError::Timeout) if last.elapsed() > patience => break End::Silent,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                let code = stop(&mut child, Duration::from_secs(1));
                // A process the CLI left behind may keep the pipe open.
                let detail = detail.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
                return End::Quit(code, detail);
            }
        }
    };
    stop(&mut child, Duration::ZERO);
    end
}

/// The CLI without anything of its own: no settings, tools, hooks or files. Reaches the connectors of the Claude
/// account unless `--strict-mcp-config` or `allowedMcpServers` is added.
pub fn bare() -> Result<Command, String> {
    let exe = find_cli("claude").ok_or_else(|| {
        let missing = Problem::Missing.of(Which::Claude);
        format!("{missing} Install Claude Code (https://claude.com/claude-code) and sign in there once.")
    })?;
    // Empty working directory: no CLAUDE.md, no project files.
    let cwd = env::temp_dir().join("meety-ai");
    fs::create_dir_all(&cwd).map_err(|e| format!("The working folder for Claude is missing: {e}"))?;

    let mut c = Command::new(exe);
    c.current_dir(cwd)
        // Empty environment: no ANTHROPIC_API_KEY (would be billed instead of the subscription), no CLAUDE_* variables.
        .env_clear()
        .envs(["HOME", "USER", "TMPDIR"].iter().filter_map(|k| Some((k, env::var_os(k)?))))
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        // Critical for security: without it the CLI reads files that the transcript mentions as @/path.
        .env("CLAUDE_CODE_DISABLE_ATTACHMENTS", "1")
        .env("CLAUDE_CODE_MAX_RETRIES", "3")
        .args(["-p", "--output-format", "stream-json", "--verbose"])
        .args(["--no-session-persistence", "--restricted", "--disable-slash-commands"])
        .args(["--setting-sources", "", "--tools", "", "--permission-mode", "dontAsk"]);
    Ok(c)
}

fn command(req: &Request) -> Result<Command, String> {
    let mut c = bare()?;
    c.args(["--include-partial-messages", "--model", req.model, "--effort", req.effort])
        .args(["--system-prompt", req.system]);
    if let Some(mcp) = &req.mcp {
        c.args(mcp.config.iter().flat_map(|config| ["--mcp-config", *config]));
        c.args(["--allowedTools", &mcp.tools.join(",")]);
        if !mcp.denied.is_empty() {
            c.args(["--disallowedTools", &mcp.denied.join(",")]);
        }
    }
    match req.mcp.as_ref().and_then(|mcp| mcp.only) {
        // Waits for the services, or the AI would not have their tools yet, but at most about 7 s: whichever has not
        // answered by then is left out. A call may take a minute.
        Some(only) => c
            .args(["--settings", only])
            .env("MCP_CONNECTION_NONBLOCKING", "0")
            .env("MCP_CONNECT_TIMEOUT_MS", "5000")
            .env("CLAUDE_CODE_MCP_STARTUP_WAIT_MS", "0")
            .env("MCP_TOOL_TIMEOUT", "60000"),
        None => c.arg("--strict-mcp-config"),
    };
    Ok(c)
}

/// The folder of the data, once the app runs.
pub static FOLDER: OnceLock<PathBuf> = OnceLock::new();

/// A folder there for one of the CLIs. Backups only have the database, so what is in it never gets into one.
pub fn place(name: &str) -> PathBuf {
    FOLDER.get().cloned().unwrap_or_else(|| env::temp_dir().join("meety-ai-tests")).join(name)
}

/// An app started from Finder only has a minimal PATH, hence the usual places first.
pub fn find_cli(name: &str) -> Option<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME")?);
    let user = env::var("USER").unwrap_or_default();
    let mut dirs = vec![
        home.join(".local/bin"),
        home.join(".claude/local"),
        home.join(".opencode/bin"),
        home.join(".nix-profile/bin"),
        format!("/etc/profiles/per-user/{user}/bin").into(),
        "/run/current-system/sw/bin".into(),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
    ];
    dirs.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// Whether questions can work at all.
pub enum Account {
    /// With the name of the account, if known.
    Ready(Option<String>),
    SignedOut,
    Missing,
    Unknown(String),
}

/// The chosen AI is there and lets the user in, as far as it knows.
pub fn is_ready(conn: &Connection) -> bool {
    // Pictures and manual tests must not depend on the account of this Mac.
    let invented = cfg!(debug_assertions) && env::var_os("MEETY_TEST_ANSWER").is_some();
    !invented && Choice::of(conn).is_ok_and(|choice| matches!(account(&choice), Account::Ready(_)))
}

/// Asks who is signed in. Costs nothing, but takes a moment.
pub fn account(choice: &Choice) -> Account {
    match choice.which {
        Which::Claude => claude_account(),
        Which::ChatGpt => codex::account(),
        Which::OpenCode => opencode::account(&choice.opencode),
        Which::Endpoint => endpoint::look(&choice.endpoint).0,
    }
}

/// The account and the models to choose from, empty if that is not known.
pub fn look(choice: &Choice) -> (Account, Vec<String>) {
    match choice.which {
        Which::Claude => (claude_account(), Vec::new()),
        Which::ChatGpt => (codex::account(), codex::models()),
        // Also with a free model, which would do without.
        Which::OpenCode => (opencode::account(""), opencode::models()),
        Which::Endpoint => endpoint::look(&choice.endpoint),
    }
}

/// Whether the program for it is on this Mac. An endpoint needs none.
pub fn is_installed(which: Which) -> bool {
    match which {
        Which::Claude => find_cli("claude").is_some(),
        Which::ChatGpt => codex::is_installed(),
        Which::OpenCode => opencode::is_installed(),
        Which::Endpoint => true,
    }
}

/// Tries it with a small request that has nothing in it from the user.
pub fn check(choice: &Choice, cancel: &AtomicBool) -> Report {
    if choice.which == Which::Endpoint {
        return endpoint::check(&choice.endpoint, cancel);
    }
    let system = "You are being tested. Answer with one word.";
    let req =
        Request { system, input: "Does it work? Answer with “Yes”.", model: "sonnet", effort: "low", mcp: None };
    Report { models: Vec::new(), works: run(&req, choice, cancel, |_| {}).map(|_| Some(true)) }
}

/// What `check` found out.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// To choose from; empty if that is not known.
    pub models: Vec<String>,
    /// Whether it can search the meetings, `None` without a model; or why nothing works.
    pub works: Result<Option<bool>, String>,
}

fn claude_account() -> Account {
    let Some(exe) = find_cli("claude") else { return Account::Missing };
    // The same bare environment as for questions, otherwise this could be about another account.
    let output = Command::new(exe)
        .current_dir(env::temp_dir())
        .env_clear()
        .envs(["HOME", "USER", "TMPDIR"].iter().filter_map(|k| Some((k, env::var_os(k)?))))
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) => account_from(&output.stdout),
        Err(e) => Account::Unknown(e.to_string()),
    }
}

fn account_from(status: &[u8]) -> Account {
    match serde_json::from_slice::<Value>(status) {
        Ok(v) if v["loggedIn"] == true => Account::Ready(v["email"].as_str().map(str::to_owned)),
        Ok(v) if v["loggedIn"] == false => Account::SignedOut,
        _ => Account::Unknown("Claude Code gave no clear answer. An update of Claude Code may help.".into()),
    }
}

/// What the process says until its end, for commands that should take a moment at most. Ends it after `limit`.
pub fn finish(mut child: Child, limit: Duration) -> std::io::Result<(ExitStatus, Vec<u8>)> {
    let end = Instant::now() + limit;
    let mut stdout = child.stdout.take().expect("piped");
    let (tx, rx) = channel();
    thread::spawn(move || {
        let mut output = Vec::new();
        let _ = stdout.read_to_end(&mut output);
        let _ = tx.send(output);
    });
    if let Ok(output) = rx.recv_timeout(limit) {
        loop {
            match child.try_wait()? {
                Some(status) => return Ok((status, output)),
                None if Instant::now() > end => break,
                None => thread::sleep(Duration::from_millis(2)),
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(std::io::ErrorKind::TimedOut.into())
}

fn terminate(pid: u32) {
    let _ = Command::new("/bin/kill").arg(pid.to_string()).stderr(Stdio::null()).status();
}

/// SIGTERM first so the CLI can finish e.g. a token refresh, SIGKILL after 2 s. One that ends by itself within `grace`
/// keeps its exit code, which is returned.
fn stop(child: &mut Child, grace: Duration) -> Option<i32> {
    // Before the process is waited for: after that, its id can belong to another one.
    if let Some(running) = RUNNING.lock().unwrap().as_mut() {
        running.retain(|pid| *pid != child.id());
    }
    let ends = |child: &mut Child, within: Duration| {
        let until = Instant::now() + within;
        loop {
            match child.try_wait() {
                Ok(None) if Instant::now() < until => thread::sleep(Duration::from_millis(20)),
                Ok(None) => return None,
                Ok(Some(status)) => return Some(status.code()),
                Err(_) => return Some(None),
            }
        }
    };
    if let Some(code) = ends(child, grace) {
        return code;
    }
    terminate(child.id());
    if ends(child, Duration::from_secs(2)).is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    None
}

/// What a line of a CLI means.
pub enum Step {
    Event(Event),
    Done(Result<String, String>),
    Skip,
}

#[derive(Default)]
struct Parser {
    /// Kind of error from the last `assistant` message, such as "rate_limit".
    error: String,
}

impl Reader for Parser {
    fn end(&mut self, _: Option<i32>, detail: &str) -> Result<String, String> {
        Err(format!("Claude quit unexpectedly. {detail}").trim().to_owned())
    }

    fn line(&mut self, line: &str) -> Step {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return Step::Skip };
        let s = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap_or_default();
        match s("/type") {
            "system" if s("/subtype") == "init" => {
                // Other services may be down; the meetings can still be asked about.
                let is_search_down = |m: &Value| m["name"] == "meety" && m["status"] == "failed";
                let failed = v["mcp_servers"].as_array().is_some_and(|a| a.iter().any(is_search_down));
                if failed {
                    return Step::Done(Err("Claude could not start the meeting search.".into()));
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
                    Err(Problem::Declined.of(Which::Claude))
                } else if text.trim().is_empty() {
                    Err(Problem::Empty.of(Which::Claude))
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
    let offline = |d: &str| ["connect", "econn", "enotfound", "network"].iter().any(|w| d.contains(w));
    let say = |problem: Problem| problem.of(Which::Claude);
    let hint = match kind {
        "authentication_failed" | "oauth_org_not_allowed" => {
            say(Problem::SignedOut) + " Run “claude auth login” in Terminal and try again."
        }
        "rate_limit" => say(Problem::Limit),
        "billing_error" | "account_on_hold" => say(Problem::Account),
        "server_error" | "unknown" if offline(&detail.to_lowercase()) => {
            say(Problem::Offline) + " Check your internet connection."
        }
        "overloaded" => say(Problem::Overloaded) + " Try again later.",
        "server_error" => "Claude is unavailable right now. Try again later.".into(),
        "model_not_found" => "The selected Claude model is not available.".into(),
        "max_output_tokens" => say(Problem::CutOff),
        _ if detail.contains("too long") => say(Problem::TooLong),
        _ => "Claude reported an error.".into(),
    };
    // The original holds details such as when the limit resets.
    with_detail(hint, detail)
}

/// What Meety says about an error, and behind it what the AI said itself.
pub fn with_detail(hint: String, detail: &str) -> String {
    if detail.is_empty() { hint } else { format!("{hint} ({detail})") }
}

/// What a system prompt is for. Each consists of a template the user may replace and fixed rules in
/// `prompts/*.rules.md` that code and safety rely on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Prompt {
    Summary,
    /// Only together with `Summary`, when there are notes.
    Notes,
    MeetingChat,
    AllMeetingsChat,
}

/// The prompt is a command line argument, so its size is limited.
pub const MAX_TEMPLATE_CHARS: usize = 20_000;
/// Under this name, the database holds what the user wrote about themselves.
pub const ABOUT: &str = "about";
/// What may be in a text for others. For everything that can write one.
pub const MAIL_RULES: &str = include_str!("../prompts/mail.rules.md");
pub const MAX_ABOUT_CHARS: usize = 4_000;

impl Prompt {
    /// Under this name, the database holds the user's own template.
    pub fn key(self) -> &'static str {
        match self {
            Prompt::Summary => "prompt.summary",
            Prompt::Notes => "prompt.notes",
            Prompt::MeetingChat => "prompt.chat-meeting",
            Prompt::AllMeetingsChat => "prompt.chat-all",
        }
    }

    /// The default template, for the settings and for "reset".
    pub fn template(self) -> &'static str {
        match self {
            Prompt::Summary => include_str!("../prompts/summary.md"),
            Prompt::Notes => include_str!("../prompts/notes.md"),
            Prompt::MeetingChat => include_str!("../prompts/chat-meeting.md"),
            Prompt::AllMeetingsChat => include_str!("../prompts/chat-all.md"),
        }
    }

    fn rules(self) -> &'static str {
        match self {
            Prompt::Summary => include_str!("../prompts/summary.rules.md"),
            Prompt::Notes => include_str!("../prompts/notes.rules.md"),
            Prompt::MeetingChat => include_str!("../prompts/chat-meeting.rules.md"),
            Prompt::AllMeetingsChat => include_str!("../prompts/chat-all.rules.md"),
        }
    }
}

/// The system prompt: the user's templates, or the default where there is none or only blanks, then the
/// fixed rules. With notes: `[(Prompt::Summary, …), (Prompt::Notes, …)]`.
pub fn system(parts: &[(Prompt, Option<&str>)]) -> String {
    let templates = parts.iter().map(|(prompt, own)| {
        let text = own.filter(|t| !t.trim().is_empty()).unwrap_or(prompt.template());
        argument("template", text, MAX_TEMPLATE_CHARS)
    });
    let rules = parts.iter().map(|(prompt, _)| format!("\n{}", prompt.rules()));
    let chat = parts.iter().any(|(prompt, _)| matches!(prompt, Prompt::MeetingChat | Prompt::AllMeetingsChat));
    templates.chain(chat.then(|| MAIL_RULES.into())).chain(rules).collect()
}

/// The same for a summary of nothing but the user's notes.
pub fn from_notes(own: Option<&str>) -> String {
    let text = own.filter(|t| !t.trim().is_empty()).unwrap_or(Prompt::Summary.template());
    argument("template", text, MAX_TEMPLATE_CHARS) + "\n" + include_str!("../prompts/from-notes.rules.md")
}

/// What the user wrote about themselves, for the beginning of a system prompt. Empty if there is nothing.
pub fn about(text: Option<&str>) -> String {
    match text.filter(|t| !t.trim().is_empty()) {
        Some(text) => argument("about", text, MAX_ABOUT_CHARS) + "\n" + include_str!("../prompts/about.rules.md"),
        None => String::new(),
    }
}

/// The same for the folder the meetings are in.
pub fn folder(name: &str, context: Option<&str>) -> String {
    match context.filter(|t| !t.trim().is_empty()) {
        Some(text) => {
            let text = format!("Name of the folder: {}\n{text}", name.replace(['\n', '\r'], " "));
            argument("folder", &text, MAX_ABOUT_CHARS + 200) + "\n" + include_str!("../prompts/folder.rules.md")
        }
        None => String::new(),
    }
}

fn argument(tag: &str, text: &str, max: usize) -> String {
    // A NUL would keep the CLI from starting.
    let text: String = text.chars().filter(|c| *c != '\0').take(max).collect();
    block(tag, text.trim())
}

/// Wraps foreign text so that it cannot close its own block.
pub fn block(tag: &str, text: &str) -> String {
    format!("<{tag}>\n{}\n</{tag}>\n", text.replace("</", "< /"))
}

/// Head and body of a summary.
#[derive(Debug, Default, PartialEq)]
pub struct Summary<'a> {
    pub title: Option<&'a str>,
    /// Terms for the search index only, not said that way in the meeting. Not for display.
    pub keywords: &'a str,
    /// What the AI could not do of the user's wish for this version.
    pub refused: Option<&'a str>,
    pub markdown: &'a str,
}

/// Splits "TITLE: …" and "SEARCH: …" from the Markdown, even while the text is still streaming.
pub fn split_summary(text: &str) -> Summary<'_> {
    let (title, rest) = head_line(text, "TITLE:");
    let (keywords, markdown) = head_line(rest, "SEARCH:");
    // The AI sometimes notices only after the head that it is in the wrong language, and begins again.
    if markdown.starts_with("TITLE:") {
        return split_summary(markdown);
    }
    let (refused, markdown) = head_line(markdown, "WISH:");
    Summary { title, keywords: keywords.unwrap_or(""), refused: refused.filter(|r| !r.is_empty()), markdown }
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

/// Non-empty note lines without Markdown prefix; note i is called `{{N(i+1)}}`.
pub fn note_lines(notes: &str) -> Vec<&str> {
    notes.lines().map(|l| note_line(l).1).filter(|l| !l.is_empty()).collect()
}

/// Whether the line is a heading, and its text. Only real prefixes go: "#1" and "-5 %" stay as written.
fn note_line(line: &str) -> (bool, &str) {
    let line = line.trim();
    match line.split_once(' ') {
        Some((mark, text)) if mark.bytes().all(|b| b == b'#') => (true, text.trim()),
        Some(("-" | "*", text)) => (false, text.trim()),
        _ if ["-", "###"].contains(&line) => (false, ""),
        _ => (false, line),
    }
}

/// Lines that also stand in `prep` were written before the meeting.
pub fn numbered(notes: &str, prep: &str, alone: bool) -> String {
    let mut n = 0;
    let prep = note_lines(prep);
    let line = |l: &str| {
        let (heading, text) = note_line(l);
        if text.is_empty() {
            return String::new();
        }
        n += 1;
        let kind = match heading {
            true => "Heading: ",
            false if prep.contains(&text) => "Prepared: ",
            false if alone && text.chars().count() >= LONG_NOTE => "Long: ",
            false => "",
        };
        format!("{{{{N{n}}}}} {kind}{text}\n")
    };
    notes.lines().map(line).collect()
}

/// Transcript with line numbers from 1 for the evidence. A line looks like "[03:12] Me: text".
pub fn numbered_transcript<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
    lines.into_iter().enumerate().map(|(i, l)| format!("{} {}\n", i + 1, l.replace('\n', " "))).collect()
}

/// One line of the finished summary.
#[derive(Debug, PartialEq)]
pub struct Line {
    /// The user's own words from their notes.
    pub own: bool,
    pub text: String,
    /// Indices (from 0) of the transcript lines this line is based on.
    pub sources: Vec<usize>,
}

/// Turns the Markdown without its title into finished lines: splits off evidence and inserts the original notes.
/// Repeated identifiers are dropped, forgotten notes go to the end: none is ever lost.
/// While streaming, call it with the whole text so far and `done = false`; unfinished markers stay hidden.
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
            // Emphasis around an identifier would end up in the user's words.
            (i < notes.len()).then_some((pre.trim_end_matches('*'), i, post.trim_start_matches('*').trim()))
        });
        let Some((pre, i, post)) = hit else {
            // An identifier no note has says nothing. What the AI wrote next to it stays.
            let (line, unknown) = match line.split_once("{{N").and_then(|(a, r)| Some((a, r.split_once("}}")?.1))) {
                Some((pre, post)) => (format!("{pre}{}", post.trim_start()), true),
                None => (line, false),
            };
            if !unknown || line.contains(char::is_alphanumeric) {
                push(false, line, sources);
            }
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

/// From this many characters on, a note is a text, such as a dictated one, and not a point.
const LONG_NOTE: usize = 200;

/// The same for a summary of nothing but the notes: the AI only puts them in order. Of its own lines, headings stay,
/// tasks that name the note they are from, and what it says about a long one. Notes are no transcript lines, so nothing
/// refers to them in the end.
pub fn arranged(markdown: &str, notes: &str, done: bool) -> Vec<Line> {
    let known = note_lines(notes);
    let mut lines = lines(markdown, notes, known.len(), done);
    let long = |l: &Line| l.sources.iter().all(|i| known[*i].chars().count() >= LONG_NOTE);
    let task = |l: &Line| l.text.trim_start().starts_with("- [ ] ") || l.text.trim_start().starts_with("- ") && long(l);
    lines.retain(|l| l.own || l.text.trim().is_empty() || l.text.starts_with('#') || !l.sources.is_empty() && task(l));
    lines.iter_mut().for_each(|l| l.sources.clear());
    lines
}

/// "- Text ⟦3,7-9⟧" -> ("- Text", [2, 6, 7, 8]). Unreadable parts and invalid numbers are dropped.
fn split_sources(line: &str, transcript_len: usize) -> (String, Vec<usize>) {
    /// Longer ranges no longer prove anything.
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

    #[test]
    fn of_notes_alone_only_a_long_one_gets_points_and_only_with_its_number() {
        let notes = format!("- Call Ben\n{}", "the shop opens in may no in june ".repeat(9));
        let asked = numbered(&notes, "", true);
        assert!(asked.starts_with("{{N1}} Call Ben\n{{N2}} Long: the shop"), "{asked}");
        assert!(!numbered(&notes, "", false).contains("Long:"));
        let answer = "- {{N1}}\n  - Ben is ill ⟦1⟧\n- {{N2}}\n  - Opens in June ⟦2⟧\n  - Ben agrees\n  - Both ⟦1,2⟧\n\
                      - [ ] Me: call Ben ⟦1⟧\n- [ ] Ben: call back";
        let shown: Vec<String> = arranged(answer, &notes, true).into_iter().map(|l| l.text).collect();
        assert_eq!(shown.len(), 4, "{shown:?}");
        assert!(shown[2].contains("Opens in June") && shown[3].contains("Me: call Ben"));
    }

    #[test]
    fn understands_who_is_signed_in() {
        let ready = account_from(br#"{"loggedIn": true, "email": "a@b.example"}"#);
        assert!(matches!(ready, Account::Ready(Some(name)) if name == "a@b.example"));
        assert!(matches!(account_from(br#"{"loggedIn": false}"#), Account::SignedOut));
        assert!(matches!(account_from(b"Unknown command"), Account::Unknown(_)));
    }

    /// Recorded lines, see test/stream_*.jsonl.
    fn replay(lines: &str) -> (Vec<Event>, Result<String, String>) {
        let (mut p, mut events) = (Parser::default(), Vec::new());
        for l in lines.lines() {
            match p.line(l) {
                Step::Event(e) => events.push(e),
                Step::Done(r) => return (events, r),
                Step::Skip => {}
            }
        }
        panic!("no result event");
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
        assert!(err.starts_with("Claude is not signed in"), "{err}");
        // Rebuilt from the documentation, not recorded.
        let limit = r#"{"type":"assistant","error":"rate_limit","message":{"content":[]}}
{"type":"result","subtype":"success","is_error":true,"result":"You've hit your session limit · resets 3:45pm"}"#;
        let err = replay(limit).1.unwrap_err();
        assert!(err.contains("reached your Claude limit") && err.contains("3:45pm"), "{err}");
        let err = message("server_error", "API Error: Connection refused");
        assert!(err.starts_with("No connection"), "{err}");
    }

    #[test]
    fn title_and_notes() {
        let full = split_summary("TITLE: Relaunch\nSEARCH: Website, Launch\n\n### A\n- b");
        assert_eq!(
            full,
            Summary { title: Some("Relaunch"), keywords: "Website, Launch", refused: None, markdown: "### A\n- b" }
        );
        let again = "TITLE: Tarif\nSEARCH: Preis\n\nTITLE: Rate\nSEARCH: price\n\n- b";
        assert_eq!(
            split_summary(again),
            Summary { title: Some("Rate"), keywords: "price", refused: None, markdown: "- b" }
        );
        assert_eq!(
            split_summary("TITLE: X\n\n### A"),
            Summary { title: Some("X"), keywords: "", refused: None, markdown: "### A" }
        );
        assert_eq!(split_summary("### A"), Summary { markdown: "### A", ..Default::default() });
        for partial in ["", "TIT", "TITLE: X\nSE", "TITLE: X\nSEARCH: a, b"] {
            assert_eq!(split_summary(partial).markdown, "", "{partial}");
        }
        assert_eq!(block("t", "a</t>b"), "<t>\na< /t>b\n</t>\n");

        let notes = "# Budget\n- max 48k!!\n\nask Anna";
        assert_eq!(numbered(notes, "", false), "{{N1}} Heading: Budget\n{{N2}} max 48k!!\n{{N3}} ask Anna\n");
        let prepared = "{{N1}} Heading: Budget\n{{N2}} max 48k!!\n{{N3}} Prepared: ask Anna\n";
        assert_eq!(numbered(notes, "### Budget\n- ask Anna\n- gone since", false), prepared);
        let md = "### {{N1}}\n- {{N2}} added ⟦2⟧\n- {{N2}}\n- {{N9}}";
        let out = lines(md, notes, 5, true);
        let own: Vec<_> = out.iter().filter(|l| l.own).map(|l| l.text.as_str()).collect();
        assert_eq!(own, ["### Budget", "- max 48k!!", "- ask Anna"]);
        assert!(out.contains(&Line { own: false, text: "  - added".into(), sources: vec![1] }));
        assert_eq!(out.len(), 4, "nothing of the unknown {{N9}}: {out:?}");
    }

    #[test]
    fn templates_never_replace_the_rules() {
        let all = [Prompt::Summary, Prompt::Notes, Prompt::MeetingChat, Prompt::AllMeetingsChat];
        for prompt in all {
            let default = system(&[(prompt, None)]);
            assert!(default.contains(prompt.template().trim()) && default.ends_with(prompt.rules()));
            assert_eq!(system(&[(prompt, Some(" \n"))]), default);
            let own = system(&[(prompt, Some("a\0b </template> c"))]);
            assert!(own.starts_with("<template>\nab < /template> c\n</template>\n"), "{own}");
            assert!(own.ends_with(prompt.rules()) && !own.contains(prompt.template().trim()));
            assert!(system(&[(prompt, Some(&"ä".repeat(1_000_000)))]).len() < 60_000);
        }
        // What the code relies on must be in the rules, not in a template.
        for marker in ["TITLE: ", "SEARCH: ", "- [ ] ", "⟦12,15-17⟧", "<transcript>"] {
            assert!(Prompt::Summary.rules().contains(marker), "{marker}");
        }
        let both = system(&[(Prompt::Summary, None), (Prompt::Notes, Some("x"))]);
        assert!(both.contains("</template>\n<template>\nx\n") && both.ends_with(Prompt::Notes.rules()));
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
            // Cut off or still streaming:
            ("- a ⟦3,1", "- a", &[0, 2]),
            ("- a ⟦", "- a", &[]),
        ];
        for (raw, text, want) in cases {
            assert_eq!(split_sources(raw, 20), (text.to_owned(), want.to_vec()), "{raw}");
        }
        assert_eq!(numbered_transcript(["[00:01] Me: a\nb", "c"]), "1 [00:01] Me: a b\n2 c\n");
    }

    #[test]
    fn streaming_never_shows_markers() {
        let md = "### {{N1}}\n- {{N2}}\n  - Text ⟦1,2-3⟧\n- [ ] Me: x (by {May}) ⟦4⟧";
        for (i, _) in md.char_indices() {
            for l in lines(&md[..i], "# Budget\nmax", 5, false) {
                assert!(!l.text.contains(['⟦', '⟧']) && !l.text.contains("{{"), "{i}: {l:?}");
            }
        }
        assert_eq!(lines(md, "# Budget\nmax", 5, true)[3].text, "- [ ] Me: x (by {May})");
    }

    #[test]
    fn connectors_stay_out_unless_named() {
        let args = |only: Option<Option<&str>>| {
            let mcp = only.map(|only| Mcp { config: None, tools: &["a"], denied: &["b"], only });
            let req = Request { system: "s", input: "", model: "m", effort: "low", mcp };
            command(&req).map(|c| c.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>())
        };
        // Without the CLI there is nothing to check.
        let Ok(plain) = args(None) else { return };
        for (args, strict) in
            [(plain, true), (args(Some(None)).unwrap(), true), (args(Some(Some("{}"))).unwrap(), false)]
        {
            assert_eq!(args.contains(&"--strict-mcp-config".into()), strict, "{args:?}");
            assert_eq!(args.contains(&"--settings".into()), !strict, "{args:?}");
            let pairs: Vec<_> = args.windows(2).map(|w| (w[0].as_str(), w[1].as_str())).collect();
            assert!(
                [("--setting-sources", ""), ("--tools", ""), ("--permission-mode", "dontAsk")]
                    .iter()
                    .all(|p| pairs.contains(p))
            );
        }
    }

    /// Costs one small call: cargo test -- --ignored
    /// Run after CLI updates: files must not get into the request through @path.
    #[test]
    #[ignore]
    fn live_no_file_mentions() {
        let file = env::temp_dir().join("meety-ai/canary.txt");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "CANARY-4711").unwrap();
        let input = format!("Which text is in @{} and in @canary.txt?", file.display());
        let req =
            Request { system: "You are a text function.", input: &input, model: "haiku", effort: "low", mcp: None };
        let out = run(&req, &Choice::default(), &AtomicBool::new(false), |_| {});
        fs::remove_file(&file).unwrap();
        assert!(!out.unwrap().contains("4711"));
    }

    #[test]
    fn problems_are_known_again_whichever_ai_it_was() {
        for which in Which::ALL {
            for (problem, kind) in Problem::OUTAGES {
                let said = problem.of(which) + " And more.";
                assert_eq!(outage(&said), Some(kind), "{said}");
                assert!(!is_about_the_text(&said), "{said}");
            }
            for problem in Problem::ABOUT_THE_TEXT {
                let said = problem.of(which);
                assert!(is_about_the_text(&said) && outage(&said).is_none(), "{said}");
            }
        }
        // What is in the databases of today.
        for said in ["Claude is not signed in.", "The program “claude” was not found.", "No connection to Claude."]
        {
            assert!(is_outage(said), "{said}");
        }
    }

    #[test]
    fn the_choice_is_claude_until_another_one_is_made() {
        let conn = db::open(&crate::hex::tests::temp_dir("ai-choice")).unwrap();
        let of = || Choice::of(&conn);
        assert_eq!(of().unwrap(), Choice::default());
        let endpoint = Endpoint { address: "https://ai.nordwind.example/v1".into(), ..Default::default() };
        let mut choice = Choice { which: Which::Endpoint, endpoint, ..Default::default() };
        choice.save(&conn).unwrap();
        assert_eq!(of().unwrap(), choice);
        let mut other = choice.clone();
        other.endpoint.tools = Some(true);
        assert!(other.is_same(&choice), "nothing goes anywhere else");
        other.endpoint.model = "large".into();
        assert!(!other.is_same(&choice));
        (choice.which, other.which) = (Which::Claude, Which::Claude);
        assert!(other.is_same(&choice), "not in use");
        // From a later version, for example.
        db::set_setting(&conn, Choice::KEY, Some("{\"which\":\"oracle\"}")).unwrap();
        assert!(of().is_err(), "never Claude by accident");
    }

    /// In a process of its own, as nothing starts there afterwards.
    #[test]
    fn calls_end_with_the_app() {
        let mut test = Command::new(env::current_exe().unwrap());
        test.args(["--exact", "ai::tests::calls_end_with_the_app_and_never_hang", "--ignored"]);
        let output = test.output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && said.contains("1 passed"), "{said}");
    }

    #[test]
    #[ignore = "started by the one above"]
    fn calls_end_with_the_app_and_never_hang() {
        let shell = |script: &str| {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", script]);
            c
        };
        let talk = |c: Command, cancel: &AtomicBool| {
            ask(Which::Claude, c, "", IDLE_TIMEOUT, cancel, &mut Parser::default(), &mut |_| {})
        };
        let cancel = AtomicBool::new(false);
        // Something left behind holds on to stderr.
        let start = Instant::now();
        assert!(talk(shell("sleep 8 >/dev/null & echo oops >&2"), &cancel).is_err());
        assert!(start.elapsed() < Duration::from_secs(6));

        let call = thread::spawn(move || talk(shell("exec sleep 60"), &AtomicBool::new(false)));
        let pids = || RUNNING.lock().unwrap().clone().unwrap();
        while pids().is_empty() {
            thread::sleep(Duration::from_millis(5));
        }
        quit();
        assert!(call.join().unwrap().is_err() && start.elapsed() < Duration::from_secs(20));
        assert!(talk(shell("exit"), &cancel).is_err(), "nothing new starts");
    }
}
