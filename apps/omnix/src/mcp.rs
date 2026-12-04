//! `omnix mcp --session <id> --serve <port>` (its boot token read from
//! `OMNIX_MCP_TOKEN`, never a command line argument): a stdio MCP
//! server the Claude Code CLI spawns as its own `--mcp-config` server, and
//! calls as `--permission-prompt-tool mcp__omnix__approve`
//! (`docs/omnix.md` 4.16). Speaks the framing MCP's stdio transport
//! uses (one newline-delimited JSON-RPC 2.0 message per line) and
//! forwards every `tools/call` to this same `omnix serve`
//! over the loopback HTTP routes `serve.rs` adds for it (`POST
//! /sessions/{id}/tool`, `POST /sessions/{id}/permission`), so the calls
//! show up as Omnix rows in that session's own transcript instead of
//! running invisibly inside the CLI.
//!
//! The Omnix tool set offered here is the fixed set `LocalTools` and
//! `SpawnTools` ship (`docs/omnix.md` 4.5, 4.8), described here rather
//! than fetched from the server, since no route exists to ask a running
//! session what its own governed handler currently offers (`serve.rs` has
//! only the two routes this file calls). The one part read afresh on every `tools/list`
//! is `spawn_agent`'s list of `.claude/agents` types, taken from this
//! process's cwd, the session's own (the CLI runs its MCP servers there),
//! as the loop's own tool lists them (`turn::offered_agents`). A
//! tool this list names that the session's own rules deny still comes back
//! `Denied` from `POST .../tool`, the same as it would from any other
//! caller; offering it here is optimistic, not authoritative. `BrainTools`, `BrowserTools`,
//! `ComputerTools` and the skill tools are left out of this static list
//! entirely for the same reason: naming a tool that may not exist on a
//! given session risks a confusing "denied" more than it helps, and the tests
//! here only exercise `apply_patch`
//! and `spawn_agent`; `agent_wait`, `agent_send` and `agent_stop` go with
//! `spawn_agent`. Plugin tools are the exception: `tools/list` asks
//! `GET /plugins` each time and adds every enabled plugin's tools, so a
//! plugin disabled mid session drops out of the next listing
//! (`docs/omnix.md` "Plugins").

use std::io::{self, BufRead, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use omnix::mcp_client::STATELESS_VERSION;
use serde_json::{Value, json};

pub struct McpArgs {
    pub session: String,
    pub port: u16,
    pub token: String,
}

const PROTOCOL_VERSION: &str = "2024-11-05";
const HTTP_TIMEOUT: Duration = Duration::from_secs(11 * 60);

fn tool_specs(cwd: &Path, home: &Path) -> Vec<Value> {
    let types = omnix::conventions::agents::types_text(&crate::turn::offered_agents(cwd, home));
    vec![
        json!({
            "name": "read_file",
            "description": "Reads a text file under the session's root, optionally a line range.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {"type": "integer"},
                    "limit": {"type": "integer"},
                },
                "required": ["path"],
            },
        }),
        json!({
            "name": "list_dir",
            "description": "Lists a directory under the session's root, up to depth 3.",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string"}, "depth": {"type": "integer"}},
            },
        }),
        json!({
            "name": "grep_files",
            "description": "Searches text files under the session's root for a pattern.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string"},
                    "regex": {"type": "boolean"},
                },
                "required": ["pattern"],
            },
        }),
        json!({
            "name": "apply_patch",
            "description": omnix::tools::apply_patch::DESCRIPTION,
            "inputSchema": {
                "type": "object",
                "properties": {"patch": {"type": "string"}},
                "required": ["patch"],
            },
        }),
        json!({
            "name": "run_command",
            "description": "Runs a command under the session's root with no shell, subject to a hardline blocklist.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": {"type": "array", "items": {"type": "string"}},
                    "timeout_secs": {"type": "integer"},
                },
                "required": ["command"],
            },
        }),
        json!({
            "name": "spawn_agent",
            "description": format!("Spawns a background child session under this one and returns its id.\n\n{types}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": {"type": "string"},
                    "subagent_type": {"type": "string", "description": "The agent type to run the task as."},
                    "description": {"type": "string", "description": "A short (3-5 word) description of the task, the child's title."},
                    "capability": {"type": "string"},
                },
                "required": ["task", "description"],
            },
        }),
        // The child ops beside the spawn tool, answered by
        // the session's own `SpawnTools` through `POST .../tool`.
        json!({
            "name": "agent_wait",
            "description": "Waits until a child agent this session spawned ends its turn and returns its final text, or returns `timed_out: true` after `timeout_secs` (default 30, at most 600).",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}, "timeout_secs": {"type": "integer"}},
                "required": ["id"],
            },
        }),
        json!({
            "name": "agent_send",
            "description": "Sends a message to a running child agent this session spawned; it reads it at its next step.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}, "text": {"type": "string"}},
                "required": ["id", "text"],
            },
        }),
        json!({
            "name": "agent_stop",
            "description": "Stops a child agent this session spawned, and every agent under it.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"],
            },
        }),
        json!({
            "name": "approve",
            "description": "Answers a Claude Code permission prompt for this session, through the same approval card an Omnix tool call parks on.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tool_name": {"type": "string"},
                    "input": {"type": "object"},
                    "tool_use_id": {"type": "string"},
                },
                "required": ["tool_name", "input"],
            },
        }),
    ]
}

/// Runs until stdin closes (the CLI exiting its own turn): [`serve`] on
/// this process's stdin and stdout, its cwd the session's.
pub fn run(args: McpArgs) -> Result<()> {
    let client = reqwest::blocking::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("build the bridge's own http client")?;
    let cwd = std::env::current_dir().unwrap_or_default();
    let stdin = io::stdin();
    serve(
        stdin.lock(),
        &mut io::stdout(),
        &client,
        &args,
        &cwd,
        &crate::turn::user_home(),
    )
}

/// Reads one JSON-RPC message per line, answers
/// `initialize`/`tools/list`/`tools/call` on `out` the same way, and drops
/// any notification (no `id`) and any method it does not know silently
/// rather than erroring the whole connection over one line neither side
/// needs. A request carrying the 2026-07-28 `_meta`
/// (a dual era CLI's) is answered as that revision says, `server/discover`
/// included, a result marked `resultType: "complete"` and a list `ttlMs: 0`
/// (it is read afresh every time); a peer that sends `initialize` never
/// carries that `_meta`, so it gets what it always got.
fn serve(
    input: impl BufRead,
    out: &mut impl Write,
    client: &reqwest::blocking::Client,
    args: &McpArgs,
    cwd: &Path,
    home: &Path,
) -> Result<()> {
    let base = format!("http://127.0.0.1:{}", args.port);
    for line in input.lines() {
        let line = line.context("read stdin")?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = request.get("id").cloned();
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let stateless = request["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"]
            .as_str()
            .map(str::to_string);
        if let (Some(version), Some(id)) = (&stateless, &id)
            && version != STATELESS_VERSION
        {
            let msg = json!({"jsonrpc": "2.0", "id": id, "error": {
                "code": -32022,
                "message": "Unsupported protocol version",
                "data": {"supported": [STATELESS_VERSION, PROTOCOL_VERSION], "requested": version},
            }});
            writeln!(out, "{msg}").context("write stdout")?;
            out.flush().context("flush stdout")?;
            continue;
        }
        let stateless = stateless.is_some();
        let complete = |mut result: Value| {
            if stateless {
                result["resultType"] = json!("complete");
            }
            result
        };
        match method {
            "initialize" => write_result(
                out,
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "omnix", "version": env!("CARGO_PKG_VERSION")},
                }),
            )?,
            "server/discover" if stateless => write_result(
                out,
                id,
                complete(json!({
                    "supportedVersions": [STATELESS_VERSION, PROTOCOL_VERSION],
                    "capabilities": {"tools": {}},
                    "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "omnix", "version": env!("CARGO_PKG_VERSION")}},
                    "ttlMs": 0,
                    "cacheScope": "private",
                })),
            )?,
            "notifications/initialized" | "initialized" => {}
            "ping" => write_result(out, id, complete(json!({})))?,
            "tools/list" => {
                let mut tools = tool_specs(cwd, home);
                // The host already refuses a plugin id that could reach a
                // fixed name; skipping one here keeps a listing valid anyway.
                for spec in plugin_tool_specs(client, &base, &args.token) {
                    if !tools.iter().any(|t| t["name"] == spec["name"]) {
                        tools.push(spec);
                    }
                }
                let mut result = json!({"tools": tools});
                if stateless {
                    result["ttlMs"] = json!(0);
                    result["cacheScope"] = json!("private");
                }
                write_result(out, id, complete(result))?
            }
            "tools/call" => {
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let result = call_tool(client, &base, &args.session, &args.token, name, &arguments);
                write_result(out, id, complete(result))?;
            }
            _ => {
                if let Some(id) = id {
                    write_error(out, id, -32601, &format!("method not found: {method}"))?;
                }
            }
        }
    }
    Ok(())
}

/// `approve` forwards to `POST /sessions/{id}/permission`; every other name
/// forwards to `POST /sessions/{id}/tool`. Either call blocking until the
/// server answers, immediately for an allowed or denied call, or after a
/// human's decision for a parked one (`serve.rs`'s `wait_bridge`, up to ten
/// minutes), so this stdio server, and the `claude` child reading its
/// response, both simply wait for the reply the way any other MCP tool call
/// would.
fn call_tool(
    client: &reqwest::blocking::Client,
    base: &str,
    session: &str,
    token: &str,
    name: &str,
    arguments: &Value,
) -> Value {
    if name == "approve" {
        let tool_name = arguments
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let input = arguments.get("input").cloned().unwrap_or_else(|| json!({}));
        // The CLI names the call it is asking about; the card must carry
        // that id so it matches the delegated row the stream already drew
        // (a minted id left the row ticking through the wait).
        let tool_use_id = arguments.get("tool_use_id").and_then(Value::as_str);
        // The CLI consults `--permission-prompt-tool` before *every* tool
        // call it makes, including one of Omnix's own MCP tools (`docs/
        // omnix.md` 4.16 records this: a
        // `spawn_agent` call parked twice, once here and once more when
        // `POST /sessions/{id}/tool` ran its own Governed decision, turning
        // one allow into two approval cards and the second `Proposed` into
        // a hard error). A tool named `mcp__omnix__*` parks on that second
        // route already, which is the one that actually knows this
        // session's rules; answering `allow` here without asking anyone
        // skips the redundant first card instead of asking the operator to
        // approve the same call twice under two different names.
        if tool_name.starts_with("mcp__omnix__") {
            let payload = json!({"behavior": "allow", "updatedInput": input});
            return json!({"content": [{"type": "text", "text": payload.to_string()}]});
        }
        let url = format!("{base}/sessions/{session}/permission");
        let decision = match post(
            client,
            &url,
            token,
            &json!({"tool": tool_name, "input": input, "tool_call_id": tool_use_id}),
        ) {
            Ok(v) => v,
            Err(e) => return tool_result(&format!("permission bridge unreachable: {e:#}"), true),
        };
        let allow = decision
            .get("allow")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let payload = if allow {
            json!({"behavior": "allow", "updatedInput": input})
        } else {
            let reason = decision
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("denied");
            json!({"behavior": "deny", "message": reason})
        };
        return json!({"content": [{"type": "text", "text": payload.to_string()}]});
    }

    let url = format!("{base}/sessions/{session}/tool");
    match post(
        client,
        &url,
        token,
        &json!({"name": name, "input": arguments}),
    ) {
        Ok(v) => {
            let content = v
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            json!({"content": [{"type": "text", "text": content}], "isError": is_error})
        }
        Err(e) => tool_result(&format!("tool bridge unreachable: {e:#}"), true),
    }
}

/// Every enabled plugin's tools off `GET /plugins`, in MCP's shape; none
/// when the server cannot be read, so the fixed set still lists.
fn plugin_tool_specs(client: &reqwest::blocking::Client, base: &str, token: &str) -> Vec<Value> {
    let rows = client
        .get(format!("{base}/plugins"))
        .bearer_auth(token)
        .send()
        .and_then(|r| r.json::<Value>());
    let Ok(Value::Array(rows)) = rows else {
        return Vec::new();
    };
    rows.iter()
        .filter(|row| row["enabled"] == true)
        .flat_map(|row| row["tools"].as_array().cloned().unwrap_or_default())
        .map(|t| {
            json!({
                "name": t["name"],
                "description": t["description"],
                "inputSchema": t["input_schema"],
            })
        })
        .collect()
}

fn tool_result(text: &str, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

fn post(client: &reqwest::blocking::Client, url: &str, token: &str, body: &Value) -> Result<Value> {
    let resp = client
        .post(url)
        .bearer_auth(token)
        .json(body)
        .send()
        .context("send to omnix serve")?;
    resp.json::<Value>().context("parse omnix serve's response")
}

fn write_result(out: &mut impl Write, id: Option<Value>, result: Value) -> Result<()> {
    // A notification (no `id`) gets no response, per JSON-RPC 2.0.
    let Some(id) = id else { return Ok(()) };
    let msg = json!({"jsonrpc": "2.0", "id": id, "result": result});
    writeln!(out, "{msg}").context("write stdout")?;
    out.flush().context("flush stdout")
}

fn write_error(out: &mut impl Write, id: Value, code: i64, message: &str) -> Result<()> {
    let msg = json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
    writeln!(out, "{msg}").context("write stdout")?;
    out.flush().context("flush stdout")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_specs_names_the_fixed_omnix_set_plus_approve() {
        let empty = tempfile::tempdir().unwrap();
        let names: Vec<String> = tool_specs(empty.path(), empty.path())
            .into_iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect();
        for expected in [
            "read_file",
            "list_dir",
            "grep_files",
            "apply_patch",
            "run_command",
            "spawn_agent",
            "agent_wait",
            "agent_send",
            "agent_stop",
            "approve",
        ] {
            assert!(names.contains(&expected.to_string()), "{names:?}");
        }
    }

    /// On the claude_code route the model sees the bridge's
    /// `spawn_agent`, so its description lists the types the session's cwd
    /// and home define, less a type a deny rule names, as the loop's does.
    #[test]
    fn the_bridges_spawn_agent_lists_the_agent_types_of_its_cwd() {
        let cwd = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let write = |dir: &Path, name: &str, text: &str| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(name), text).unwrap();
        };
        write(
            &cwd.path().join(".claude/agents"),
            "r.md",
            "---\nname: reviewer\ndescription: Reviews diffs\ntools: Read, Grep\n---\nR",
        );
        write(
            &cwd.path().join(".claude/agents"),
            "s.md",
            "---\nname: scout\ndescription: Scouts\n---\nS",
        );
        write(
            &home.path().join(".claude/agents"),
            "u.md",
            "---\nname: userscout\ndescription: A user agent\n---\nU",
        );
        write(
            &cwd.path().join(".claude"),
            "settings.json",
            r#"{"permissions": {"deny": ["Agent(scout)"]}}"#,
        );
        let spawn = tool_specs(cwd.path(), home.path())
            .into_iter()
            .find(|s| s["name"] == "spawn_agent")
            .unwrap();
        let description = spawn["description"].as_str().unwrap();
        assert!(description.contains("- general-purpose: "), "{description}");
        assert!(
            description.contains("- reviewer: Reviews diffs (Tools: Read, Grep)"),
            "{description}"
        );
        assert!(
            description.contains("- userscout: A user agent"),
            "{description}"
        );
        assert!(!description.contains("- scout:"), "{description}");
        assert!(
            spawn["inputSchema"]["properties"]["subagent_type"]["description"].is_string(),
            "{spawn}"
        );
    }

    /// `approve` for one of Omnix's own MCP tools answers `allow` at once, with
    /// no round trip to `POST /sessions/{id}/permission` at all
    /// (`docs/omnix.md` 4.16): the CLI consults `--permission-prompt-tool`
    /// before *every* tool call, including an MCP one, so without this short
    /// circuit a `spawn_agent` call parked twice, once here and once more
    /// through the tool route's own Governed decision. A client with no server
    /// behind it (`base` names a port nothing listens on) still gets an
    /// immediate allow, proving no network call was attempted; a native CLI
    /// tool name (no `mcp__omnix__` prefix) still goes to the wire and comes
    /// back with the connection failure this port always gives.
    #[test]
    fn approve_short_circuits_omnixs_own_tools_with_no_round_trip() {
        let client = reqwest::blocking::Client::builder().build().unwrap();
        let unroutable = "http://127.0.0.1:1";
        let result = call_tool(
            &client,
            unroutable,
            "s1",
            "tok",
            "approve",
            &json!({"tool_name": "mcp__omnix__spawn_agent", "input": {"task": "x"}}),
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).unwrap();
        assert_eq!(payload["behavior"], "allow");
        assert_eq!(result["isError"], Value::Null);

        let native = call_tool(
            &client,
            unroutable,
            "s1",
            "tok",
            "approve",
            &json!({"tool_name": "Bash", "input": {}}),
        );
        let native_text = native["content"][0]["text"].as_str().unwrap();
        assert!(
            native_text.contains("unreachable"),
            "a native tool name still goes to the wire: {native_text}"
        );
    }

    /// A fake `omnix serve` for the bridge: `GET /plugins` lists none,
    /// every `POST` (the tool route) answers `read ok`.
    fn fake_serve() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = io::BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let line = line.trim_end().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(n) = line.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length];
                let _ = std::io::Read::read_exact(&mut reader, &mut body);
                let body = if first.starts_with("GET") {
                    "[]".to_string()
                } else {
                    json!({"content": "read ok", "is_error": false}).to_string()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        port
    }

    /// `lines` through [`serve`] against [`fake_serve`], from an empty
    /// cwd and home: the bytes it writes.
    fn bridge(lines: &[Value]) -> String {
        let (cwd, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let args = McpArgs {
            session: "s".into(),
            port: fake_serve(),
            token: "t".into(),
        };
        let client = reqwest::blocking::Client::new();
        let mut out = Vec::new();
        serve(
            input.as_bytes(),
            &mut out,
            &client,
            &args,
            cwd.path(),
            home.path(),
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    /// A peer that sends `initialize` (the claude
    /// CLI's order) gets byte for byte the lines
    /// `mcp_bridge_before_probe.jsonl` holds: what the bridge wrote before it
    /// probed its peer, driven with these lines against the same fake from
    /// an empty cwd and home.
    #[test]
    fn an_initialize_peer_gets_the_bytes_written_before_discover() {
        let got = bridge(&[
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "2"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "read_file", "arguments": {"path": "a.txt"}}}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "approve", "arguments": {"tool_name": "mcp__omnix__read_file", "input": {"path": "a.txt"}}}}),
            json!({"jsonrpc": "2.0", "id": 5, "method": "ping"}),
        ]);
        let before = include_str!("mcp_bridge_before_probe.jsonl")
            .replace("\r\n", "\n")
            .replace(
                r#""version":"0.2.0""#,
                &format!(r#""version":"{}""#, env!("CARGO_PKG_VERSION")),
            );
        assert_eq!(got, before);
    }

    /// A request carrying the 2026-07-28 `_meta` gets
    /// `server/discover`, results marked complete and a list's cache
    /// fields; another version gets -32022 with both the bridge speaks.
    #[test]
    fn a_stateless_peer_is_answered_as_2026_07_28_says() {
        let meta = |v: &str| json!({"io.modelcontextprotocol/protocolVersion": v, "io.modelcontextprotocol/clientCapabilities": {}});
        let got = bridge(&[
            json!({"jsonrpc": "2.0", "id": 0, "method": "server/discover", "params": {"_meta": meta("2026-07-28")}}),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {"_meta": meta("2026-07-28")}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "read_file", "arguments": {"path": "a"}, "_meta": meta("2026-07-28")}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {"_meta": meta("2099-01-01")}}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "server/discover", "params": {}}),
        ]);
        let answers: Vec<Value> = got
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let discover = &answers[0]["result"];
        assert_eq!(discover["resultType"], "complete");
        assert_eq!(
            discover["supportedVersions"],
            json!(["2026-07-28", "2024-11-05"])
        );
        assert_eq!(discover["capabilities"], json!({"tools": {}}));
        let list = &answers[1]["result"];
        assert_eq!(
            (&list["resultType"], &list["ttlMs"], &list["cacheScope"]),
            (&json!("complete"), &json!(0), &json!("private"))
        );
        assert!(list["tools"].as_array().unwrap().len() >= 10);
        assert_eq!(
            answers[2]["result"],
            json!({"content": [{"type": "text", "text": "read ok"}], "isError": false, "resultType": "complete"})
        );
        assert_eq!(answers[3]["error"]["code"], -32022);
        assert_eq!(
            answers[3]["error"]["data"],
            json!({"supported": ["2026-07-28", "2024-11-05"], "requested": "2099-01-01"})
        );
        // Without the modern `_meta`, discover is an unknown method.
        assert_eq!(answers[4]["error"]["code"], -32601);
    }

    #[test]
    fn write_result_emits_nothing_for_a_notification_with_no_id() {
        let mut buf = Vec::new();
        write_result(&mut buf, None, json!({"ignored": true})).unwrap();
        assert!(buf.is_empty());
    }

    #[test]
    fn write_result_emits_one_jsonrpc_line_with_the_given_id() {
        let mut buf = Vec::new();
        write_result(&mut buf, Some(json!(7)), json!({"ok": true})).unwrap();
        let line = String::from_utf8(buf).unwrap();
        let parsed: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(parsed["jsonrpc"], "2.0");
        assert_eq!(parsed["id"], 7);
        assert_eq!(parsed["result"]["ok"], true);
    }
}
