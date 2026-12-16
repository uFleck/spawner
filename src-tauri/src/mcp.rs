//! MCP server (Streamable HTTP, JSON responses only) so an AI agent drives the same Hub the user is watching.
//! Every start, stop and log line goes through `Hub`, so nothing an agent runs escapes the UI.

use crate::model::{AppDef, AppMode, Group, InstanceState, Level, LogLine, instance_id};
use crate::presets::{self, MAIN, Member, Preset};
use crate::runner::Hub;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const DEFAULT_PORT: u16 = 38_417;
const SUPPORTED: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const LOG_CHARS: usize = 30_000;
const DEFAULT_TAIL: usize = 100;
const MAX_TAIL: usize = 1_000;
const START_TIMEOUT: u64 = 90;
const STOP_TIMEOUT: u64 = 20;
const PORT_GRACE: Duration = Duration::from_secs(3);
const FAILED_LINES: usize = 10;

const INSTRUCTIONS: &str = "Spawner runs and tracks the user's apps across the folders the user added to it, and the git worktrees in them. \
Use these tools instead of running dev servers or builds in a terminal, so the user sees every process and log in the Spawner window. \
If you know the app, select it directly by `app` and `path` (your working directory), or by `instance`. To discover apps, call hub_list_apps with `path` or `worktree`. Use `summary: true` if you only need worktree IDs. \
hub_start waits until a service is running, or a task has finished, or it has failed, and returns the log lines from that run. Use hub_logs with `since_seq` to poll for new output. \
The user also saves groups of apps as presets: hub_list_presets shows them, and hub_start_preset runs one in a worktree. \
A worktree can have a stack saved locally in Spawner (optionally reused by new worktrees of that repo) or a committed/legacy spawner.stack.json, with per-checkout port overrides: hub_get_stack shows it, hub_set_port moves one app's port, hub_start_stack runs the saved stack or a selected set of detected apps at once with the ports linked through its env, and hub_stop_stack stops it.";

/// Ports to try, best first. The last port that worked comes before the default so a client config
/// that was written once keeps working; port 0 asks the OS for any free port, so binding cannot fail on a busy port.
pub fn candidate_ports(saved: Option<u16>, requested: Option<u16>) -> Vec<u16> {
    let mut ports = Vec::new();
    for p in requested.into_iter().chain(saved).chain(DEFAULT_PORT..=DEFAULT_PORT + 20).chain([0]) {
        if !ports.contains(&p) {
            ports.push(p);
        }
    }
    ports
}

/// Binds the first port in `ports` that is free. A port another program holds, or one Windows reserves, is skipped.
pub async fn serve(hub: Arc<Hub>, ports: &[u16]) -> Result<SocketAddr, String> {
    let mut last = String::from("no port to try");
    let mut bound = None;
    for &port in ports {
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => {
                bound = Some(listener);
                break;
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied) => {
                last = format!("127.0.0.1:{port} ({e})");
            }
            Err(e) => return Err(format!("could not listen on 127.0.0.1:{port} ({e})")),
        }
    }
    let listener = bound.ok_or_else(|| format!("could not listen on any port, last tried {last}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let app = Router::new()
        .route("/mcp", post(rpc).get(not_allowed).delete(not_allowed))
        .with_state(hub);
    tauri::async_runtime::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(addr)
}

async fn not_allowed() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
}

fn host_of(value: &str) -> &str {
    let rest = value.split_once("://").map_or(value, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or("");
    if let Some(end) = authority.strip_prefix('[').and_then(|a| a.find(']')) {
        return &authority[..end + 2];
    }
    authority.split(':').next().unwrap_or("")
}

/// Blocks DNS rebinding and browser pages: only loopback Host and Origin headers are served.
fn loopback_only(headers: &HeaderMap) -> bool {
    let loopback = |h: &str| matches!(host_of(h), "127.0.0.1" | "localhost" | "[::1]");
    let host_ok = headers.get(header::HOST).and_then(|v| v.to_str().ok()).is_some_and(loopback);
    let origin_ok = headers.get(header::ORIGIN).is_none_or(|v| v.to_str().is_ok_and(loopback));
    host_ok && origin_ok
}

fn json_response(value: Value) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], value.to_string()).into_response()
}

async fn rpc(State(hub): State<Arc<Hub>>, headers: HeaderMap, body: Bytes) -> Response {
    if !loopback_only(&headers) {
        return (StatusCode::FORBIDDEN, "spawner only answers loopback requests").into_response();
    }
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return json_response(failure(Value::Null, -32700, "parse error"));
    };
    let reply = match message {
        Value::Array(items) => {
            let mut replies = Vec::new();
            for item in items {
                replies.extend(handle(&hub, item).await);
            }
            (!replies.is_empty()).then_some(Value::Array(replies))
        }
        single => handle(&hub, single).await,
    };
    reply.map_or_else(|| StatusCode::ACCEPTED.into_response(), json_response)
}

fn failure(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

async fn handle(hub: &Arc<Hub>, message: Value) -> Option<Value> {
    let method = message.get("method")?.as_str()?.to_string();
    let id = message.get("id")?.clone();
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let result = match method.as_str() {
        "initialize" => Ok(initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_definitions()})),
        "tools/call" => call_tool(hub, &params).await,
        other => Err((-32601, format!("method not found: {other}"))),
    };
    Some(match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => failure(id, code, &message),
    })
}

fn initialize(params: &Value) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
    let version = SUPPORTED.iter().find(|v| **v == asked).unwrap_or(&SUPPORTED[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": "spawner", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    })
}

fn target_properties() -> Value {
    json!({
        "instance": {"type": "string", "description": "Exact instance id from hub_list_apps. Use instead of the fields below."},
        "app": {"type": "string", "description": "App name as listed, such as \"Bill.API\" or \"Acme.Bill.API\". Case-insensitive."},
        "worktree": {"type": "string", "description": "Worktree id, such as \"PAYMENT-9986\" or \"main\"."},
        "repo": {"type": "string", "description": "Repo name, such as \"bill\" or \"account\"."},
        "path": {"type": "string", "description": "Your working directory. Narrows the match to the project that contains it."}
    })
}

fn with_target(extra: Value) -> Value {
    let mut props = target_properties();
    if let (Some(p), Some(e)) = (props.as_object_mut(), extra.as_object()) {
        p.extend(e.clone());
    }
    json!({"type": "object", "properties": props})
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "hub_list_apps",
            "description": "List apps with names, states, ports, URLs and instance IDs. Pass path, worktree, or only_active to keep the response small. Use summary for worktree IDs. Without filters this returns the full inventory.",
            "inputSchema": {"type": "object", "properties": {
                "worktree": {"type": "string", "description": "Only this worktree id."},
                "path": {"type": "string", "description": "List apps in the checkout containing this directory, or in checkouts under it."},
                "summary": {"type": "boolean", "description": "Return only worktree IDs, labels and app counts when unfiltered."},
                "only_active": {"type": "boolean", "description": "Only apps that are building, starting or running."},
                "rescan": {"type": "boolean", "description": "Rescan the disk first, for a worktree created a moment ago."}
            }}
        },
        {
            "name": "hub_start",
            "description": "Build and start an app in Hub, and return the log lines from this run. By default waits: for a service (mode \"service\") until it is running, has exited or has failed; for a task (mode \"task\") until it has finished, and then reports its exit code (a nonzero code is an error result). A task that is still running when timeout_seconds passes is reported as still running; poll it with hub_logs. Cheapest form: log_lines 0 returns the status and instance only (a failed run still shows its last 10 lines).",
            "inputSchema": with_target(json!({
                "wait": {"type": "boolean", "description": "Wait for a service to be running, or a task to finish. Default true."},
                "timeout_seconds": {"type": "integer", "description": format!("How long to wait. Default {START_TIMEOUT}.")},
                "log_lines": {"type": "integer", "description": "Log lines to return from this run. Default 40. 0 returns the status only (a failed run still shows 10)."}
            }))
        },
        {
            "name": "hub_stop",
            "description": "Stop an app and its whole process tree. Waits until it has exited.",
            "inputSchema": with_target(json!({}))
        },
        {
            "name": "hub_restart",
            "description": "Stop the app if it is active, then start it again and wait like hub_start.",
            "inputSchema": with_target(json!({
                "timeout_seconds": {"type": "integer", "description": format!("How long to wait for the start. Default {START_TIMEOUT}.")},
                "log_lines": {"type": "integer", "description": "Log lines to return from this run. Default 40."}
            }))
        },
        {
            "name": "hub_logs",
            "description": "Read log lines. With no app selector it merges every instance. Cheapest read: pass the next_since value from the previous call as since_seq, select one app, and keep tail small (the default is 100 lines, capped at about 30 KB). Use query to narrow to the lines you need.",
            "inputSchema": with_target(json!({
                "since_seq": {"type": "integer", "description": "Only lines with a higher seq."},
                "tail": {"type": "integer", "description": format!("Return the last N matching lines. Default {DEFAULT_TAIL}, max {MAX_TAIL}.")},
                "min_level": {"type": "string", "enum": ["debug", "info", "warn", "error"], "description": "Hide lines below this level."},
                "include_hub": {"type": "boolean", "description": "Include Hub's own lines (build commands, exit codes). Default true."},
                "query": {"type": "string", "description": "Only lines containing this text (case-insensitive), or matching it when regex is true."},
                "regex": {"type": "boolean", "description": "Treat query as a regular expression."}
            }))
        },
        {
            "name": "hub_clear_logs",
            "description": "Clear the logs of one app, or all logs when no selector is given, to get a clean slate before reproducing a problem.",
            "inputSchema": with_target(json!({}))
        },
        {
            "name": "hub_list_presets",
            "description": "List the presets the user saved in Spawner: a named set of apps (by repo and app) that start together. Each shows its default worktree, the worktrees it can run in (those holding at least one of its repos), and how its apps resolve in the default worktree, with instance id and state. In a worktree, an app whose repo the worktree lacks runs from the main checkout instead.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "hub_start_preset",
            "description": "Start every app of a preset, concurrently, and return the log lines of each run. Each app runs from the worktree when it has that repo, else from the main checkout. Waits like hub_start (a service until it is running, a task until it has finished). An app that is already active is left as it is. Cheapest form: log_lines 0 returns one status line per app (a failed app still shows its last 10 lines).",
            "inputSchema": {"type": "object", "properties": {
                "preset": {"type": "string", "description": "Preset name or id from hub_list_presets. Case-insensitive."},
                "worktree": {"type": "string", "description": "Worktree id to run it in, such as \"PAYMENT-9986\" or \"main\". Default: the worktree the preset is set to."},
                "wait": {"type": "boolean", "description": "Wait for each service to be running, or each task to finish. Default true."},
                "timeout_seconds": {"type": "integer", "description": format!("How long to wait. Default {START_TIMEOUT}.")},
                "log_lines": {"type": "integer", "description": "Log lines to return per app. Default 10. 0 returns one status line per app (a failed app still shows 10)."}
            }, "required": ["preset"]}
        },
        {
            "name": "hub_stop_preset",
            "description": "Stop every active app of a preset, as resolved for the worktree, and wait until they have exited.",
            "inputSchema": {"type": "object", "properties": {
                "preset": {"type": "string", "description": "Preset name or id from hub_list_presets. Case-insensitive."},
                "worktree": {"type": "string", "description": "Worktree id the preset runs in. Default: the worktree the preset is set to."}
            }, "required": ["preset"]}
        },
        {
            "name": "hub_get_stack",
            "description": "Returns the worktree's local stack, reusable repository default, or legacy manifest. Each app shows its checkout, port, URL, and linked environment. Missing apps could not be found in the worktree or the repository's main checkout. Without a saved stack, use the detected services to select apps for hub_start_stack.",
            "inputSchema": {"type": "object", "properties": {
                "worktree": {"type": "string", "description": "Worktree id or label, such as \"PAYMENT-10138\" or \"main\". Case-insensitive."}
            }, "required": ["worktree"]}
        },
        {
            "name": "hub_set_port",
            "description": "Save the port one stack app runs on. The override belongs to this checkout and is never committed; `port` null clears it and goes back to the manifest or detected port. Returns the port and its port_source. Refused for the kinds that cannot take one (tauri, tasks).",
            "inputSchema": {"type": "object", "properties": {
                "worktree": {"type": "string", "description": "Worktree id or label, such as \"PAYMENT-10138\". Case-insensitive."},
                "app": {"type": "string", "description": "App name as hub_get_stack lists it, such as \"Acme.Bill.API\" or \"Bill.API\". Case-insensitive."},
                "port": {"type": ["integer", "null"], "description": "The port to run it on, or null to go back to the default."}
            }, "required": ["worktree", "app"]}
        },
        {
            "name": "hub_start_stack",
            "description": "Build and start every service app of a worktree's stack, concurrently, after applying the saved ports and the stack's linked env ({port:Other app}). An app that is already running is reused. On a worktree with no saved stack, pass `apps` to run matching detected services immediately without saving a stack; with no apps it fails. `apps` matches exact instance ids first, then app names or ids case-insensitively. Waits like hub_start: until each service is running or has failed, up to timeout_seconds. One app's failure (a busy port, for instance) does not stop the others. Returns one compact line per app.",
            "inputSchema": {"type": "object", "properties": {
                "worktree": {"type": "string", "description": "Worktree id or label, such as \"PAYMENT-10138\". Case-insensitive."},
                "apps": {"type": "array", "items": {"type": "string"}, "description": "Only these apps, by the names or exact instance ids hub_get_stack lists. Default: every service app of a saved stack; required to start detected apps when no stack is saved."},
                "wait": {"type": "boolean", "description": "Wait for each app to be running or failed. Default true."},
                "timeout_seconds": {"type": "integer", "description": "How long to wait. Default 180."},
                "log_lines": {"type": "integer", "description": "Log lines to add under a failed app. Default 40."}
            }, "required": ["worktree"]}
        },
        {
            "name": "hub_stop_stack",
            "description": "Stop running service apps and wait for them to exit. On a saved stack, default: every service app; pass `apps` (names or exact instance ids from hub_get_stack) to stop only those. On a worktree with no saved stack, `apps` is required and stops only matching detected services; an absent or empty list stops nothing. keep_shared (default true) leaves the apps that run from a main checkout, since another worktree's stack may still be using them; pass false to stop those too.",
            "inputSchema": {"type": "object", "properties": {
                "worktree": {"type": "string", "description": "Worktree id or label, such as \"PAYMENT-10138\". Case-insensitive."},
                "apps": {"type": "array", "items": {"type": "string"}, "description": "Only these apps, by name or exact instance id. Required to stop detected services on a worktree with no saved stack."},
                "keep_shared": {"type": "boolean", "description": "Leave the apps that run from a shared main checkout. Default true."}
            }, "required": ["worktree"]}
        },
        {
            "name": "hub_rescan",
            "description": "Rescan the configured folders for worktrees and apps.",
            "inputSchema": {"type": "object", "properties": {}}
        }
    ])
}

#[derive(Deserialize, Default, Debug)]
struct Target {
    instance: Option<String>,
    app: Option<String>,
    worktree: Option<String>,
    repo: Option<String>,
    path: Option<String>,
}

impl Target {
    fn is_empty(&self) -> bool {
        [&self.instance, &self.app, &self.worktree, &self.repo, &self.path].iter().all(|f| f.is_none())
    }
}

#[derive(Deserialize, Default)]
struct StartArgs {
    #[serde(flatten)]
    target: Target,
    wait: Option<bool>,
    timeout_seconds: Option<u64>,
    log_lines: Option<usize>,
}

#[derive(Deserialize, Default)]
struct ListArgs {
    worktree: Option<String>,
    path: Option<String>,
    summary: Option<bool>,
    only_active: Option<bool>,
    rescan: Option<bool>,
}

#[derive(Deserialize, Default)]
struct PresetArgs {
    preset: Option<String>,
    worktree: Option<String>,
    wait: Option<bool>,
    timeout_seconds: Option<u64>,
    log_lines: Option<usize>,
}

#[derive(Deserialize, Default)]
struct LogsArgs {
    #[serde(flatten)]
    target: Target,
    since_seq: Option<u64>,
    tail: Option<usize>,
    min_level: Option<String>,
    include_hub: Option<bool>,
    query: Option<String>,
    regex: Option<bool>,
}

#[derive(Deserialize, Default)]
struct GetStackArgs {
    worktree: Option<String>,
}

#[derive(Deserialize, Default)]
struct SetPortArgs {
    worktree: Option<String>,
    app: Option<String>,
    port: Option<u16>,
}

#[derive(Deserialize, Default)]
struct StartStackArgs {
    worktree: Option<String>,
    apps: Option<Vec<String>>,
    wait: Option<bool>,
    timeout_seconds: Option<u64>,
    log_lines: Option<usize>,
}

#[derive(Deserialize, Default)]
struct StopStackArgs {
    worktree: Option<String>,
    apps: Option<Vec<String>>,
    keep_shared: Option<bool>,
}

#[derive(Clone, Debug)]
struct Hit {
    worktree: String,
    worktree_label: String,
    main: bool,
    repo: String,
    project_id: String,
    project_path: String,
    app: AppDef,
    instance: String,
}

impl Hit {
    fn label(&self) -> String {
        format!("{}@{}", self.app.name, self.worktree_label)
    }
}

/// Name without its first dotted segment ("Acme.Bill.API" -> "Bill.API"), accepted as a shorthand when selecting an app.
/// Used for matching only; apps are always displayed and listed under their full name.
fn short_name(name: &str) -> &str {
    name.split_once('.').map_or(name, |(_, rest)| rest)
}

/// An app id is the path of its project file; selecting by that path works with or without the file's extension.
fn without_extension(id: &str) -> &str {
    match id.rsplit_once('.') {
        Some((stem, ext)) if !ext.contains('/') => stem,
        _ => id,
    }
}

fn all_hits(groups: &[Group]) -> Vec<Hit> {
    groups
        .iter()
        .flat_map(|g| {
            g.projects.iter().flat_map(move |p| {
                p.apps.iter().map(move |a| Hit {
                    worktree: g.id.clone(),
                    worktree_label: g.label.clone(),
                    main: g.main,
                    repo: p.repo.clone(),
                    project_id: p.id.clone(),
                    project_path: p.path.clone(),
                    app: a.clone(),
                    instance: instance_id(&p.id, &a.id),
                })
            })
        })
        .collect()
}

fn norm_path(p: &str) -> String {
    p.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

fn related_paths(a: &str, b: &str) -> bool {
    fn within(path: &str, folder: &str) -> bool {
        path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
    within(a, b) || within(b, a)
}

fn matching(groups: &[Group], t: &Target) -> Vec<Hit> {
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    let path = t.path.as_deref().map(norm_path);
    all_hits(groups)
        .into_iter()
        .filter(|h| t.instance.as_deref().is_none_or(|i| i == h.instance))
        .filter(|h| t.worktree.as_deref().is_none_or(|w| same(w, &h.worktree) || same(w, &h.worktree_label)))
        .filter(|h| t.repo.as_deref().is_none_or(|r| same(r, &h.repo)))
        .filter(|h| {
            t.app.as_deref().is_none_or(|a| {
                same(a, &h.app.name) || same(a, short_name(&h.app.name)) || same(a, without_extension(&h.app.id))
            })
        })
        .filter(|h| {
            path.as_deref().is_none_or(|p| {
                let project = norm_path(&h.project_path);
                related_paths(p, &project)
            })
        })
        .collect()
}

fn describe_hits(hits: &[Hit]) -> String {
    const LIMIT: usize = 12;
    let mut rows: Vec<_> = hits.iter().take(LIMIT).map(|h| {
        format!("  {} (repo {}, instance {})", h.label(), h.repo, h.instance)
    }).collect();
    if hits.len() > LIMIT {
        rows.push(format!("  … {} more matches", hits.len() - LIMIT));
    }
    rows.join("\n")
}

#[derive(Debug)]
enum Miss {
    Nothing,
    Ambiguous(String),
}

fn pick(groups: &[Group], t: &Target) -> Result<Hit, Miss> {
    let mut hits = matching(groups, t);
    match hits.len() {
        0 => Err(Miss::Nothing),
        1 => Ok(hits.remove(0)),
        _ => Err(Miss::Ambiguous(format!(
            "more than one app matches, narrow it with app, worktree, repo or path:\n{}",
            describe_hits(&hits)
        ))),
    }
}

async fn resolve(hub: &Arc<Hub>, t: &Target) -> Result<Hit, String> {
    if t.is_empty() {
        return Err("name an app: give app (and worktree or repo), path, or instance. hub_list_apps shows them.".into());
    }
    let mut groups = hub.ensure_scanned().await;
    for attempt in 0..2 {
        match pick(&groups, t) {
            Ok(hit) => return Ok(hit),
            Err(Miss::Ambiguous(message)) => return Err(message),
            Err(Miss::Nothing) if attempt == 0 => groups = hub.rescan().await,
            Err(Miss::Nothing) => {}
        }
    }
    Err(format!("no app matches {t:?}. Use hub_list_apps with path or worktree to see available apps."))
}

struct Out {
    text: String,
    error: bool,
}

fn ok(text: impl Into<String>) -> Out {
    Out { text: text.into(), error: false }
}

fn bad(text: impl Into<String>) -> Out {
    Out { text: text.into(), error: true }
}

fn kind(s: Option<&InstanceState>) -> &'static str {
    match s {
        None => "stopped",
        Some(InstanceState::Idle) => "idle",
        Some(InstanceState::Building) => "building",
        Some(InstanceState::Starting) => "starting",
        Some(InstanceState::Running { .. }) => "running",
        Some(InstanceState::Stopping) => "stopping",
        Some(InstanceState::Exited { .. }) => "exited",
        Some(InstanceState::Failed { .. }) => "failed",
    }
}

/// The running instance's port takes precedence over the port found during discovery.
fn shown_port(app: &AppDef, live: Option<u16>) -> Option<u16> {
    live.or(app.port)
}

fn list_json(
    groups: &[Group],
    states: &HashMap<String, InstanceState>,
    ports: &HashMap<String, u16>,
    worktree: Option<&str>,
    only_active: bool,
    path: Option<&str>,
) -> Value {
    let path = path.map(norm_path);
    let worktrees: Vec<Value> = groups
        .iter()
        .filter(|g| worktree.is_none_or(|w| w.eq_ignore_ascii_case(&g.id) || w.eq_ignore_ascii_case(&g.label)))
        .filter_map(|g| {
            let projects: Vec<Value> = g
                .projects
                .iter()
                .filter(|p| path.as_deref().is_none_or(|path| related_paths(path, &norm_path(&p.path))))
                .filter_map(|p| {
                    let apps: Vec<Value> = p
                        .apps
                        .iter()
                        .filter_map(|a| {
                            let id = instance_id(&p.id, &a.id);
                            let state = states.get(&id);
                            let port = shown_port(a, ports.get(&id).copied());
                            if only_active && !state.is_some_and(InstanceState::is_active) {
                                return None;
                            }
                            Some(json!({
                                "app": a.name,
                                "full_name": a.name,
                                "kind": a.kind,
                                "mode": a.mode,
                                "port": port,
                                "url": port.map(|port| format!("http://localhost:{port}")),
                                "state": kind(state),
                                "detail": state.map(InstanceState::describe),
                                "instance": id,
                            }))
                        })
                        .collect();
                    (!apps.is_empty()).then(|| json!({"repo": p.repo, "branch": p.branch, "path": p.path, "apps": apps}))
                })
                .collect();
            (!projects.is_empty()).then(|| json!({"worktree": g.id, "label": g.label, "root": g.root, "root_path": g.root_path, "main": g.main, "projects": projects}))
        })
        .collect();
    json!({"worktrees": worktrees})
}

fn worktree_summary(groups: &[Group]) -> Value {
    let worktrees: Vec<_> = groups.iter().map(|g| {
        json!({"worktree": g.id, "label": g.label, "app_count": g.projects.iter().map(|p| p.apps.len()).sum::<usize>()})
    }).collect();
    json!({"worktrees": worktrees, "hint": "Use path or worktree for app details."})
}

fn clock(ts: u64) -> String {
    let s = ts / 1000 % 86_400;
    format!("{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

struct LogQuery {
    ids: Option<Vec<String>>,
    since: u64,
    min_level: Option<Level>,
    include_hub: bool,
    text: Option<Box<dyn Fn(&str) -> bool + Send>>,
    tail: usize,
}

fn select_logs(lines: Vec<LogLine>, q: &LogQuery) -> (Vec<LogLine>, usize) {
    let mut hits: Vec<LogLine> = lines
        .into_iter()
        .filter(|l| l.seq > q.since)
        .filter(|l| q.ids.as_ref().is_none_or(|ids| ids.contains(&l.instance)))
        .filter(|l| if l.level == Level::Sys { q.include_hub } else { q.min_level.is_none_or(|m| l.level >= m) })
        .filter(|l| q.text.as_ref().is_none_or(|f| f(&l.text)))
        .collect();
    let total = hits.len();
    if total > q.tail {
        hits.drain(..total - q.tail);
    }
    (hits, total)
}

fn render_logs(lines: &[LogLine], labels: &HashMap<String, String>, total: usize) -> String {
    let mut shown: Vec<String> = Vec::new();
    let mut chars = 0;
    for l in lines.iter().rev() {
        let label = labels.get(&l.instance).map_or(l.instance.as_str(), String::as_str);
        let row = format!("{} {} {} {} {}", l.seq, clock(l.ts), label, l.level.label(), l.text);
        chars += row.len() + 1;
        if chars > LOG_CHARS && !shown.is_empty() {
            break;
        }
        shown.push(row);
    }
    shown.reverse();
    let next = lines.last().map_or(0, |l| l.seq);
    let mut out = String::new();
    if shown.len() < total {
        out.push_str(&format!("(showing the last {} of {} matching lines)\n", shown.len(), total));
    }
    out.push_str(&shown.join("\n"));
    if shown.is_empty() {
        out.push_str("(no matching log lines)");
    }
    out.push_str(&format!("\nnext_since: {next}"));
    out
}

async fn wait_for(hub: &Arc<Hub>, id: &str, timeout: Duration, done: fn(&InstanceState) -> bool) -> Option<InstanceState> {
    let deadline = Instant::now() + timeout;
    loop {
        let state = hub.states().get(id).cloned();
        if state.as_ref().is_some_and(done) || Instant::now() >= deadline {
            return state;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn run_report(hub: &Hub, hit: &Hit, before: u64, lines: usize, state: Option<&InstanceState>, waited: Duration) -> Out {
    let failed = match state {
        Some(InstanceState::Failed { .. }) => true,
        Some(InstanceState::Exited { code: Some(c) }) => *c != 0,
        _ => false,
    };
    // log_lines 0 gives the status only; a failed run always keeps its last lines.
    let lines = if failed { lines.max(FAILED_LINES) } else { lines };
    let head = match state {
        Some(InstanceState::Running { .. }) if hit.app.mode == AppMode::Service => {
            let url = shown_port(&hit.app, hub.port_of(&hit.instance)).map(|p| format!(" at http://localhost:{p}")).unwrap_or_default();
            format!("{}: {}{url}", hit.label(), state.map(InstanceState::describe).unwrap_or_default())
        }
        Some(s @ (InstanceState::Failed { .. } | InstanceState::Exited { .. })) => format!("{}: {}", hit.label(), s.describe()),
        other => format!(
            "{}: still {} after {}s. Call hub_logs with since_seq={before} to keep watching.",
            hit.label(),
            kind(other),
            waited.as_secs()
        ),
    };
    if lines == 0 {
        return Out { text: format!("{head}\ninstance: {}", hit.instance), error: failed };
    }
    let (rows, total) = select_logs(
        hub.logs_since(before),
        &LogQuery { ids: Some(vec![hit.instance.clone()]), since: before, min_level: None, include_hub: true, text: None, tail: lines },
    );
    let labels = HashMap::from([(hit.instance.clone(), hit.label())]);
    let body = format!("{head}\ninstance: {}\n--- log lines from this run ---\n{}", hit.instance, render_logs(&rows, &labels, total));
    Out { text: body, error: failed }
}

/// A dev server can say it is ready a line or two before it prints its URL (Vite: `ready in`, then `Local:`), so a
/// service that is running but has not shown its port yet gets a moment to, so the report can carry the URL.
async fn wait_for_port(hub: &Arc<Hub>, id: &str) {
    let deadline = Instant::now() + PORT_GRACE;
    while hub.port_of(id).is_none() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn start_flow(hub: &Arc<Hub>, hit: &Hit, wait: bool, timeout: Duration, lines: usize) -> Out {
    if let Some(s) = hub.states().get(&hit.instance).filter(|s| s.is_active()) {
        return ok(format!("{} is already {}. Use hub_restart to rebuild it.", hit.label(), s.describe()));
    }
    let before = hub.last_seq();
    if let Err(e) = hub.start_with(&hit.project_id, &hit.app.id, false) {
        return bad(format!("could not start {}: {e}", hit.label()));
    }
    hub.note(&hit.instance, "started via MCP");
    if !wait {
        return ok(format!("{} is starting. instance: {}\nnext_since: {before}", hit.label(), hit.instance));
    }
    let started = Instant::now();
    let done: fn(&InstanceState) -> bool = match hit.app.mode {
        AppMode::Service => |s| matches!(s, InstanceState::Running { .. } | InstanceState::Exited { .. } | InstanceState::Failed { .. }),
        AppMode::Task => |s| matches!(s, InstanceState::Exited { .. } | InstanceState::Failed { .. }),
    };
    let state = wait_for(hub, &hit.instance, timeout, done).await;
    if hit.app.learn_port && hit.app.mode == AppMode::Service && matches!(state, Some(InstanceState::Running { .. })) {
        wait_for_port(hub, &hit.instance).await;
    }
    run_report(hub, hit, before, lines, state.as_ref(), started.elapsed())
}

async fn stop_flow(hub: &Arc<Hub>, hit: &Hit) -> Out {
    let active = hub.states().get(&hit.instance).is_some_and(InstanceState::is_active);
    if !active {
        return ok(format!("{} is not running.", hit.label()));
    }
    if let Err(e) = hub.stop(&hit.instance) {
        return bad(format!("could not stop {}: {e}", hit.label()));
    }
    hub.note(&hit.instance, "stopped via MCP");
    let state = wait_for(hub, &hit.instance, Duration::from_secs(STOP_TIMEOUT), |s| !s.is_active()).await;
    match state {
        Some(s) if !s.is_active() => ok(format!("{}: {}", hit.label(), s.describe())),
        _ => bad(format!("{} did not stop within {STOP_TIMEOUT}s.", hit.label())),
    }
}

struct Plan {
    hits: Vec<Hit>,
    missing: Vec<Member>,
}

/// The id of the task worktree named `wanted` (by id or label), if there is one. `main` is not a task worktree.
fn task_worktree(groups: &[Group], wanted: &str) -> Option<String> {
    groups.iter().filter(|g| !g.main).find(|g| g.id.eq_ignore_ascii_case(wanted) || g.label.eq_ignore_ascii_case(wanted)).map(|g| g.id.clone())
}

/// Each member runs from the `target` worktree when it has that repo, else from the main checkout, like the window does.
fn plan_preset(groups: &[Group], preset: &Preset, target: &str) -> Plan {
    let all = all_hits(groups);
    let mut plan = Plan { hits: Vec::new(), missing: Vec::new() };
    for member in &preset.members {
        let of_member = |h: &&Hit| h.repo == member.repo && h.app.id == member.app_id;
        let task = (target != MAIN).then(|| all.iter().filter(of_member).find(|h| h.worktree == target)).flatten();
        match task.or_else(|| all.iter().filter(of_member).find(|h| h.main)) {
            Some(hit) => plan.hits.push(hit.clone()),
            None => plan.missing.push(member.clone()),
        }
    }
    plan
}

fn member_label(m: &Member) -> String {
    format!("{} (repo {})", if m.name.is_empty() { &m.app_id } else { &m.name }, m.repo)
}

fn saved_presets(hub: &Hub) -> Result<Vec<Preset>, String> {
    let presets = match hub.ui_state()? {
        Some(text) => presets::parse(&text)?,
        None => Vec::new(),
    };
    if presets.is_empty() {
        return Err("no presets saved: the user creates them in the Spawner window".into());
    }
    Ok(presets)
}

/// The preset and the worktree it runs in: `worktree` if given, else the one the preset is set to.
/// A preset whose worktree is gone runs from main, as in the window; an explicit worktree that does not exist is an error.
async fn preset_and_target(hub: &Arc<Hub>, a: &PresetArgs) -> Result<(Preset, String, Vec<Group>), String> {
    let presets = saved_presets(hub)?;
    let wanted = a.preset.as_deref().ok_or("name a preset: hub_list_presets shows them.")?;
    let Some(preset) = presets::find(&presets, wanted) else {
        let names = presets.iter().map(|p| format!("  {}", p.name)).collect::<Vec<_>>().join("\n");
        return Err(format!("no preset matches {wanted:?}. Presets:\n{names}"));
    };
    let groups = hub.ensure_scanned().await;
    let target = match a.worktree.as_deref() {
        Some(w) if w.eq_ignore_ascii_case(MAIN) => MAIN.to_string(),
        Some(w) => task_worktree(&groups, w).ok_or_else(|| {
            let known = groups.iter().filter(|g| !g.main).map(|g| g.id.as_str()).collect::<Vec<_>>().join(", ");
            format!("no worktree {w:?}. Worktrees: main, {known}")
        })?,
        None => task_worktree(&groups, &preset.target).unwrap_or_else(|| MAIN.to_string()),
    };
    Ok((preset.clone(), target, groups))
}

fn preset_report(preset: &Preset, target: &str, verb: &str, plan: &Plan, results: Vec<Out>) -> Out {
    let mut text = format!("preset {:?} in {target}: {verb} {} app{}", preset.name, plan.hits.len(), if plan.hits.len() == 1 { "" } else { "s" });
    if !plan.missing.is_empty() {
        let names = plan.missing.iter().map(member_label).collect::<Vec<_>>().join(", ");
        text.push_str(&format!("\nnot found in {target} or main, skipped: {names}"));
    }
    let error = plan.hits.is_empty() || results.iter().any(|r| r.error);
    for r in results {
        text.push_str("\n\n");
        text.push_str(&r.text);
    }
    Out { text, error }
}

async fn start_preset(hub: &Arc<Hub>, a: PresetArgs) -> Out {
    let (preset, target, groups) = match preset_and_target(hub, &a).await {
        Ok(found) => found,
        Err(e) => return bad(e),
    };
    let plan = plan_preset(&groups, &preset, &target);
    let wait = a.wait.unwrap_or(true);
    let timeout = Duration::from_secs(a.timeout_seconds.unwrap_or(START_TIMEOUT).clamp(1, 600));
    let lines = a.log_lines.unwrap_or(10).min(MAX_TAIL);
    let runs: Vec<_> = plan
        .hits
        .iter()
        .cloned()
        .map(|hit| {
            let hub = hub.clone();
            tokio::spawn(async move { start_flow(&hub, &hit, wait, timeout, lines).await })
        })
        .collect();
    let mut results = Vec::new();
    for run in runs {
        results.push(run.await.unwrap_or_else(|e| bad(format!("a start was interrupted: {e}"))));
    }
    preset_report(&preset, &target, "started", &plan, results)
}

async fn stop_preset(hub: &Arc<Hub>, a: PresetArgs) -> Out {
    let (preset, target, groups) = match preset_and_target(hub, &a).await {
        Ok(found) => found,
        Err(e) => return bad(e),
    };
    let plan = plan_preset(&groups, &preset, &target);
    let mut results = Vec::new();
    for hit in &plan.hits {
        results.push(stop_flow(hub, hit).await);
    }
    preset_report(&preset, &target, "stopped", &plan, results)
}

fn presets_json(hub: &Hub, presets: &[Preset], groups: &[Group]) -> Value {
    let states = hub.states();
    let list: Vec<Value> = presets
        .iter()
        .map(|p| {
            let target = task_worktree(groups, &p.target).unwrap_or_else(|| MAIN.to_string());
            let plan = plan_preset(groups, p, &target);
            let repos: Vec<&str> = p.members.iter().map(|m| m.repo.as_str()).collect();
            let runs_in: Vec<&str> = groups.iter().filter(|g| !g.main && g.projects.iter().any(|pr| repos.contains(&pr.repo.as_str()))).map(|g| g.id.as_str()).collect();
            let apps: Vec<Value> = plan
                .hits
                .iter()
                .map(|h| json!({"app": h.app.name, "repo": h.repo, "worktree": h.worktree, "instance": h.instance, "state": kind(states.get(&h.instance))}))
                .chain(plan.missing.iter().map(|m| json!({"app": member_label(m), "repo": m.repo, "missing": true})))
                .collect();
            json!({"preset": p.name, "id": p.id, "worktree": target, "can_run_in": runs_in, "apps": apps})
        })
        .collect();
    json!({"presets": list})
}

/// The stack tools: a worktree's saved local stack or legacy `spawner.stack.json` resolved, run and stopped. They
/// share `crate::stack` with the Tauri commands, so an agent and the window see the same stack.
async fn stack_worktree(hub: &Arc<Hub>, wanted: Option<&str>) -> Result<(Group, Vec<Group>), String> {
    let groups = hub.ensure_scanned().await;
    let wanted = wanted.map(str::trim).filter(|w| !w.is_empty()).ok_or("name a worktree: hub_list_apps shows them.")?;
    match crate::stack::find_group(&groups, wanted) {
        Some(group) => Ok((group.clone(), groups)),
        None => {
            let known = groups.iter().map(|g| g.id.as_str()).collect::<Vec<_>>().join(", ");
            Err(format!("no worktree {wanted:?}. Worktrees: {known}"))
        }
    }
}

fn resolved(hub: &Arc<Hub>, groups: &[Group], group: &Group) -> Result<crate::stack::StackOut, String> {
    let stacks = hub.stacks();
    crate::stack::resolve(groups, &group.id, &hub.port_overrides(), &stacks)
}

async fn get_stack(hub: &Arc<Hub>, a: GetStackArgs) -> Out {
    let (group, groups) = match stack_worktree(hub, a.worktree.as_deref()).await {
        Ok(found) => found,
        Err(e) => return bad(e),
    };
    let mut stack = match resolved(hub, &groups, &group) {
        Ok(stack) => stack,
        Err(e) => return bad(e),
    };
    stack.definition = None;
    let mut text = serde_json::to_string_pretty(&stack).unwrap_or_default();
    if stack.source.is_none() {
        text.push_str(
            "\n\nNo saved stack yet: start a selection from `detected` with hub_start_stack and its `apps` (names or instance ids), or ask the user to save a local stack in Spawner.",
        );
    }
    if !stack.missing.is_empty() {
        let names = stack.missing.iter().map(|m| format!("{}/{}", m.repo, m.app)).collect::<Vec<_>>().join(", ");
        text.push_str(&format!("\n\nNot found in {} or its main checkouts: {names}", stack.label));
    }
    ok(text)
}

/// The stack app an agent named: by name, id or instance, any case.
fn stack_app<'a>(stack: &'a crate::stack::StackOut, wanted: &str) -> Option<&'a crate::stack::StackAppOut> {
    stack.apps.iter().chain(stack.detected.iter()).find(|a| {
        a.app.eq_ignore_ascii_case(wanted) || a.app_id.eq_ignore_ascii_case(wanted) || a.instance.eq_ignore_ascii_case(wanted)
    })
}

async fn set_port(hub: &Arc<Hub>, a: SetPortArgs) -> Out {
    let (group, groups) = match stack_worktree(hub, a.worktree.as_deref()).await {
        Ok(found) => found,
        Err(e) => return bad(e),
    };
    let before = match resolved(hub, &groups, &group) {
        Ok(stack) => stack,
        Err(e) => return bad(e),
    };
    let Some(wanted) = a.app.as_deref().map(str::trim).filter(|w| !w.is_empty()) else {
        return bad("name an app: hub_get_stack lists them.");
    };
    let app = match stack_app(&before, wanted) {
        Some(app) => app.clone(),
        None => {
            let names = before.apps.iter().chain(before.detected.iter()).map(|a| a.app.as_str()).collect::<Vec<_>>().join(", ");
            return bad(format!("no app {wanted:?} in the stack of {}. It has: {names}", before.label));
        }
    };
    if !app.port_settable {
        return bad(format!("{} ({}) cannot take a port override: its port is fixed by its own config", app.app, app.kind));
    }
    if let Err(e) = hub.set_port_override(&app.project_id, &app.app_id, a.port) {
        return bad(format!("could not save the port of {}: {e}", app.app));
    }
    let after = match resolved(hub, &groups, &group) {
        Ok(stack) => stack,
        Err(e) => return bad(e),
    };
    let Some(row) = after.apps.iter().chain(after.detected.iter()).find(|r| r.instance == app.instance) else {
        return bad(format!("{} is no longer in the stack; rescan and try again", app.app));
    };
    let mut text = format!(
        "{}: port {} (source {})\ninstance: {}\nIt applies the next time the app starts.",
        row.app,
        row.port.map_or_else(|| "none".into(), |p| p.to_string()),
        row.port_source,
        row.instance
    );
    // A busy port is not refused (the user may be about to stop whatever holds it), but it is worth saying.
    if let Some(port) = row.port.filter(|p| hub.port_of(&row.instance) != Some(*p))
        && let Some(holder) = crate::runner::port_holder(port)
    {
        text.push_str(&format!("\nnote: {holder} is listening on {port} now"));
    }
    ok(text)
}

fn stack_run_line(run: &crate::stack::Run) -> String {
    let mut line = format!("- {}: {}", run.app, run.state);
    if run.reused {
        line.push_str(" (reused, already up)");
    }
    match (&run.error, &run.url) {
        (Some(e), _) => line.push_str(&format!(". {e}")),
        (None, Some(url)) => line.push_str(&format!(" at {url}")),
        (None, None) => {
            if let Some(port) = run.port {
                line.push_str(&format!(" on port {port}"));
            }
        }
    }
    line
}

async fn start_stack(hub: &Arc<Hub>, a: StartStackArgs) -> Out {
    let (group, _groups) = match stack_worktree(hub, a.worktree.as_deref()).await {
        Ok(found) => found,
        Err(e) => return bad(e),
    };
    let wait = match a.wait.unwrap_or(true) {
        true => Duration::from_secs(a.timeout_seconds.unwrap_or(180).clamp(1, 600)),
        false => Duration::ZERO,
    };
    let lines = a.log_lines.unwrap_or(40).min(MAX_TAIL);
    let before = hub.last_seq();
    let runs = match crate::stack::start(hub, &group.id, a.apps, wait).await {
        Ok(runs) => runs,
        Err(e) => return bad(e),
    };
    let error = runs.iter().any(|r| r.error.is_some());
    let mut text = format!("stack {}: {} app{}", group.label, runs.len(), if runs.len() == 1 { "" } else { "s" });
    for run in &runs {
        text.push('\n');
        text.push_str(&stack_run_line(run));
        if run.error.is_some() && lines > 0 {
            let rows: Vec<LogLine> = hub.logs_since(before).into_iter().filter(|l| l.instance == run.instance).collect();
            for line in &rows[rows.len().saturating_sub(lines)..] {
                text.push_str(&format!("\n    {} {}", line.level.label(), line.text));
            }
        }
    }
    Out { text, error }
}

async fn stop_stack(hub: &Arc<Hub>, a: StopStackArgs) -> Out {
    let (group, groups) = match stack_worktree(hub, a.worktree.as_deref()).await {
        Ok(found) => found,
        Err(e) => return bad(e),
    };
    let before = match resolved(hub, &groups, &group) {
        Ok(stack) => stack,
        Err(e) => return bad(e),
    };
    let stops = match crate::stack::stop(hub, &group.id, a.keep_shared.unwrap_or(true), a.apps).await {
        Ok(stops) => stops,
        Err(e) => return bad(e),
    };
    let stopped = stops.iter().filter(|s| s.stopped).count();
    let mut text = format!("stack {}: stopped {stopped} app{}", group.label, if stopped == 1 { "" } else { "s" });
    for stop in &stops {
        let shared = before
            .apps
            .iter()
            .chain(before.detected.iter())
            .find(|a| a.instance == stop.instance)
            .is_some_and(|a| a.shared);
        let what = match (stop.stopped, shared) {
            (true, _) => "stopped",
            (false, true) => "kept (shared main checkout)",
            (false, false) => "not running",
        };
        text.push_str(&format!("\n- {}: {what}", stop.app));
    }
    ok(text)
}

async fn call_tool(hub: &Arc<Hub>, params: &Value) -> Result<Value, (i32, String)> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let invalid = |e: serde_json::Error| (-32602, format!("invalid arguments for {name}: {e}"));
    let out = match name {
        "hub_list_apps" => {
            let a: ListArgs = serde_json::from_value(args).map_err(invalid)?;
            let groups = if a.rescan.unwrap_or(false) { hub.rescan().await } else { hub.ensure_scanned().await };
            let worktree = a.worktree.as_deref().map(str::trim).filter(|w| !w.is_empty());
            let path = a.path.as_deref().map(str::trim).filter(|p| !p.is_empty());
            let only_active = a.only_active.unwrap_or(false);
            let value = if a.summary.unwrap_or(false) && worktree.is_none() && path.is_none() && !only_active {
                worktree_summary(&groups)
            } else {
                list_json(&groups, &hub.states(), &hub.ports(), worktree, only_active, path)
            };
            ok(value.to_string())
        }
        "hub_start" | "hub_restart" => {
            let a: StartArgs = serde_json::from_value(args).map_err(invalid)?;
            let timeout = Duration::from_secs(a.timeout_seconds.unwrap_or(START_TIMEOUT).clamp(1, 600));
            let lines = a.log_lines.unwrap_or(40).min(MAX_TAIL);
            match resolve(hub, &a.target).await {
                Err(e) => bad(e),
                Ok(hit) if name == "hub_start" => start_flow(hub, &hit, a.wait.unwrap_or(true), timeout, lines).await,
                Ok(hit) => {
                    let stopped = stop_flow(hub, &hit).await;
                    if stopped.error { stopped } else { start_flow(hub, &hit, true, timeout, lines).await }
                }
            }
        }
        "hub_stop" => {
            let t: Target = serde_json::from_value(args).map_err(invalid)?;
            match resolve(hub, &t).await {
                Err(e) => bad(e),
                Ok(hit) => stop_flow(hub, &hit).await,
            }
        }
        "hub_logs" => {
            let a: LogsArgs = serde_json::from_value(args).map_err(invalid)?;
            logs_tool(hub, a).await
        }
        "hub_clear_logs" => {
            let t: Target = serde_json::from_value(args).map_err(invalid)?;
            if t.is_empty() {
                hub.clear_logs(None);
                ok("cleared all logs")
            } else {
                let hits = matching(&hub.groups(), &t);
                if hits.is_empty() {
                    bad(format!("no app matches {t:?}"))
                } else {
                    hits.iter().for_each(|h| hub.clear_logs(Some(&h.instance)));
                    ok(format!("cleared logs for {}", hits.iter().map(Hit::label).collect::<Vec<_>>().join(", ")))
                }
            }
        }
        "hub_list_presets" => match saved_presets(hub) {
            Err(e) => ok(e),
            Ok(presets) => {
                let groups = hub.ensure_scanned().await;
                ok(serde_json::to_string_pretty(&presets_json(hub, &presets, &groups)).unwrap_or_default())
            }
        },
        "hub_start_preset" => start_preset(hub, serde_json::from_value(args).map_err(invalid)?).await,
        "hub_stop_preset" => stop_preset(hub, serde_json::from_value(args).map_err(invalid)?).await,
        "hub_get_stack" => get_stack(hub, serde_json::from_value(args).map_err(invalid)?).await,
        "hub_set_port" => set_port(hub, serde_json::from_value(args).map_err(invalid)?).await,
        "hub_start_stack" => start_stack(hub, serde_json::from_value(args).map_err(invalid)?).await,
        "hub_stop_stack" => stop_stack(hub, serde_json::from_value(args).map_err(invalid)?).await,
        "hub_rescan" => {
            let groups = hub.rescan().await;
            let projects: usize = groups.iter().map(|g| g.projects.len()).sum();
            let apps: usize = groups.iter().flat_map(|g| &g.projects).map(|p| p.apps.len()).sum();
            let folders = hub.roots().len();
            if folders == 0 {
                ok("no folders configured: add one in the Spawner window")
            } else {
                ok(format!("found {} worktrees, {projects} projects, {apps} apps in {folders} folder{}", groups.len(), if folders == 1 { "" } else { "s" }))
            }
        }
        other => return Err((-32602, format!("unknown tool: {other}"))),
    };
    Ok(json!({"content": [{"type": "text", "text": out.text}], "isError": out.error}))
}

async fn logs_tool(hub: &Arc<Hub>, a: LogsArgs) -> Out {
    let min_level = match a.min_level.as_deref() {
        None => None,
        Some(s) => match Level::parse(s) {
            Some(l) => Some(l),
            None => return bad(format!("min_level must be debug, info, warn or error, got {s:?}")),
        },
    };
    let text: Option<Box<dyn Fn(&str) -> bool + Send>> = match a.query.as_deref().filter(|q| !q.is_empty()) {
        None => None,
        Some(q) if a.regex.unwrap_or(false) => match RegexBuilder::new(q).case_insensitive(true).build() {
            Ok(re) => Some(Box::new(move |t| re.is_match(t))),
            Err(e) => return bad(format!("invalid regex: {e}")),
        },
        Some(q) => {
            let needle = q.to_lowercase();
            Some(Box::new(move |t| t.to_lowercase().contains(&needle)))
        }
    };
    let mut groups = hub.groups();
    let ids = if a.target.is_empty() {
        None
    } else {
        let mut hits = matching(&groups, &a.target);
        if hits.is_empty() {
            groups = hub.rescan().await;
            hits = matching(&groups, &a.target);
        }
        if hits.is_empty() {
            return bad(format!("no app matches {:?}", a.target));
        }
        Some(hits.iter().map(|h| h.instance.clone()).collect())
    };
    let labels: HashMap<String, String> = all_hits(&groups).into_iter().map(|h| (h.instance.clone(), h.label())).collect();
    let since = a.since_seq.unwrap_or(0);
    let tail = a.tail.unwrap_or(DEFAULT_TAIL).clamp(1, MAX_TAIL);
    let query = LogQuery { ids, since, min_level, include_hub: a.include_hub.unwrap_or(true), text, tail };
    let (rows, total) = select_logs(hub.logs_since(since), &query);
    if rows.is_empty() && since > 0 {
        return ok(format!("(no new lines)\nnext_since: {since}"));
    }
    ok(render_logs(&rows, &labels, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Project, Stream};

    use crate::testutil::app;

    fn groups() -> Vec<Group> {
        let project = |root: &str, repo: &str, apps: Vec<AppDef>| Project {
            id: format!("{root}/{repo}"),
            repo: repo.into(),
            path: format!("{root}/{repo}"),
            branch: None,
            apps,
        };
        vec![
            Group {
                id: "PAYMENT-9986".into(),
                label: "PAYMENT-9986".into(),
                root: Some("C:/dev/PAYMENT-9986".into()),
                root_id: "c:/dev".into(),
                root_path: "C:/dev".into(),
                stack_checkout_for: None,
                main: false,
                projects: vec![project("C:/dev/PAYMENT-9986", "bill", vec![app("Acme.Bill.API")]), project("C:/dev/PAYMENT-9986", "account", vec![app("Acme.Account.App")])],
            },
            Group {
                id: "main".into(),
                label: "main".into(),
                root: None,
                root_id: "c:/dev".into(),
                root_path: "C:/dev".into(),
                stack_checkout_for: None,
                main: true,
                projects: vec![project("C:/dev", "bill", vec![app("Acme.Bill.API")])],
            },
        ]
    }

    fn target(app: Option<&str>, worktree: Option<&str>, path: Option<&str>) -> Target {
        Target { app: app.map(Into::into), worktree: worktree.map(Into::into), path: path.map(Into::into), ..Default::default() }
    }

    #[test]
    fn app_name_matches_with_or_without_the_company_prefix() {
        let g = groups();
        assert!(pick(&g, &target(Some("account.app"), None, None)).is_ok());
        assert!(pick(&g, &target(Some("Acme.Account.App"), None, None)).is_ok());
    }

    #[test]
    fn same_app_in_two_worktrees_is_ambiguous_until_narrowed() {
        let g = groups();
        let Err(Miss::Ambiguous(err)) = pick(&g, &target(Some("Bill.API"), None, None)) else { panic!("expected ambiguity") };
        assert!(err.contains("PAYMENT-9986") && err.contains("main"), "{err}");
        assert_eq!(pick(&g, &target(Some("Bill.API"), Some("main"), None)).unwrap().worktree, "main");
    }

    #[test]
    fn working_directory_picks_the_worktree() {
        let g = groups();
        let hit = pick(&g, &target(Some("Bill.API"), None, Some("C:\\dev\\PAYMENT-9986\\bill\\Bill.Api"))).unwrap();
        assert_eq!(hit.worktree, "PAYMENT-9986");
    }

    #[test]
    fn nothing_matching_is_reported_as_missing() {
        assert!(matches!(pick(&groups(), &target(Some("Nope"), None, None)), Err(Miss::Nothing)));
    }

    fn bill_and_account() -> Preset {
        let member = |repo: &str, app: &str| Member { repo: repo.into(), app_id: format!("{app}.csproj"), name: app.into() };
        Preset { id: "p".into(), name: "Bill".into(), members: vec![member("bill", "Acme.Bill.API"), member("account", "Acme.Account.App")], target: "PAYMENT-9986".into() }
    }

    #[test]
    fn a_preset_runs_from_its_worktree() {
        let plan = plan_preset(&groups(), &bill_and_account(), "PAYMENT-9986");
        assert!(plan.missing.is_empty());
        assert_eq!(plan.hits.iter().map(|h| h.worktree.as_str()).collect::<Vec<_>>(), ["PAYMENT-9986", "PAYMENT-9986"]);
    }

    #[test]
    fn a_repo_the_worktree_lacks_falls_back_to_main_and_a_repo_main_lacks_is_missing() {
        let mut g = groups();
        g[0].projects.remove(0);
        let plan = plan_preset(&g, &bill_and_account(), "PAYMENT-9986");
        assert_eq!(plan.hits.iter().map(|h| (h.repo.as_str(), h.worktree.as_str())).collect::<Vec<_>>(), [("bill", "main"), ("account", "PAYMENT-9986")]);
        let on_main = plan_preset(&g, &bill_and_account(), MAIN);
        assert_eq!(on_main.hits.len(), 1);
        assert_eq!(on_main.missing[0].repo, "account");
    }

    #[test]
    fn worktrees_are_named_by_id_or_label_and_main_is_not_one() {
        let g = groups();
        assert_eq!(task_worktree(&g, "payment-9986").as_deref(), Some("PAYMENT-9986"));
        assert_eq!(task_worktree(&g, "main"), None);
    }

    #[test]
    fn only_loopback_hosts_and_origins_are_served() {
        let headers = |host: &str, origin: Option<&str>| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, host.parse().unwrap());
            if let Some(o) = origin {
                h.insert(header::ORIGIN, o.parse().unwrap());
            }
            h
        };
        assert!(loopback_only(&headers("127.0.0.1:47821", None)));
        assert!(loopback_only(&headers("localhost:47821", Some("http://localhost:3000"))));
        assert!(!loopback_only(&headers("evil.example:47821", None)));
        assert!(!loopback_only(&headers("127.0.0.1:47821", Some("https://evil.example"))));
    }

    fn line(seq: u64, instance: &str, level: Level, text: &str) -> LogLine {
        LogLine { seq, instance: instance.into(), ts: 1_000 * seq, stream: Stream::Out, level, text: text.into() }
    }

    #[test]
    fn log_selection_filters_by_level_query_and_instance_then_tails() {
        let lines = vec![
            line(1, "a", Level::Inf, "started"),
            line(2, "a", Level::Err, "boom one"),
            line(3, "b", Level::Err, "boom two"),
            line(4, "a", Level::Wrn, "careful"),
            line(5, "a", Level::Sys, "exited"),
        ];
        let q = |min: Option<Level>, hub: bool, ids: Option<Vec<String>>, tail: usize| LogQuery { ids, since: 0, min_level: min, include_hub: hub, text: None, tail };
        let (errs, _) = select_logs(lines.clone(), &q(Some(Level::Err), false, Some(vec!["a".into()]), 10));
        assert_eq!(errs.iter().map(|l| l.seq).collect::<Vec<_>>(), [2]);
        let (warns, _) = select_logs(lines.clone(), &q(Some(Level::Wrn), true, None, 10));
        assert_eq!(warns.iter().map(|l| l.seq).collect::<Vec<_>>(), [2, 3, 4, 5]);
        let (last, total) = select_logs(lines.clone(), &q(None, true, None, 2));
        assert_eq!(last.iter().map(|l| l.seq).collect::<Vec<_>>(), [4, 5]);
        assert_eq!(total, 5);
        let mut text = q(None, true, None, 10);
        text.text = Some(Box::new(|t| t.contains("two")));
        assert_eq!(select_logs(lines, &text).0.len(), 1);
    }

    #[test]
    fn rendered_logs_end_with_the_cursor() {
        let labels = HashMap::from([("a".to_string(), "App@main".to_string())]);
        let out = render_logs(&[line(7, "a", Level::Err, "boom")], &labels, 1);
        assert!(out.contains("7 00:00:07Z App@main ERR boom"), "{out}");
        assert!(out.ends_with("next_since: 7"));
    }

    async fn rpc_over_tcp(addr: SocketAddr, host: &str, body: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn serves_the_mcp_handshake_and_tool_list_over_http() {
        let hub = Hub::new(Vec::new(), |_| {});
        hub.set_groups(groups());
        let addr = serve(hub, &[0]).await.unwrap();

        let init = rpc_over_tcp(addr, "127.0.0.1", r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#).await;
        assert!(init.contains("200 OK") && init.contains("\"serverInfo\"") && init.contains("spawner"), "{init}");

        let note = rpc_over_tcp(addr, "127.0.0.1", r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        assert!(note.starts_with("HTTP/1.1 202"), "{note}");

        let tools = rpc_over_tcp(addr, "localhost", r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
        for name in [
            "hub_list_apps",
            "hub_start",
            "hub_stop",
            "hub_restart",
            "hub_logs",
            "hub_clear_logs",
            "hub_rescan",
            "hub_get_stack",
            "hub_set_port",
            "hub_start_stack",
            "hub_stop_stack",
        ] {
            assert!(tools.contains(name), "missing {name}: {tools}");
        }

        let list = rpc_over_tcp(addr, "127.0.0.1", r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"hub_list_apps","arguments":{}}}"#).await;
        assert!(list.contains("PAYMENT-9986") && list.contains("Account.App") && list.contains("Bill.API"), "{list}");

        let scoped = rpc_over_tcp(addr, "127.0.0.1", r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"hub_list_apps","arguments":{"path":"c:\\dev\\PAYMENT-9986\\account\\src"}}}"#).await;
        assert!(scoped.contains("Account.App") && !scoped.contains("Bill.API"), "{scoped}");

        let unrelated = rpc_over_tcp(addr, "127.0.0.1", r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"hub_list_apps","arguments":{"path":"C:/dev/PAYMENT-9986/account-other"}}}"#).await;
        assert!(!unrelated.contains("Account.App"), "{unrelated}");

        let summary = rpc_over_tcp(addr, "127.0.0.1", r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"hub_list_apps","arguments":{"summary":true}}}"#).await;
        assert!(summary.contains("PAYMENT-9986") && !summary.contains("Account.App"), "{summary}");

        let forbidden = rpc_over_tcp(addr, "evil.example", r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#).await;
        assert!(forbidden.starts_with("HTTP/1.1 403"), "{forbidden}");
    }

    #[tokio::test]
    #[ignore = "needs the dotnet 9 SDK; builds and runs a throwaway web app on 127.0.0.1:5199"]
    async fn runs_a_real_app_through_the_mcp_tools() {
        let dir = std::env::temp_dir().join(format!("hub-mcp-{}", std::process::id()));
        let app_dir = dir.join("Demo");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(
            app_dir.join("Demo.csproj"),
            r#"<Project Sdk="Microsoft.NET.Sdk.Web"><PropertyGroup><TargetFramework>net9.0</TargetFramework><ImplicitUsings>enable</ImplicitUsings></PropertyGroup></Project>"#,
        )
        .unwrap();
        std::fs::write(
            app_dir.join("Program.cs"),
            r#"var app = WebApplication.Create(args); app.MapGet("/", () => "hi"); app.Logger.LogWarning("demo warning"); app.Run("http://127.0.0.1:5199");"#,
        )
        .unwrap();

        let path = dir.to_string_lossy().replace('\\', "/");
        let hub = Hub::new(Vec::new(), |_| {});
        hub.set_groups(vec![Group {
            id: "PAYMENT-1".into(),
            label: "PAYMENT-1".into(),
            root: Some(path.clone()),
            root_id: path.clone(),
            root_path: path.clone(),
            stack_checkout_for: None,
            main: false,
            projects: vec![Project {
                id: path.clone(),
                repo: "demo".into(),
                path: path.clone(),
                branch: None,
                apps: vec![crate::detect::dotnet::app_def(
                    crate::detect::dotnet::Flavor::DotnetRun,
                    "Demo/Demo.csproj",
                    "Acme.Demo",
                    Some(5199),
                )],
            }],
        }]);
        let addr = serve(hub.clone(), &[0]).await.unwrap();
        let call = |id: u32, tool: &str, args: &str| {
            let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool}","arguments":{args}}}}}"#);
            async move { rpc_over_tcp(addr, "127.0.0.1", &body).await }
        };

        let started = call(1, "hub_start", r#"{"app":"Demo","timeout_seconds":120}"#).await;
        assert!(started.contains("running (pid") && started.contains("http://localhost:5199"), "{started}");
        assert!(started.contains("Now listening on"), "{started}");
        assert!(started.contains("started via MCP"), "{started}");

        let errors = call(2, "hub_logs", r#"{"app":"Demo","min_level":"warn","include_hub":false}"#).await;
        assert!(errors.contains("demo warning") && errors.contains("WRN"), "{errors}");
        assert!(!errors.contains("Now listening on"), "{errors}");

        let listed = call(3, "hub_list_apps", r#"{"only_active":true}"#).await;
        assert!(listed.contains(r#"state\": \"running"#) || listed.contains("running"), "{listed}");

        let again = call(4, "hub_start", r#"{"app":"Demo"}"#).await;
        assert!(again.contains("already running"), "{again}");

        let stopped = call(5, "hub_stop", r#"{"app":"Demo"}"#).await;
        assert!(stopped.contains("exited") || stopped.contains("not running"), "{stopped}");
        assert!(!hub.states().values().any(InstanceState::is_active));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn cmd_task(script: &str) -> AppDef {
        let mut task = app("job");
        task.kind = "custom".into();
        task.mode = AppMode::Task;
        task.steps = vec![crate::model::StepSpec {
            program: crate::model::Program::path("cmd.exe"),
            args: vec!["/c".into(), script.into()],
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            env: Default::default(),
            ready: Vec::new(),
        }];
        task
    }

    fn hub_with(app: &AppDef) -> (Arc<Hub>, Hit) {
        let hub = Hub::new(Vec::new(), |_| {});
        let project = Project { id: "p".into(), repo: "r".into(), path: "p".into(), branch: None, apps: vec![app.clone()] };
        let group = Group { id: "g".into(), label: "g".into(), root: None, root_id: "r".into(), root_path: "r".into(), stack_checkout_for: None, main: false, projects: vec![project] };
        hub.set_groups(vec![group]);
        let hit = all_hits(&hub.groups()).remove(0);
        (hub, hit)
    }

    #[tokio::test]
    async fn starting_a_task_waits_for_its_exit_and_reports_the_code_and_log() {
        let (hub, hit) = hub_with(&cmd_task("echo compiling&& exit 2"));
        let out = start_flow(&hub, &hit, true, Duration::from_secs(10), 40).await;
        assert!(out.error, "a nonzero exit is an error result");
        assert!(out.text.contains("exited (code 2)") && out.text.contains("compiling"), "{}", out.text);

        let (hub, hit) = hub_with(&cmd_task("echo fine"));
        let out = start_flow(&hub, &hit, true, Duration::from_secs(10), 40).await;
        assert!(!out.error && out.text.contains("exited (code 0)") && out.text.contains("fine"), "{}", out.text);
    }

    #[tokio::test]
    async fn a_task_still_running_at_the_timeout_is_not_reported_as_up() {
        let (hub, hit) = hub_with(&cmd_task("ping -n 30 127.0.0.1 >nul"));
        let out = start_flow(&hub, &hit, true, Duration::from_secs(1), 40).await;
        assert!(!out.error && out.text.contains("still running after"), "{}", out.text);
        assert!(!out.text.contains("localhost"), "{}", out.text);
        hub.stop_all();
        wait_for(&hub, &hit.instance, Duration::from_secs(10), |s| !s.is_active()).await;
    }

    #[test]
    fn the_app_list_shows_kind_and_mode() {
        let mut task = app("job");
        task.kind = "custom".into();
        task.mode = AppMode::Task;
        let project = Project { id: "p".into(), repo: "r".into(), path: "p".into(), branch: None, apps: vec![app("web"), task] };
        let group = Group { id: "g".into(), label: "g".into(), root: None, root_id: "r".into(), root_path: "r".into(), stack_checkout_for: None, main: false, projects: vec![project] };
        let json = list_json(&[group], &HashMap::new(), &HashMap::new(), None, false, None);
        let apps = &json["worktrees"][0]["projects"][0]["apps"];
        assert_eq!((apps[0]["kind"].as_str(), apps[0]["mode"].as_str()), (Some("dotnet-run"), Some("service")));
        assert_eq!((apps[1]["kind"].as_str(), apps[1]["mode"].as_str()), (Some("custom"), Some("task")));
    }

    #[test]
    fn the_app_list_prefers_the_live_port_to_the_detected_port() {
        let mut dev = app("dev");
        dev.learn_port = true;
        let mut inferred = app("inferred");
        inferred.port = Some(7398);
        let project = Project { id: "p".into(), repo: "r".into(), path: "p".into(), branch: None, apps: vec![dev.clone(), inferred.clone()] };
        let group = Group { id: "g".into(), label: "g".into(), root: None, root_id: "r".into(), root_path: "r".into(), stack_checkout_for: None, main: false, projects: vec![project] };
        let learned = HashMap::from([(instance_id("p", &dev.id), 5173), (instance_id("p", &inferred.id), 9999)]);
        let json = list_json(std::slice::from_ref(&group), &HashMap::new(), &learned, None, false, None);
        let apps = &json["worktrees"][0]["projects"][0]["apps"];
        assert_eq!((apps[0]["port"].as_u64(), apps[0]["url"].as_str()), (Some(5173), Some("http://localhost:5173")));
        assert_eq!((apps[1]["port"].as_u64(), apps[1]["url"].as_str()), (Some(9999), Some("http://localhost:9999")));
        let none = list_json(&[group], &HashMap::new(), &HashMap::new(), None, false, None);
        assert_eq!(none["worktrees"][0]["projects"][0]["apps"][0]["url"], Value::Null);
        assert_eq!(none["worktrees"][0]["projects"][0]["apps"][1]["port"], 7398);
    }

    #[tokio::test]
    async fn the_stack_tools_read_a_manifest_and_save_a_port() {
        use crate::testutil::TempDir;
        let tmp = TempDir::new("mcp-stack");
        tmp.file("dev/PAYMENT-1/shop/spawner.stack.json", r#"{"name":"Shop","apps":[{"repo":"shop","app":"Shop","port":47100}]}"#);
        let dir = tmp.path().join("dev/PAYMENT-1/shop").to_string_lossy().replace('\\', "/");
        let mut web = app("Shop");
        web.kind = "node".into();
        web.learn_port = true;
        let hub = Hub::new(Vec::new(), |_| {});
        let plain_dir = tmp.dir("dev/PAYMENT-2/shop").to_string_lossy().replace('\\', "/");
        let mut other = app("Shop");
        other.kind = "node".into();
        hub.set_groups(vec![
            Group {
                id: "PAYMENT-1".into(),
                label: "PAYMENT-1".into(),
                root: None,
                root_id: "c:/dev".into(),
                root_path: "C:/dev".into(),
                stack_checkout_for: None,
                main: false,
                projects: vec![Project { id: dir.clone(), repo: "shop".into(), path: dir, branch: None, apps: vec![web] }],
            },
            Group {
                id: "PAYMENT-2".into(),
                label: "PAYMENT-2".into(),
                root: None,
                root_id: "c:/dev".into(),
                root_path: "C:/dev".into(),
                stack_checkout_for: None,
                main: false,
                projects: vec![Project { id: plain_dir.clone(), repo: "shop".into(), path: plain_dir, branch: None, apps: vec![other] }],
            },
        ]);

        let read = get_stack(&hub, GetStackArgs { worktree: Some("payment-1".into()) }).await;
        assert!(!read.error, "{}", read.text);
        assert!(read.text.contains("\"port\": 47100") && read.text.contains("\"source\""), "{}", read.text);
        assert!(!read.text.contains("No stack yet"), "{}", read.text);

        let saved = set_port(&hub, SetPortArgs { worktree: Some("PAYMENT-1".into()), app: Some("shop".into()), port: Some(47105) }).await;
        assert!(!saved.error, "{}", saved.text);
        assert!(saved.text.contains("47105") && saved.text.contains("source worktree"), "{}", saved.text);
        assert_eq!(hub.port_overrides().values().copied().collect::<Vec<_>>(), [47105]);

        let cleared = set_port(&hub, SetPortArgs { worktree: Some("PAYMENT-1".into()), app: Some("Shop".into()), port: None }).await;
        assert!(!cleared.error, "{}", cleared.text);
        assert!(cleared.text.contains("source repo"), "{}", cleared.text);
        assert!(hub.port_overrides().is_empty());

        let unknown = set_port(&hub, SetPortArgs { worktree: Some("PAYMENT-1".into()), app: Some("Nope".into()), port: Some(1) }).await;
        assert!(unknown.error && unknown.text.contains("no app \"Nope\""), "{}", unknown.text);
        let missing = get_stack(&hub, GetStackArgs { worktree: Some("PAYMENT-9".into()) }).await;
        assert!(missing.error && missing.text.contains("no worktree"), "{}", missing.text);

        // A worktree with no manifest points at the two ways out, and lists what detection found.
        let plain = get_stack(&hub, GetStackArgs { worktree: Some("PAYMENT-2".into()) }).await;
        assert!(!plain.error, "{}", plain.text);
        assert!(
            plain
                .text
                .contains("No saved stack yet: start a selection from `detected` with hub_start_stack and its `apps` (names or instance ids), or ask the user to save a local stack in Spawner."),
            "{}",
            plain.text
        );
        assert!(plain.text.contains("\"detected\"") && plain.text.contains("\"Shop\""), "{}", plain.text);
    }

    #[tokio::test]
    async fn the_stack_tools_read_a_locally_saved_stack_from_the_hub_store() {
        use crate::testutil::TempDir;
        let tmp = TempDir::new("mcp-local-stack");
        let dir = tmp.path().join("dev/PAYMENT-1/shop").to_string_lossy().replace('\\', "/");
        let mut web = app("Shop");
        web.kind = "node".into();
        let hub = Hub::new(Vec::new(), |_| {});
        hub.persist_stacks_to(tmp.path().join("appdata/stacks.json"));
        hub.set_groups(vec![Group {
            id: "PAYMENT-1".into(),
            label: "PAYMENT-1".into(),
            root: None,
            root_id: "c:/dev".into(),
            root_path: "C:/dev".into(),
            stack_checkout_for: None,
            main: false,
            projects: vec![Project { id: dir.clone(), repo: "shop".into(), path: dir, branch: None, apps: vec![web] }],
        }]);
        let definition = crate::stack::parse(
            r#"{"name":"Local Shop","apps":[{"repo":"shop","app":"Shop","port":47100,"scheme":"https"}],"open":["Shop"]}"#,
        )
        .unwrap();
        let saved = crate::stack::save_local(&hub, "PAYMENT-1", definition, None).unwrap();
        assert_eq!(saved.source.expect("local source").kind, "local");

        let out = get_stack(&hub, GetStackArgs { worktree: Some("PAYMENT-1".into()) }).await;
        assert!(!out.error, "{}", out.text);
        assert!(out.text.contains("\"kind\": \"local\""), "{}", out.text);
        assert!(!out.text.contains("\"definition\""), "{}", out.text);
        assert!(out.text.contains("\"port\": 47100"), "{}", out.text);
        assert!(out.text.contains("https://localhost:47100"), "{}", out.text);
        assert!(!out.text.contains("No saved stack yet"), "{}", out.text);
    }

    #[test]
    fn the_stack_report_names_the_port_reuse_or_the_error() {
        let run = |state: &str, port: Option<u16>, url: Option<&str>, error: Option<&str>, reused: bool| crate::stack::Run {
            app: "Bill".into(),
            instance: "p::a".into(),
            state: state.into(),
            port,
            url: url.map(Into::into),
            error: error.map(Into::into),
            reused,
        };
        assert_eq!(stack_run_line(&run("running", Some(42318), Some("http://localhost:42318"), None, false)), "- Bill: running at http://localhost:42318");
        assert_eq!(stack_run_line(&run("running", None, None, None, true)), "- Bill: running (reused, already up)");
        assert_eq!(stack_run_line(&run("exited", Some(47100), None, None, false)), "- Bill: exited on port 47100");
        let failed = stack_run_line(&run("failed", None, None, Some("port 42318 is already in use"), false));
        assert_eq!(failed, "- Bill: failed. port 42318 is already in use");
    }

    fn port_1420_is_busy() -> bool {
        ["127.0.0.1:1420", "[::1]:1420"]
            .iter()
            .any(|a| std::net::TcpStream::connect_timeout(&a.parse().unwrap(), Duration::from_millis(300)).is_ok())
    }

    /// Starts one of this repo's own detected apps through the MCP tools, checks the URL it learned, then stops it
    /// and checks that nothing is left holding port 1420. Returns what `hub_start` reported.
    async fn run_this_repo_app_through_mcp(app_id: &str) -> String {
        assert!(!port_1420_is_busy(), "something already listens on 1420 (a running `pnpm dev` or `pnpm tauri dev`?)");
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_string_lossy().replace('\\', "/");
        let apps = crate::detect::discover_apps(std::path::Path::new(&repo));
        let app = apps.iter().find(|a| a.id == app_id).unwrap_or_else(|| panic!("{app_id} is not detected: {apps:?}")).clone();

        let hub = Hub::new(Vec::new(), |_| {});
        hub.set_groups(vec![Group {
            id: "main".into(),
            label: "main".into(),
            root: None,
            root_id: repo.clone(),
            root_path: repo.clone(),
            stack_checkout_for: None,
            main: true,
            projects: vec![Project { id: repo.clone(), repo: "umbler-hub".into(), path: repo.clone(), branch: None, apps: vec![app.clone()] }],
        }]);
        let addr = serve(hub.clone(), &[0]).await.unwrap();
        let call = |id: u32, tool: &str, args: String| {
            let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool}","arguments":{args}}}}}"#);
            async move { rpc_over_tcp(addr, "127.0.0.1", &body).await }
        };
        let args = format!(r#"{{"app":"{}","timeout_seconds":300}}"#, app.name);

        let started = call(1, "hub_start", args.clone()).await;
        assert!(started.contains("running (pid") && started.contains("at http://localhost:1420"), "{started}");
        assert_eq!(hub.ports().values().copied().collect::<Vec<_>>(), [1420]);
        assert!(port_1420_is_busy(), "vite is not listening");

        let listed = call(2, "hub_list_apps", r#"{"only_active":true}"#.into()).await;
        assert!(listed.contains("http://localhost:1420"), "{listed}");

        let stopped = call(3, "hub_stop", args).await;
        assert!(stopped.contains("exited"), "{stopped}");
        let freed = Instant::now() + Duration::from_secs(5);
        while port_1420_is_busy() {
            assert!(Instant::now() < freed, "port 1420 is still held after stop: the process tree was not killed");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(hub.ports().is_empty(), "the learned port goes with the run");
        started
    }

    #[tokio::test]
    #[ignore = "needs pnpm and this repo's node_modules; runs the repo's own vite dev server on 127.0.0.1:1420 (shares it with the tauri test: use --test-threads=1)"]
    async fn runs_this_repos_vite_dev_server_through_the_mcp_tools_and_stop_frees_its_port() {
        let started = run_this_repo_app_through_mcp("package.json#dev").await;
        assert!(started.contains("Local:"), "{started}");
    }

    #[tokio::test]
    #[ignore = "needs pnpm, Rust and a free 1420 (use --test-threads=1); opens a Spawner window from this repo's target dir (it exits at once if another Spawner is running, single-instance)"]
    async fn runs_this_repos_tauri_dev_through_the_mcp_tools_and_stop_closes_the_window_and_frees_the_port() {
        let started = run_this_repo_app_through_mcp("src-tauri/tauri.conf.json#tauri-dev").await;
        assert!(started.contains("Running `"), "{started}");
        let leftover = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", "Get-Process spawner -ErrorAction SilentlyContinue | Where-Object { $_.Path -like '*umbler-hub*target*' } | ForEach-Object { $_.Id }"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&leftover.stdout).trim().is_empty(), "the app window survived stop: {}", String::from_utf8_lossy(&leftover.stdout));
    }

    #[test]
    fn the_ui_json_names_tools_symbolically_and_holds_no_machine_path() {
        let app = crate::detect::dotnet::app_def(crate::detect::dotnet::Flavor::IisExpress, "src/Bill.csproj", "Bill", Some(42318));
        let json = serde_json::to_value(&app).unwrap();
        assert_eq!(json["kind"], "iis-express");
        assert_eq!(json["mode"], "service");
        assert_eq!(json["checkPort"], true);
        assert_eq!(json["steps"][0]["program"], json!({"type": "msbuild"}));
        assert_eq!(json["steps"][1]["program"], json!({"type": "iis-express"}));
        assert_eq!(json["steps"][1]["cwd"], "src");
        assert!(!json.to_string().contains(":\\") && !json.to_string().contains(":/"), "{json}");
    }

    #[test]
    fn candidate_ports_prefer_the_requested_then_saved_then_default_and_end_with_any() {
        let ports = candidate_ports(Some(47_830), Some(50_000));
        assert_eq!(&ports[..3], &[50_000, 47_830, DEFAULT_PORT]);
        assert_eq!(ports.last(), Some(&0));
        assert_eq!(ports.iter().filter(|p| **p == 47_830).count(), 1);
        assert_eq!(candidate_ports(None, None)[0], DEFAULT_PORT);
    }

    #[tokio::test]
    async fn a_busy_port_falls_through_to_the_next_free_one() {
        let busy = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let busy_port = busy.local_addr().unwrap().port();
        let hub = Hub::new(Vec::new(), |_| {});
        let addr = serve(hub, &[busy_port, 0]).await.unwrap();
        assert_ne!(addr.port(), busy_port);
        let reply = rpc_over_tcp(addr, "127.0.0.1", r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).await;
        assert!(reply.contains("200 OK"), "{reply}");
    }
}
