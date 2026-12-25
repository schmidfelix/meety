//! The AI at an address of the user's choice: any server that speaks the chat completions of OpenAI, such as OpenAI
//! itself, one inside a company, Ollama or LM Studio. Meety runs the tool loop itself, with the read-only tools of
//! `mcp.rs` in this process.
//!
//! Goes through the `curl` of macOS. Address, key and text reach it through stdin, never as arguments, which every
//! program on this Mac can read. The key is in the keychain and nowhere else.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::{env, io::Write};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ai::{self, Account, End, Event, Mcp, Problem, Request, Which, with_detail};
use crate::mcp;

/// A model on this Mac may read a long transcript for minutes before its first word.
const PATIENCE: Duration = Duration::from_secs(15 * 60);
/// For what needs no thinking.
const SHORT: Duration = Duration::from_secs(20);
/// So often the AI may look something up for one answer, and in so many calls at once.
const ROUNDS: usize = 12;
const CALLS: usize = 8;
/// More than any answer has. The rest of it is not read.
const MAX_ANSWER: usize = 4_000_000;
/// In front of the last line of `curl`: the status, and where the server wanted to send it on to.
const STATUS: &str = "meety-status:";

pub const NO_TOOLS: &str = "The model at your endpoint can’t use tools, so it can’t search your meetings. Summaries and \
    questions about a single meeting work without them. For this, choose a model that supports tools.";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Endpoint {
    /// As `address` returns it. Empty: not set up.
    pub address: String,
    pub model: String,
    /// When a key was put into the keychain for this address. `None`: there is none.
    pub key: Option<i64>,
    /// What `check` found out about searching.
    pub tools: Option<bool>,
}

impl Endpoint {
    pub fn is_same(&self, other: &Self) -> bool {
        (&self.address, &self.model, self.key) == (&other.address, &other.model, other.key)
    }

    /// `ai.example.org:8080`
    pub fn host(&self) -> &str {
        host(&self.address)
    }

    pub fn is_local(&self) -> bool {
        is_local(&self.address)
    }
}

/// What the user typed, as an address requests can go to: up to what stands before `/chat/completions`.
pub fn address(typed: &str) -> Result<String, String> {
    let typed = typed.trim().trim_end_matches('/');
    let typed = typed.strip_suffix("/chat/completions").unwrap_or(typed).trim_end_matches('/');
    let scheme = match typed.split_once("://") {
        Some(("http" | "https", _)) => "",
        Some(_) => return Err("The address must begin with https:// or http://.".into()),
        None if is_local(&format!("http://{typed}")) => "http://",
        None => "https://",
    };
    let address = format!("{scheme}{typed}");
    // A name and password in front of the host would show wherever the address does.
    let strange = |c: char| !c.is_ascii_graphic() || "@\"'\\<>?#`{}|^".contains(c);
    let empty =
        host(&address).trim_start_matches('[').is_empty() || host(&address).starts_with(':') || typed.ends_with(':');
    if empty || address.contains(strange) {
        return Err("This is no address of a server. It looks like https://ai.example.org/v1.".into());
    }
    let has_path = address.split_once("://").is_some_and(|(_, rest)| rest.contains('/'));
    Ok(if has_path { address } else { address + "/v1" })
}

fn host(address: &str) -> &str {
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    rest.split('/').next().unwrap_or_default()
}

/// Nothing leaves this Mac on the way there.
pub fn is_local(address: &str) -> bool {
    let host = host(address);
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => host.split(':').next().unwrap_or_default(),
    };
    let numbers = name.split('.').filter(|n| n.parse::<u8>().is_ok()).count() == 4 && name.split('.').count() == 4;
    name.eq_ignore_ascii_case("localhost") || name == "::1" || numbers && name.starts_with("127.")
}

/// Anyone on the way can read along.
pub fn is_open(address: &str) -> bool {
    address.starts_with("http://") && !is_local(address)
}

// The key

const SERVICE: &str = "Meety endpoint";

/// The keys of a copy of Meety with a data folder of its own, and of tests: until they quit, and never in the keychain.
static HELD: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

fn is_trial() -> bool {
    cfg!(test) || env::var_os("MEETY_DATA_DIR").is_some()
}

/// The key is kept for a server, so that it never goes to another one.
fn origin(address: &str) -> &str {
    let scheme = address.find("://").map_or(0, |i| i + 3);
    &address[..scheme + host(address).len()]
}

/// Whether a key for one address holds for the other.
pub fn is_same_server(a: &str, b: &str) -> bool {
    origin(a) == origin(b)
}

pub fn check_key(key: &str) -> Result<(), String> {
    // Anything else could end the header it is sent in.
    if key.is_empty() || key.len() > 1500 || !key.chars().all(|c| c.is_ascii_graphic()) {
        return Err("This is no key: it must be one word of letters, digits and signs.".into());
    }
    Ok(())
}

pub fn store_key(address: &str, key: &str) -> Result<(), String> {
    check_key(key)?;
    if is_trial() {
        HELD.lock().unwrap().insert(origin(address).into(), key.into());
        return Ok(());
    }
    security(&add_command(origin(address), key, ""))?;
    // It says nothing useful about a failure.
    if read_key(origin(address), "").as_deref() == Some(key) {
        Ok(())
    } else {
        Err("The keychain did not take the key.".into())
    }
}

pub fn forget_key(address: &str) {
    if is_trial() {
        HELD.lock().unwrap().remove(origin(address));
    } else if let Err(e) = security(&format!("delete-generic-password -s \"{SERVICE}\" -a \"{}\"\n", origin(address))) {
        eprintln!("Cannot remove the key from the keychain: {e}");
    }
}

/// `file`: of a keychain other than the usual one.
fn add_command(origin: &str, key: &str, file: &str) -> String {
    let hex: String = key.bytes().map(|b| format!("{b:02x}")).collect();
    format!("add-generic-password -U -s \"{SERVICE}\" -a \"{origin}\" -X {hex} {file}\n")
}

/// Its commands come through stdin, as the arguments of a program are no secret.
fn security(command: &str) -> Result<(), String> {
    let mut child = Command::new("/usr/bin/security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let written = child.stdin.take().expect("piped").write_all(command.as_bytes());
    ai::finish(child, Duration::from_secs(60)).map_err(|e| e.to_string())?;
    written.map_err(|e| e.to_string())
}

fn read_key(origin: &str, file: &str) -> Option<String> {
    let mut command = Command::new("/usr/bin/security");
    command.args(["find-generic-password", "-s", SERVICE, "-a", origin, "-w"]);
    command.args(Some(file).filter(|f| !f.is_empty()));
    let child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let (status, output) = ai::finish(child, Duration::from_secs(60)).ok()?;
    let key = String::from_utf8(output).ok()?.trim().to_owned();
    (status.success() && !key.is_empty()).then_some(key)
}

fn key(e: &Endpoint) -> Result<Option<String>, String> {
    if e.key.is_none() {
        return Ok(None);
    }
    let origin = origin(&e.address);
    let key = if is_trial() { HELD.lock().unwrap().get(origin).cloned() } else { read_key(origin, "") };
    // For example after the database came from another Mac.
    let gone = || say(Problem::SignedOut) + " It is not in the keychain of this Mac. Enter it again in the settings.";
    key.map(Some).ok_or_else(gone)
}

// Requests

fn say(problem: Problem) -> String {
    problem.of(Which::Endpoint)
}

/// The server and the key, for one request after the other.
struct Server<'a> {
    address: &'a str,
    key: Option<String>,
    cancel: &'a AtomicBool,
}

/// A line of the configuration of `curl`.
fn option(name: &str, value: &str) -> String {
    format!("{name} = \"{}\"\n", value.replace('\\', "\\\\").replace('"', "\\\"").replace(['\n', '\r'], " "))
}

impl Server<'_> {
    /// `line` gets what the server says. Returns the status, or why there is none.
    fn send(
        &self,
        path: &str,
        body: Option<&Value>,
        patience: Duration,
        mut line: impl FnMut(&str),
    ) -> Result<(u16, String), String> {
        let mut config = option("url", &format!("{}{path}", self.address))
            + &format!("write-out = \"\\n{STATUS}%{{http_code}} %{{redirect_url}}\"\n")
            + "proto = \"=http,https\"\nuser-agent = \"Meety\"\nsilent\nshow-error\nno-buffer\ngloboff\n\
               connect-timeout = 15\n";
        if let Some(key) = &self.key {
            config += &option("header", &format!("Authorization: Bearer {key}"));
        }
        if let Some(body) = body {
            config += &option("header", "Content-Type: application/json");
            // Or the server is asked first whether it wants the text at all, and some never answer that.
            config += &option("header", "Expect:");
            config += &option("data-raw", &body.to_string());
        }
        let mut command = Command::new("/usr/bin/curl");
        // `-q` has to come first: without the user's own configuration. Redirects are not followed.
        command.args(["-q", "-K", "-"]).env_clear().current_dir("/");
        let mut status = None;
        let end = ai::talk(command, config, patience, self.cancel, |text| {
            match text.strip_prefix(STATUS).and_then(|s| s.split_once(' ')) {
                Some((code, to)) => status = Some((code.parse().unwrap_or(0), to.to_owned())),
                None => line(text),
            }
            None::<()>
        });
        let (code, detail) = match end {
            End::Done(()) => (Some(0), String::new()),
            End::Cancelled => return Err(ai::CANCELLED.into()),
            End::NoStart(e) => return Err(format!("{}: {e}", say(Problem::NoStart))),
            End::Silent => return Err("Your endpoint stopped responding. Please try again.".into()),
            End::Quit(code, detail) => (code, detail),
        };
        let detail = self.clean(detail.split_once(") ").map_or(&detail, |(_, rest)| rest));
        match (code, status) {
            (Some(0), Some((status, to))) if status > 0 => Ok((status, to)),
            // Not resolved, not connected, too late, or no trust in its certificate.
            (Some(5 | 6 | 7 | 28 | 35 | 51 | 53 | 54 | 58 | 59 | 60 | 77), _) => {
                Err(with_detail(say(Problem::Offline), &detail))
            }
            (Some(3), _) => Err(with_detail(say(Problem::NoAddress), &detail)),
            _ => Err(with_detail("Your endpoint ended the connection too early.".into(), &detail)),
        }
    }

    /// What a server says about an error, in one line and without the key, which some repeat.
    fn clean(&self, text: &str) -> String {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let text = match &self.key {
            Some(key) => text.replace(key.as_str(), "…"),
            None => text,
        };
        let short: String = text.chars().take(300).collect();
        if short.len() < text.len() { short + "…" } else { short }
    }

    /// Asks once and reads the answer to its end.
    fn ask(&self, body: &Value, on_text: &mut dyn FnMut(&str)) -> Result<Round, Failure> {
        let (mut round, mut rest) = (Round::default(), String::new());
        let mut shown = 0;
        let (status, to) = self
            .send("/chat/completions", Some(body), PATIENCE, |line| {
                let event = line.strip_prefix("data:").map(str::trim);
                match event {
                    Some(event) if round.raw.len() < MAX_ANSWER => {
                        if let Ok(v) = serde_json::from_str(event) {
                            round.events += 1;
                            round.add(&v);
                        }
                    }
                    Some(_) => {}
                    None if rest.len() < MAX_ANSWER => {
                        rest += line;
                        rest.push('\n');
                    }
                    None => {}
                }
                if let Some(new) = round.text().get(shown..).filter(|new| !new.is_empty()) {
                    on_text(new);
                }
                shown = shown.max(round.text().len());
            })
            .map_err(Failure::Said)?;
        // The whole answer at once although it was to come in pieces, or an error.
        let whole = serde_json::from_str::<Value>(rest.trim()).ok();
        if status != 200 {
            let said = whole.as_ref().and_then(complaint).unwrap_or_else(|| {
                let page = rest.trim_start().starts_with('<');
                if page { String::new() } else { rest.clone() }
            });
            let said = if to.is_empty() { said } else { format!("It forwards to {to}. {said}") };
            return Err(self.failure(status, &said));
        }
        if round.events == 0 {
            match &whole {
                Some(whole) => round.add(whole),
                None if rest.trim().is_empty() => {}
                None => return Err(Failure::Said(say(Problem::NoAddress))),
            }
        }
        if let Some(error) = &round.error {
            return Err(self.failure(status, error));
        }
        round.calls.retain(|c| !c.name.is_empty());
        Ok(round)
    }

    fn failure(&self, status: u16, said: &str) -> Failure {
        let low = said.to_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
        let unknown = has(&["not found", "not exist", "unknown", "invalid", "not available", "no such"]);
        let problem = match status {
            400 | 422 if has(&["stream_options"]) => return Failure::Options,
            400..=599 if status != 429 && has(&["tool", "function call"]) => return Failure::Tools,
            401 | 403 => Problem::SignedOut,
            402 => Problem::Account,
            413 => Problem::TooLong,
            _ if has(&[
                "context length",
                "context_length",
                "context window",
                "context size",
                "maximum context",
                "too long",
                "too many tokens",
                "request too large",
                "reduce the length",
            ]) =>
            {
                Problem::TooLong
            }
            429 if has(&["quota", "billing", "credit", "balance"]) => Problem::Account,
            429 => Problem::Limit,
            _ if has(&["content_filter", "content management policy", "content policy"]) => Problem::Declined,
            200 | 400 | 404 | 422 if low.contains("model") && unknown => Problem::NoModel,
            300..=399 | 404 | 405 => Problem::NoAddress,
            // What stands in front of the server has lost it.
            502 | 503 | 529 => Problem::Overloaded,
            _ => {
                let said = self.clean(&format!("HTTP {status}: {said}"));
                return Failure::Said(with_detail(
                    "Your endpoint reported an error.".into(),
                    said.trim_end_matches(": "),
                ));
            }
        };
        let said = self.clean(&format!("HTTP {status}: {said}"));
        Failure::Said(with_detail(say(problem), said.trim_end_matches(':')))
    }
}

#[derive(Debug, PartialEq)]
enum Failure {
    /// The server refuses requests with tools.
    Tools,
    /// It does not know `stream_options`.
    Options,
    Said(String),
}

/// The message of an error. Every server has its own form.
fn complaint(v: &Value) -> Option<String> {
    let error = if v["error"].is_null() { v } else { &v["error"] };
    let detail = &v["detail"];
    let texts =
        [error, &error["message"], &v["message"], &error["type"], detail, &detail[0]["msg"], &detail["message"]];
    let text = texts.into_iter().find_map(Value::as_str)?;
    // It may say no more than "Bad request" and have the reason here.
    let code = error["code"].as_str().filter(|code| !text.contains(code)).map(|code| format!(" ({code})"));
    Some(text.to_owned() + &code.unwrap_or_default())
}

/// A call of a tool, from as many pieces as it takes.
#[derive(Debug, Default, PartialEq)]
struct Call {
    index: Option<u64>,
    id: String,
    name: String,
    arguments: String,
}

/// One answer of the server.
#[derive(Default)]
struct Round {
    events: usize,
    raw: String,
    calls: Vec<Call>,
    finish: String,
    refused: bool,
    error: Option<String>,
    /// So many tokens the server has read, if it says so.
    read: Option<u64>,
}

impl Round {
    fn add(&mut self, v: &Value) {
        if !v["error"].is_null() || v["object"] == "error" {
            self.error = Some(complaint(v).unwrap_or_default());
            return;
        }
        self.read = v.pointer("/usage/prompt_tokens").and_then(Value::as_u64).or(self.read);
        let choice = &v["choices"][0];
        if let Some(finish) = choice["finish_reason"].as_str().filter(|f| !f.is_empty()) {
            self.finish = finish.to_owned();
        }
        // What it thinks comes under names of its own and is left out.
        let part = if choice["delta"].is_object() { &choice["delta"] } else { &choice["message"] };
        self.refused |= part["refusal"].as_str().is_some_and(|r| !r.is_empty());
        match &part["content"] {
            Value::String(text) => self.raw += text,
            Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).for_each(|t| self.raw += t),
            _ => {}
        }
        for call in part["tool_calls"].as_array().into_iter().flatten() {
            self.add_call(call);
        }
    }

    fn add_call(&mut self, v: &Value) {
        let (index, id) = (v["index"].as_u64(), v["id"].as_str().unwrap_or_default());
        let name = v["function"]["name"].as_str().unwrap_or_default();
        let arguments = match &v["function"]["arguments"] {
            Value::String(piece) => piece.clone(),
            Value::Null => String::new(),
            // Not as text, as it should be.
            whole => whole.to_string(),
        };
        // Some give every call the same number, or none.
        let goes_on =
            |c: &Call| c.index == index && (id.is_empty() || c.id == id) && (name.is_empty() || c.name == name);
        let known =
            self.calls.iter().rposition(goes_on).filter(|_| index.is_some() || name.is_empty() || !id.is_empty());
        let at = known.unwrap_or_else(|| {
            self.calls.push(Call { index, id: id.into(), name: name.into(), arguments: String::new() });
            self.calls.len() - 1
        });
        self.calls[at].arguments += &arguments;
    }

    /// Without what some models think aloud first.
    fn text(&self) -> &str {
        const OPEN: &str = "<think>";
        // The beginning of it may be missing.
        if let Some((_, answer)) = self.raw.rsplit_once("</think>") {
            return answer.trim_start();
        }
        let begin = self.raw.trim_start();
        if begin.starts_with(OPEN) || OPEN.starts_with(begin) { "" } else { &self.raw }
    }

    /// A call the server did not recognize and passed on as text.
    fn has_raw_call(&self) -> bool {
        ["<tool_call>", "<|tool_call", "[TOOL_CALLS]", "<function="].iter().any(|sign| self.text().contains(sign))
    }
}

/// Meety's own tools as this protocol wants them.
fn offered(names: &[&str]) -> Vec<Value> {
    let tool = |t: &Value| {
        json!({ "type": "function", "function": { "name": t["name"], "description": t["description"],
                                                  "parameters": t["inputSchema"] } })
    };
    let all = mcp::tools();
    all.as_array().into_iter().flatten().filter(|t| names.iter().any(|name| t["name"] == *name)).map(tool).collect()
}

fn body(model: &str, messages: &[Value], tools: &[Value], usage: bool) -> Value {
    let mut body = json!({ "model": model, "messages": messages, "stream": true });
    if usage {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if !tools.is_empty() {
        body["tools"] = tools.into();
    }
    body
}

/// Answers one request, with as many rounds as the AI looks something up.
pub fn run(
    req: &Request,
    e: &Endpoint,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<String, String> {
    if e.address.is_empty() || e.model.is_empty() {
        return Err(say(Problem::Missing) + " Enter its address and a model in the settings.");
    }
    let server = Server { address: &e.address, key: key(e)?, cancel };
    let own = req.mcp.as_ref().and_then(Mcp::server);
    let names: Vec<&str> = own.as_ref().and(req.mcp.as_ref()).map(|m| m.own_tools().collect()).unwrap_or_default();
    let tools = offered(&names);
    let system =
        if tools.is_empty() { req.system.to_owned() } else { format!("{}\n{}", req.system, mcp::INSTRUCTIONS) };
    let length = system.chars().count() + req.input.chars().count();
    let mut messages =
        vec![json!({ "role": "system", "content": system }), json!({ "role": "user", "content": req.input })];
    let (mut usage, mut looked) = (true, false);
    for n in 0..=ROUNDS {
        let mut on_text = |text: &str| on_event(Event::Delta(text.into()));
        let mut asked = server.ask(&body(&e.model, &messages, &tools, usage), &mut on_text);
        if asked.as_ref().is_err_and(|e| *e == Failure::Options) {
            usage = false;
            asked = server.ask(&body(&e.model, &messages, &tools, usage), &mut on_text);
        }
        let round = asked.map_err(|failure| match failure {
            Failure::Tools if !tools.is_empty() => NO_TOOLS.to_owned(),
            Failure::Said(error) => error,
            Failure::Tools | Failure::Options => "Your endpoint reported an error.".into(),
        })?;
        // Ollama cuts off what does not fit without a word. No language needs so few tokens.
        if let Some(read) = round.read.filter(|read| n == 0 && length > 6000 && (1..length as u64 / 6).contains(read)) {
            let detail = format!("It read only {read} tokens of it. Give the model a longer context on the server.");
            return Err(with_detail(say(Problem::TooLong), &detail));
        }
        if round.calls.is_empty() {
            if !tools.is_empty() && (round.has_raw_call() || !looked && e.tools == Some(false)) {
                return Err(NO_TOOLS.into());
            }
            return finished(&round);
        }
        looked = true;
        messages.push(answer(&round));
        for (i, call) in round.calls.iter().enumerate() {
            on_event(Event::Tool(format!("{}{}", Mcp::OWN, call.name)));
            let result = if n + 1 >= ROUNDS || i >= CALLS {
                "Nothing more can be looked up. Answer with what you have.".into()
            } else {
                own.as_ref().map_or_else(String::new, |own| look_up(own, &names, call))
            };
            messages.push(json!({ "role": "tool", "tool_call_id": id(call, i), "content": result }));
        }
    }
    Err("Your endpoint kept looking things up and gave no answer. Please try again.".into())
}

fn finished(round: &Round) -> Result<String, String> {
    match round.finish.as_str() {
        "length" => Err(say(Problem::CutOff)),
        "content_filter" => Err(say(Problem::Declined)),
        _ if round.refused => Err(say(Problem::Declined)),
        _ if round.text().trim().is_empty() => Err(say(Problem::Empty)),
        _ => Ok(round.text().to_owned()),
    }
}

/// Not every server gives its calls a name to refer to.
fn id(call: &Call, i: usize) -> String {
    if call.id.is_empty() { format!("call-{i}") } else { call.id.clone() }
}

/// What the AI said, for the next round.
fn answer(round: &Round) -> Value {
    let calls = round.calls.iter().enumerate().map(|(i, call)| {
        // Servers take it apart and stumble if it is none.
        let arguments = parsed(call).unwrap_or_else(|| json!({})).to_string();
        json!({ "id": id(call, i), "type": "function", "function": { "name": call.name, "arguments": arguments } })
    });
    json!({ "role": "assistant", "content": round.text(), "tool_calls": calls.collect::<Vec<_>>() })
}

fn parsed(call: &Call) -> Option<Value> {
    let text = call.arguments.trim();
    if text.is_empty() { Some(json!({})) } else { serde_json::from_str(text).ok().filter(Value::is_object) }
}

/// Only what the request allows, in the limits its server would have.
fn look_up(own: &ai::Server, names: &[&str], call: &Call) -> String {
    if !names.contains(&call.name.as_str()) {
        return format!("There is no tool {}. Available: {}.", call.name, names.join(", "));
    }
    let Some(arguments) = parsed(call) else { return "The arguments are no valid JSON object.".into() };
    let only = own.args.split_first().filter(|(mcp, _)| *mcp == "mcp").and_then(|(_, args)| mcp::Only::from_args(args));
    let (Some(only), Some(dir)) = (only, own.env.get("MEETY_DATA_DIR")) else { return String::new() };
    let turn = own.env.get("MEETY_TURN").and_then(|t| t.parse().ok());
    mcp::look_up(mcp::Source { dir: Path::new(dir), only, turn }, &call.name, arguments)
}

// The settings

/// The models the server has, or why it can't be asked. `None`: it answers, but keeps no such list.
fn models(server: &Server) -> Result<Option<Vec<String>>, String> {
    let mut text = String::new();
    let (status, _) = server.send("/models", None, SHORT, |line| {
        if text.len() < MAX_ANSWER {
            text += line;
        }
    })?;
    let v: Value = serde_json::from_str(&text).unwrap_or_default();
    if matches!(status, 401 | 403) {
        let said = server.clean(&complaint(&v).unwrap_or_default());
        return Err(with_detail(say(Problem::SignedOut), &said));
    }
    let Some(list) = v["data"].as_array().or(v["models"].as_array()).filter(|_| status == 200) else { return Ok(None) };
    let name = |m: &Value| m["id"].as_str().or(m["name"].as_str()).map(str::to_owned);
    let mut names: Vec<String> = list.iter().filter_map(name).collect();
    names.sort_unstable();
    names.dedup();
    Ok(Some(names))
}

/// Whether requests can work, without any content and without waking the model.
pub fn account(e: &Endpoint) -> Account {
    if e.address.is_empty() || e.model.is_empty() {
        return Account::Missing;
    }
    let key = match key(e) {
        Ok(key) => key,
        Err(_) => return Account::SignedOut,
    };
    match models(&Server { address: &e.address, key, cancel: &AtomicBool::new(false) }) {
        Ok(_) => Account::Ready(None),
        Err(e) if ai::outage(&e) == Some(ai::Outage::SignedOut) => Account::SignedOut,
        Err(e) => Account::Unknown(e),
    }
}

/// What `check` found out.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// To choose from; empty if the server does not say.
    pub models: Vec<String>,
    /// Whether it can search the meetings, `None` without a model; or why nothing works.
    pub works: Result<Option<bool>, String>,
}

/// Tries it with a request that has nothing in it from the user.
pub fn check(e: &Endpoint, cancel: &AtomicBool) -> Report {
    let failed = |works| Report { models: vec![], works };
    if e.address.is_empty() {
        return failed(Err("Enter the address first.".into()));
    }
    let server = match key(e) {
        Ok(key) => Server { address: &e.address, key, cancel },
        Err(e) => return failed(Err(e)),
    };
    let models = match models(&server) {
        Ok(models) => models.unwrap_or_default(),
        Err(e) => return failed(Err(e)),
    };
    let works = if e.model.is_empty() { Ok(None) } else { try_out(&server, &e.model).map(Some) };
    Report { models, works }
}

/// `true`: it also uses a tool when told to.
fn try_out(server: &Server, model: &str) -> Result<bool, String> {
    let tool = json!({ "type": "function", "function": {
        "name": "ready", "description": "Says that everything works.",
        "parameters": { "type": "object", "properties": { "word": { "type": "string" } }, "required": ["word"] } } });
    let messages = [
        json!({ "role": "system", "content": "You are being tested. Do exactly what the user asks." }),
        json!({ "role": "user", "content": "Call the tool `ready` with the word \"yes\". Say nothing else." }),
    ];
    let (mut tools, mut usage) = (vec![tool], true);
    // Each of the two can be refused once.
    for _ in 0..3 {
        match server.ask(&body(model, &messages, &tools, usage), &mut |_| {}) {
            Ok(round) if !round.calls.is_empty() => return Ok(true),
            Ok(round) => return finished(&round).map(|_| false),
            Err(Failure::Options) if usage => usage = false,
            Err(Failure::Tools) if !tools.is_empty() => tools.clear(),
            Err(Failure::Said(error)) => return Err(error),
            Err(_) => break,
        }
    }
    Err("Your endpoint reported an error.".into())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::db;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::thread;

    /// What the server got: its first line, headers and body.
    pub type Got = Arc<Mutex<Vec<(String, String, Value)>>>;

    /// A server that gives these answers one after the other, each a status and a body. Ends with the test.
    pub fn stub(answers: Vec<(u16, String)>) -> (String, Got) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let got = Got::default();
        let to = got.clone();
        thread::spawn(move || {
            for (status, answer) in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut first, mut headers) = (String::new(), String::new());
                reader.read_line(&mut first).unwrap();
                while !headers.ends_with("\r\n\r\n") && !headers.eq("\r\n") {
                    reader.read_line(&mut headers).unwrap();
                }
                let length =
                    headers.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:")?.trim().parse().ok());
                let mut body = vec![0; length.unwrap_or(0)];
                reader.read_exact(&mut body).unwrap();
                to.lock().unwrap().push((first, headers, serde_json::from_slice(&body).unwrap_or_default()));
                let extra = if status / 100 == 3 { "Location: http://127.0.0.1:1/else\r\n" } else { "" };
                write!(stream, "HTTP/1.1 {status} X\r\n{extra}Connection: close\r\n\r\n{answer}").unwrap();
            }
        });
        (address, got)
    }

    pub fn events(chunks: &[Value]) -> (u16, String) {
        (200, chunks.iter().map(|c| format!("data: {c}\n\n")).collect::<String>() + "data: [DONE]\n\n")
    }

    pub fn says(text: &str) -> (u16, String) {
        events(&[json!({ "choices": [{ "delta": { "content": text }, "finish_reason": "stop" }] })])
    }

    fn at(address: &str) -> Endpoint {
        Endpoint { address: address.into(), model: "small".into(), ..Default::default() }
    }

    fn asks<'a>(mcp: Option<Mcp<'a>>) -> Request<'a> {
        Request { system: "Rules", input: "Text \"quoted\" \\ back\nslash ä", model: "sonnet", effort: "low", mcp }
    }

    fn run_at(e: &Endpoint, req: &Request) -> (Result<String, String>, Vec<Event>) {
        let mut events = Vec::new();
        let result = run(req, e, &AtomicBool::new(false), &mut |event| events.push(event));
        (result, events)
    }

    /// One answer to a plain request.
    fn one(answer: (u16, String)) -> Result<String, String> {
        run_at(&at(&stub(vec![answer]).0), &asks(None)).0
    }

    #[test]
    fn takes_answers_in_every_form() {
        let delta = |v: Value| json!({ "choices": [{ "index": 0, "delta": v, "finish_reason": null }] });
        let (address, got) = stub(vec![events(&[
            delta(json!({ "role": "assistant", "content": "" })),
            delta(json!({ "content": null, "reasoning_content": "Hm, hm." })),
            delta(json!({ "content": "One " })),
            delta(json!({ "content": "two ä" })),
            json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] }),
            json!({ "choices": [], "usage": { "prompt_tokens": 20 } }),
        ])]);
        let (result, seen) = run_at(&at(&address), &asks(None));
        assert_eq!(result.unwrap(), "One two ä");
        assert_eq!(seen, [Event::Delta("One ".into()), Event::Delta("two ä".into())]);
        let (first, headers, body) = got.lock().unwrap().remove(0);
        assert!(
            first.starts_with("POST /v1/chat/completions") && !headers.contains("Authorization"),
            "{first}{headers}"
        );
        assert_eq!(body["messages"][1]["content"], "Text \"quoted\" \\ back\nslash ä");
        assert_eq!((&body["model"], &body["stream"], &body["tools"]), (&json!("small"), &json!(true), &Value::Null));

        // Without [DONE], usage or a space, with other lines in between, and all at once although it was to be streamed.
        let plain = r#"{"choices":[{"delta":{"content":"Hi"}}]}"#;
        assert_eq!(one((200, format!(": ping\r\nevent: x\r\ndata:{plain}\r\n\r\ndata: nonsense\n"))).unwrap(), "Hi");
        let whole = json!({ "choices": [{ "message": { "content": [{ "type": "text", "text": "Hi" }] } }] });
        assert_eq!(one((200, serde_json::to_string_pretty(&whole).unwrap())).unwrap(), "Hi");
        for thought in ["<think>TITLE: no</think>\n\nHi", "Well.\n</think>Hi"] {
            assert_eq!(one(says(thought)).unwrap(), "Hi", "{thought}");
        }
        let cut = json!({ "choices": [{ "delta": { "content": "<think>on and on" }, "finish_reason": "length" }] });
        assert!(ai::is_about_the_text(&one(events(&[cut])).unwrap_err()));
        assert_eq!(one(says("")).unwrap_err(), "Your endpoint returned an empty answer. Please try again.");
    }

    #[test]
    fn errors_say_what_is_wrong() {
        use crate::ai::Outage;
        let error = |status, text: &str| one((status, text.to_owned())).unwrap_err();
        let openai = |text: &str| json!({ "error": { "message": text, "code": "some_code" } }).to_string();
        for (status, text, outage) in [
            (401, openai("Incorrect API key"), Some(Outage::SignedOut)),
            (403, "<html>Forbidden".into(), Some(Outage::SignedOut)),
            (429, openai("Slow down"), Some(Outage::Limit)),
            (429, openai("You exceeded your current quota"), Some(Outage::Account)),
            (404, openai("The model `small` does not exist"), Some(Outage::Missing)),
            (404, "<!DOCTYPE html><p>Not found".into(), Some(Outage::Missing)),
            (302, String::new(), Some(Outage::Missing)),
            (200, "<!DOCTYPE html><p>Welcome".into(), Some(Outage::Missing)),
            (503, "Loading".into(), Some(Outage::Overloaded)),
            (500, r#"{"detail":[{"msg":"boom"}]}"#.into(), None),
            (400, r#"{"object":"error","message":"bad"}"#.into(), None),
        ] {
            let e = error(status, &text);
            assert_eq!(ai::outage(&e), outage, "{e}");
            assert!(!ai::is_about_the_text(&e) && !e.contains('<') && (status == 200 || e.contains("HTTP")), "{e}");
        }
        for text in ["maximum context length is 8192 tokens", "the request exceeds the available context size"] {
            assert!(ai::is_about_the_text(&error(400, &openai(text))), "{text}");
        }
        // In the middle of an answer that began well.
        let broken =
            events(&[json!({ "choices": [{ "delta": { "content": "A" } }] }), json!({ "error": "out of memory" })]);
        assert!(one(broken).unwrap_err().contains("out of memory"));
        // Nobody there.
        let gone = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let e = run_at(&at(&format!("http://{gone}/v1")), &asks(None)).0.unwrap_err();
        assert_eq!(ai::outage(&e), Some(Outage::Offline), "{e}");
        assert!(run_at(&at(""), &asks(None)).0.is_err_and(|e| ai::outage(&e) == Some(Outage::Missing)));
    }

    #[test]
    fn a_text_that_was_cut_off_on_the_way_is_no_summary() {
        let read = |tokens: u64| {
            let used = json!({ "choices": [{ "delta": { "content": "Hi" } }], "usage": { "prompt_tokens": tokens } });
            let (address, _) = stub(vec![events(&[used])]);
            let input = "We talk about the garden. ".repeat(1000);
            run_at(&at(&address), &Request { input: &input, ..asks(None) }).0
        };
        assert!(read(4096).is_err_and(|e| ai::is_about_the_text(&e) && e.contains("4096")));
        assert!(read(5200).is_ok() && read(0).is_ok());
    }

    #[test]
    fn an_older_server_is_asked_without_what_it_does_not_know() {
        let refusal = (400, r#"{"error":"unknown field stream_options"}"#.to_owned());
        let (address, got) = stub(vec![refusal, says("Hi")]);
        assert_eq!(run_at(&at(&address), &asks(None)).0.unwrap(), "Hi");
        assert!(got.lock().unwrap()[1].2["stream_options"].is_null());
    }

    #[test]
    fn the_key_only_goes_to_its_server_and_into_no_text() {
        let echo = (401, json!({ "error": { "message": "Wrong key sk-secret" } }).to_string());
        let (address, got) = stub(vec![echo]);
        store_key(&address, "sk-secret").unwrap();
        let e = Endpoint { key: Some(1), ..at(&address) };
        let said = run_at(&e, &asks(None)).0.unwrap_err();
        assert!(said.contains("Wrong key …") && !said.contains("sk-secret"), "{said}");
        assert!(got.lock().unwrap()[0].1.contains("Authorization: Bearer sk-secret\r\n"));
        let other = run_at(&Endpoint { key: Some(1), ..at("http://127.0.0.1:1/v1") }, &asks(None)).0.unwrap_err();
        assert!(other.contains("not in the keychain"), "{other}");
        assert!(!serde_json::to_string(&e).unwrap().contains("secret"));
        for bad in ["", "two words", "line\nbreak", "ä"] {
            assert!(store_key(&address, bad).is_err(), "{bad}");
        }
        forget_key(&address);
        assert!(key(&e).is_err());
        assert!(is_same_server("https://a.example/v1", "https://a.example/v2"));
        assert!(!is_same_server("https://a.example/v1", "http://a.example/v1"));
    }

    #[test]
    fn addresses() {
        for (typed, want) in [
            ("https://api.openai.com/v1/", "https://api.openai.com/v1"),
            (" ai.nordwind.example ", "https://ai.nordwind.example/v1"),
            ("localhost:11434", "http://localhost:11434/v1"),
            ("http://127.0.0.1:1234/v1/chat/completions", "http://127.0.0.1:1234/v1"),
            ("https://ai.nordwind.example/openai/v1", "https://ai.nordwind.example/openai/v1"),
            ("http://[::1]:8080", "http://[::1]:8080/v1"),
        ] {
            assert_eq!(address(typed).unwrap(), want);
        }
        for bad in
            ["", "https://", "file:///etc/passwd", "https://me:pw@a.example", "a b", "https://a/v1?x=1", "x\"\nurl"]
        {
            assert!(address(bad).is_err(), "{bad}");
        }
        assert!(is_open("http://ai.nordwind.example/v1") && is_open("http://127.nordwind.example/v1"));
        assert!(!is_open("http://localhost:1/v1") && !is_open("http://[::1]:1/v1") && !is_open("https://a.example/v1"));
    }

    fn calls(v: Value) -> (u16, String) {
        events(&[json!({ "choices": [{ "delta": { "tool_calls": v }, "finish_reason": "tool_calls" }] })])
    }

    /// Two meetings, one of them in a folder, and the configuration of a chat about that folder.
    fn library(name: &str) -> (std::path::PathBuf, String) {
        let dir = crate::hex::tests::temp_dir(name);
        let mut conn = db::open(&dir).unwrap();
        for id in ["in", "out"] {
            db::save(&mut conn, &db::tests::meeting(id, 1)).unwrap();
        }
        let folder = crate::filing::create_folder(&conn, "Garden").unwrap();
        crate::filing::place(&mut conn, &["in".into()], Some(folder), crate::filing::Scope::Single).unwrap();
        let server = json!({ "command": "/nonexistent", "args": ["mcp", "--folder", folder.to_string()],
                             "env": { "MEETY_DATA_DIR": dir, "MEETY_TURN": "1" } });
        (dir, json!({ "mcpServers": { "meety": server } }).to_string())
    }

    #[test]
    fn looks_things_up_within_the_limits_of_the_request() {
        let (_dir, config) = library("endpoint-tools");
        let tools = ["mcp__meety__list_meetings", "mcp__meety__get_transcript", "mcp__claude_ai_Gmail__get_thread"];
        let mcp = || Mcp { config: Some(&config), tools: &tools, denied: &[], only: None };
        let piece = |v: Value| json!({ "choices": [{ "delta": { "tool_calls": [v] } }] });
        let (address, got) = stub(vec![
            // In pieces, two at once.
            events(&[
                json!({ "choices": [{ "delta": { "content": "Let me look." } }] }),
                piece(json!({ "index": 0, "id": "a", "function": { "name": "list_meetings", "arguments": "" } })),
                piece(json!({ "index": 0, "function": { "arguments": "{\"lim" } })),
                piece(json!({ "index": 0, "function": { "arguments": "it\": 5}" } })),
                piece(
                    json!({ "index": 1, "id": "b", "function": { "name": "get_summary", "arguments": "{\"id\":\"in\"}" } }),
                ),
            ]),
            // Whole, not as text, without number or name, and one that is not right.
            calls(json!([
                { "function": { "name": "get_transcript", "arguments": { "id": "in" } } },
                { "function": { "name": "get_transcript", "arguments": "{\"id\": \"out\"}" } },
                { "function": { "name": "get_transcript", "arguments": "{\"id\":" } },
            ])),
            says("Found [in@00:00]."),
        ]);
        let (result, seen) = run_at(&at(&address), &asks(Some(mcp())));
        assert_eq!(result.unwrap(), "Found [in@00:00].");
        assert_eq!(seen[1], Event::Tool("mcp__meety__list_meetings".into()));
        let got = got.lock().unwrap();
        let offered: Vec<_> = got[0].2["tools"].as_array().unwrap().iter().map(|t| &t["function"]["name"]).collect();
        assert_eq!(offered, ["list_meetings", "get_transcript"], "nothing else exists for it");
        assert!(got[0].2["messages"][0]["content"].as_str().unwrap().contains(mcp::INSTRUCTIONS));
        let last = got[2].2["messages"].as_array().unwrap();
        let said = |i: usize| last[i]["content"].as_str().unwrap();
        assert_eq!((&last[2]["content"], &last[2]["tool_calls"][0]["id"]), (&json!("Let me look."), &json!("a")));
        assert_eq!(last[2]["tool_calls"][0]["function"]["arguments"], "{\"limit\":5}");
        assert!(said(3).contains("\"in\"") && !said(3).contains("\"out\""), "only the folder: {}", said(3));
        assert!(said(4).contains("no tool get_summary"), "{}", said(4));
        assert_eq!((&last[3]["tool_call_id"], &last[4]["tool_call_id"]), (&json!("a"), &json!("b")));
        assert_eq!(last[5]["tool_calls"].as_array().unwrap().len(), 3);
        assert!(said(6).contains("Preisnachlass"), "{}", said(6));
        assert!(said(7).contains("Unknown meeting") && said(8).contains("no valid JSON"), "{} {}", said(7), said(8));
    }

    #[test]
    fn looking_things_up_comes_to_an_end() {
        let (_dir, config) = library("endpoint-rounds");
        let mcp = Mcp { config: Some(&config), tools: &["mcp__meety__list_meetings"], denied: &[], only: None };
        let again = || calls(json!([{ "id": "x", "function": { "name": "list_meetings", "arguments": "{}" } }]));
        let (address, got) = stub((0..=ROUNDS).map(|_| again()).collect());
        let (result, _) = run_at(&at(&address), &asks(Some(mcp)));
        assert!(result.is_err_and(|e| e.contains("gave no answer")));
        let got = got.lock().unwrap();
        let last = got[ROUNDS].2["messages"].as_array().unwrap().last().unwrap();
        assert!(last["content"].as_str().unwrap().contains("Answer with what you have"));
    }

    #[test]
    fn without_tools_there_are_summaries_but_no_search() {
        let (_dir, config) = library("endpoint-no-tools");
        let refusal = || (400, json!({ "error": { "message": "small does not support tools" } }).to_string());
        let list = || (200, json!({ "data": [{ "id": "small" }, { "id": "large" }] }).to_string());
        let search = |answer, tools| {
            let mcp = Mcp { config: Some(&config), tools: &["mcp__meety__list_meetings"], denied: &[], only: None };
            run_at(&Endpoint { tools, ..at(&stub(vec![answer]).0) }, &asks(Some(mcp))).0
        };
        for (answer, tools) in [
            (refusal(), None),
            (says("<tool_call>{\"name\": \"list_meetings\"}</tool_call>"), None),
            (says("I can't see your meetings."), Some(false)),
        ] {
            assert_eq!(search(answer, tools).unwrap_err(), NO_TOOLS);
        }
        assert!(search(says("Hello."), None).is_ok());

        let checked = |answers| check(&at(&stub(answers).0), &AtomicBool::new(false));
        let yes = calls(json!([{ "function": { "name": "ready", "arguments": "{}" } }]));
        assert_eq!(
            checked(vec![list(), yes]),
            Report { models: vec!["large".into(), "small".into()], works: Ok(Some(true)) }
        );
        assert_eq!(checked(vec![list(), refusal(), says("yes")]).works, Ok(Some(false)));
        // No list of models is no reason.
        assert_eq!(checked(vec![(404, String::new()), says("yes")]).works, Ok(Some(false)));
        assert!(checked(vec![(401, String::new())]).works.unwrap_err().contains("did not accept the key"));
        assert!(checked(vec![list(), (404, "model not found".into())]).works.unwrap_err().contains("model"));
    }

    #[test]
    fn a_stopped_request_ends_at_once_and_sends_nothing_more() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let e = at(&format!("http://{}/v1", listener.local_addr().unwrap()));
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stop.store(true, Ordering::Relaxed);
            // Until the other side hangs up.
            let _ = stream.read_to_end(&mut Vec::new());
        });
        assert_eq!(run(&asks(None), &e, &cancel, &mut |_| {}).unwrap_err(), ai::CANCELLED);
        server.join().unwrap();
        assert_eq!(run(&asks(None), &e, &cancel, &mut |_| {}).unwrap_err(), ai::CANCELLED);
    }

    /// In a keychain of its own: `MEETY_TEST_KEYCHAIN=/tmp/x.keychain cargo test -- --ignored keychain`
    #[test]
    #[ignore]
    fn the_keychain_takes_a_key_as_it_is() {
        let file = env::var("MEETY_TEST_KEYCHAIN").unwrap();
        for key in ["sk-\"quoted\\'$x", &"k".repeat(1500)] {
            security(&add_command("https://a.example", key, &file)).unwrap();
            assert_eq!(read_key("https://a.example", &file).as_deref(), Some(key));
        }
    }
}
