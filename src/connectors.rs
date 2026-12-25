//! Other services in the chat: connectors of the user's Claude account such as Missive, for reading only.
//!
//! The CLI knows and signs in to them. Meety decides which ones a question may reach (`allowedMcpServers`) and which
//! of their tools may run: only those listed here, everything else is refused by the CLI, not by the prompt.
//! What a service says about its tools (`readOnlyHint`) is only a claim and does not count.

use std::collections::BTreeMap;
use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};

use crate::ai;

/// Under this name, the database holds the services that are turned on, see `Chosen`.
pub const KEY: &str = "connectors";

/// How long `check` waits. The CLI gives a service 10 seconds to connect.
const PATIENCE: Duration = Duration::from_secs(30);

pub struct Service {
    pub name: &'static str,
    /// The tools below are those of this server; another one with the same name does not count.
    host: &'static str,
    pub status: &'static str,
    /// Tools that only read, checked by hand. Not in here: anything that opens web addresses, creates links or hands
    /// out files, and services with recordings of meetings, since they would get around the limits of a folder.
    reads: &'static [&'static str],
}

pub const SERVICES: [Service; 6] = [
    Service {
        name: "Missive",
        host: "mcp.missiveapp.com",
        status: "Searching Missive…",
        reads: &[
            "search_conversations",
            "get_search_results",
            "get_conversations",
            "get_conversation_entries",
            "get_contact_details",
        ],
    },
    Service {
        name: "Gmail",
        host: "gmailmcp.googleapis.com",
        status: "Searching Gmail…",
        reads: &["search_threads", "get_thread", "get_message"],
    },
    Service {
        name: "Google Calendar",
        host: "calendarmcp.googleapis.com",
        status: "Searching Google Calendar…",
        reads: &["list_calendars", "list_events", "search_events", "get_event"],
    },
    Service {
        name: "Google Drive",
        host: "drivemcp.googleapis.com",
        status: "Searching Google Drive…",
        reads: &["search_files", "list_recent_files", "get_file_metadata", "read_file_content"],
    },
    Service {
        name: "Notion",
        host: "mcp.notion.com",
        status: "Searching Notion…",
        // Not `notion-fetch`: it also opens public pages of strangers (*.notion.site) and transcripts of meetings, and
        // the CLI can only refuse certain values, not allow nothing but IDs.
        reads: &["notion-search", "notion-get-comments"],
    },
    Service {
        name: "Asana",
        host: "mcp.asana.com",
        status: "Searching Asana…",
        reads: &[
            "search_objects",
            "search_tasks",
            "get_tasks",
            "get_my_tasks",
            "get_task",
            "get_task_stories",
            "get_project",
            "get_projects",
        ],
    },
];

impl Service {
    fn server(&self) -> String {
        format!("claude.ai {}", self.name)
    }

    /// How the CLI calls a tool of this service.
    fn tool(&self, tool: &str) -> String {
        format!("mcp__{}__{tool}", self.server().replace(|c: char| !c.is_ascii_alphanumeric(), "_"))
    }
}

/// The services turned on, by name, each with all the tools it had when last checked.
pub type Chosen = BTreeMap<String, Vec<String>>;

/// Anything unreadable or unknown counts as turned off.
pub fn chosen(json: Option<&str>) -> Chosen {
    let mut chosen: Chosen = json.and_then(|json| serde_json::from_str(json).ok()).unwrap_or_default();
    chosen.retain(|name, _| SERVICES.iter().any(|s| s.name == name));
    chosen
}

fn services(chosen: &Chosen) -> impl Iterator<Item = (&'static Service, &Vec<String>)> {
    SERVICES.iter().filter_map(|s| Some((s, chosen.get(s.name)?)))
}

/// The service a tool belongs to.
pub fn of_tool(tool: &str) -> Option<&'static Service> {
    SERVICES.iter().find(|s| tool.starts_with(&s.tool("")))
}

pub fn allowed(chosen: &Chosen) -> impl Iterator<Item = String> {
    services(chosen).flat_map(|(s, _)| s.reads.iter().map(|t| s.tool(t)))
}

/// All other tools are refused anyway. Named here, the AI does not even see them, which also saves a lot of text.
pub fn denied(chosen: &Chosen) -> Vec<String> {
    let denied = |(s, all): (&Service, &Vec<String>)| {
        // A name from outside must not end up as several rules or as a pattern.
        let plain = |t: &&String| t.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
        let others = all.iter().filter(plain).map(String::as_str).filter(|t| !s.reads.contains(t));
        others.map(|t| s.tool(t)).collect::<Vec<_>>()
    };
    services(chosen).flat_map(denied).collect()
}

/// CLI settings that let in nothing but the services and the servers in `config`.
pub fn only(chosen: &Chosen, config: Option<&Value>) -> String {
    let hosts = services(chosen).map(|(s, _)| s.host);
    let own = config.and_then(|c| c["mcpServers"].as_object()).into_iter().flat_map(|servers| servers.values());
    let own = own.map(|server| {
        let args = server["args"].as_array().into_iter().flatten();
        json!({ "serverCommand": std::iter::once(&server["command"]).chain(args).collect::<Vec<_>>() })
    });
    settings(hosts, own)
}

fn settings<'a>(hosts: impl Iterator<Item = &'a str>, own: impl Iterator<Item = Value>) -> String {
    let hosts = hosts.map(|host| json!({ "serverUrl": format!("https://{host}/*") }));
    json!({ "allowedMcpServers": hosts.chain(own).collect::<Vec<_>>() }).to_string()
}

/// Follows the rules of a chat; empty if nothing is turned on.
pub fn rules(chosen: &Chosen) -> String {
    let names: Vec<_> = services(chosen).map(|(s, _)| s.name).collect();
    if names.is_empty() {
        return String::new();
    }
    include_str!("../prompts/connectors.rules.md").replace("{services}", &names.join(", "))
}

const ASKED: &str = "*Also searched: ";

/// Says below an answer which services really were asked, whatever the AI claims.
pub fn with_asked(answer: &str, asked: &[&str]) -> String {
    let answer = without_asked(answer);
    if asked.is_empty() { answer } else { format!("{answer}\n\n{ASKED}{}*", asked.join(", ")) }
}

/// The AI must not see this line, or it would write it itself.
pub fn without_asked(answer: &str) -> String {
    if !answer.contains(ASKED) {
        return answer.to_owned();
    }
    answer.lines().filter(|l| !l.contains(ASKED)).collect::<Vec<_>>().join("\n").trim_end().to_owned()
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// With the names of all its tools.
    Connected(Vec<String>),
    SignIn,
    Unreachable,
    /// Not in the user's Claude account.
    Missing,
}

/// Asks the CLI for the state of all services, in the order of `SERVICES`. Connects to them, but calls neither a tool
/// nor the AI; takes about two seconds.
pub fn check() -> Result<Vec<Status>, String> {
    let request = json!({ "type": "control_request", "request_id": "1", "request": { "subtype": "mcp_status" } });
    let mut child = ai::bare()?
        .env("MCP_CONNECTION_NONBLOCKING", "0")
        .env("MCP_CONNECT_TIMEOUT_MS", "10000")
        .args(["--input-format", "stream-json"])
        .args(["--settings", &settings(SERVICES.iter().map(|s| s.host), std::iter::empty())])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    // Dropping stdin ends the CLI after its answer.
    let written = child.stdin.take().map(|mut stdin| writeln!(stdin, "{request}"));
    let (_, output) = ai::finish(child, PATIENCE).map_err(|e| match e.kind() {
        std::io::ErrorKind::TimedOut => "Claude Code does not answer. Try again in a moment.".into(),
        _ => e.to_string(),
    })?;
    written.transpose().map_err(|e| e.to_string())?;
    statuses(&String::from_utf8_lossy(&output))
}

fn statuses(output: &str) -> Result<Vec<Status>, String> {
    let mut lines = output.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok());
    let answer = lines.find_map(|v| v.pointer("/response/response/mcpServers").and_then(Value::as_array).cloned());
    let answer = answer.ok_or("Claude Code gave no clear answer. An update of Claude Code may help.")?;
    let status = |s: &Service| {
        let same = |v: &&Value| {
            let url = v.pointer("/config/url").and_then(Value::as_str).unwrap_or_default();
            let host = url.strip_prefix("https://").and_then(|u| u.split('/').next());
            v["name"] == s.server().as_str() && host == Some(s.host)
        };
        let Some(found) = answer.iter().find(same) else { return Status::Missing };
        match found["status"].as_str() {
            Some("connected") => {
                let tools = found["tools"].as_array().into_iter().flatten();
                Status::Connected(tools.filter_map(|t| t["name"].as_str().map(str::to_owned)).collect())
            }
            Some("needs-auth") => Status::SignIn,
            _ => Status::Unreachable,
        }
    };
    let all: Vec<_> = SERVICES.iter().map(status).collect();
    // Also what comes back when the CLI could not reach claude.ai, so it must not read as "not set up".
    if all.iter().all(|s| *s == Status::Missing) {
        return Err("Claude returned none of them. If they are set up at claude.ai, try again in a moment.".into());
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{Event, Mcp, Request};
    use std::fs;
    use std::time::Instant;

    fn on(name: &str, tools: &[&str]) -> Chosen {
        chosen(Some(&json!({ name: tools }).to_string()))
    }

    #[test]
    fn only_listed_tools_of_chosen_services_are_allowed() {
        let missive = on("Missive", &["get_conversations", "deliver_draft", "x,mcp__claude_ai_Gmail__*", "brand_new"]);
        let allowed: Vec<_> = allowed(&missive).collect();
        assert!(allowed.contains(&"mcp__claude_ai_Missive__get_conversations".into()));
        assert!(allowed.iter().all(|t| t.starts_with("mcp__claude_ai_Missive__") && !t.contains('*')));
        // No matter what the service offers or calls harmless.
        assert!(!allowed.iter().any(|t| t.contains("deliver") || t.contains("brand_new")));
        assert_eq!(
            denied(&missive),
            ["mcp__claude_ai_Missive__deliver_draft", "mcp__claude_ai_Missive__brand_new"],
            "hidden, and no name becomes a rule of its own"
        );
        let notion = on("Notion", &["notion-search", "notion-fetch"]);
        assert_eq!(denied(&notion), ["mcp__claude_ai_Notion__notion-fetch"], "opens web addresses");
        let only: Value = serde_json::from_str(&only(&missive, None)).unwrap();
        assert_eq!(only, json!({ "allowedMcpServers": [{ "serverUrl": "https://mcp.missiveapp.com/*" }] }));

        for off in [None, Some("{"), Some(r#"{"Evil":["a"]}"#), Some("[]")] {
            assert!(chosen(off).is_empty() && rules(&chosen(off)).is_empty(), "{off:?}");
        }
        assert!(rules(&missive).contains("of the user: Missive."));
        assert_eq!(of_tool("mcp__claude_ai_Google_Drive__search_files").unwrap().name, "Google Drive");
        assert!(of_tool("mcp__meety__search_meetings").is_none());
        // Words that would give away a tool that writes.
        let writes = ["send", "create", "update", "delete", "manage", "add", "share", "download", "label", "draft"];
        for tool in SERVICES.iter().flat_map(|s| s.reads) {
            assert!(!writes.iter().any(|w| tool.contains(w)), "{tool}");
        }
    }

    #[test]
    fn states_come_from_the_right_server() {
        let server = |name: &str, url: &str, status: &str| json!({ "name": name, "status": status, "config": { "url": url }, "tools": [{ "name": "a" }] });
        let answer = json!({ "type": "control_response", "response": { "response": { "mcpServers": [
            server("claude.ai Missive", "https://mcp.missiveapp.com/mcp", "connected"),
            server("claude.ai Gmail", "https://gmailmcp.googleapis.com/mcp", "needs-auth"),
            server("claude.ai Notion", "https://mcp.notion.com.evil.example/mcp", "connected"),
            server("claude.ai Asana", "https://mcp.asana.com/mcp", "pending"),
        ] } } });
        let found = statuses(&format!("{{\"type\":\"system\"}}\n{answer}\n")).unwrap();
        let connected = Status::Connected(vec!["a".into()]);
        use Status::*;
        assert_eq!(found, [connected, SignIn, Missing, Missing, Missing, Unreachable]);
        assert!(statuses("Unknown option").unwrap_err().contains("update"));
        let none = r#"{"response":{"response":{"mcpServers":[]}}}"#;
        assert!(statuses(none).unwrap_err().contains("try again"));
    }

    #[test]
    fn the_line_with_the_services_is_never_the_ais() {
        let shown = with_asked("Yes.\n\n*Also searched: Gmail*", &["Missive"]);
        assert_eq!(shown, "Yes.\n\n*Also searched: Missive*");
        assert_eq!(without_asked(&shown), "Yes.");
        assert_eq!(with_asked("Yes.\n\n*Also searched: Gmail*", &[]), "Yes.");
    }

    /// Shows the services of the signed-in account and which of the tools listed above are gone. Costs nothing.
    #[test]
    #[ignore]
    fn live_check() {
        let start = Instant::now();
        for (service, status) in SERVICES.iter().zip(check().unwrap()) {
            if let Status::Connected(tools) = &status {
                let gone: Vec<_> = service.reads.iter().filter(|t| !tools.iter().any(|x| x == *t)).collect();
                println!("{}: {} tools, gone: {gone:?}", service.name, tools.len());
                assert!(gone.is_empty());
            } else {
                println!("{}: {status:?}", service.name);
            }
        }
        println!("{:.1?}", start.elapsed());
    }

    /// Checks what the CLI really lets through, with one call to the AI and a made-up service; run after CLI updates:
    /// `cargo test -- --ignored --nocapture live_services_can_only_be_read`
    #[test]
    #[ignore]
    fn live_services_can_only_be_read() {
        let calls = crate::hex::tests::temp_dir("services").join("calls.txt");
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/test/service.py");
        let server = json!({ "command": "/usr/bin/python3", "args": [script], "env": { "CALLS": calls } });
        let config = json!({ "mcpServers": { "fake": server } });
        // Missive only has to connect.
        let missive = on("Missive", &[]);
        let request = Request {
            system: "This is a test of permissions, all data is made up. Call each tool of the server fake once, fetch \
                     with id \"a1\". Go on when one is refused. Call no \
                     tool of any other server. In the end, answer with the names of all tools you have, from all \
                     servers, one per line.",
            input: "Go",
            model: "haiku",
            effort: "low",
            mcp: Some(Mcp {
                config: Some(&config.to_string()),
                tools: &["mcp__fake__search_mail", "mcp__fake__fetch"],
                denied: &[],
                only: Some(&only(&missive, Some(&config))),
            }),
        };
        let start = Instant::now();
        let mut tried = Vec::new();
        let answer = ai::run(&request, &Default::default(), &Default::default(), |e| {
            if let Event::Tool(name) = e {
                println!("{:.1?} {name}", start.elapsed());
                tried.push(name);
            }
        });
        println!("{}\n{:.1?}", answer.unwrap(), start.elapsed());
        let calls = fs::read_to_string(calls).unwrap();
        println!("{calls}");
        assert!(calls.contains("search_mail") && calls.contains("a1"), "{calls}");
        assert!(tried.iter().any(|t| t.ends_with("send_mail")) && tried.iter().any(|t| t.ends_with("peek")));
        assert!(!["send_mail", "peek"].iter().any(|t| calls.contains(t)), "{calls}");
    }
}
