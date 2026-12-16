mod agent;
mod companion;
mod detect;
mod discovery;
mod job;
mod level;
mod mcp;
mod model;
mod presets;
mod provide_checkout;
mod review;
mod roots;
mod runner;
mod settings;
mod stack;
mod stack_checkout;
mod watch;
mod worktree;
#[cfg(test)]
mod testutil;

use companion::Companion;
use model::{Group, InstanceState, LogLine, Root};
use runner::{Hub, HubEvent};
use settings::{Settings, SettingsStore};
use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

/// Passed by the login entry so Spawner can start hidden in the tray.
const AUTOSTART_ARG: &str = "--autostart";
/// Written once the first-run default has been applied, so turning it off in the tray sticks.
const AUTOSTART_MARKER: &str = "autostart-initialized";

/// `UMBLER_ROOT` and `UMBLER_HUB_MCP_PORT` are the pre-rename env var names, still read as a fallback so existing setups keep working.
/// The value is a `;`-separated list of folders that only seeds the roots until `roots.json` exists.
fn env_roots() -> Option<String> {
    std::env::var("SPAWNER_ROOT").or_else(|_| std::env::var("UMBLER_ROOT")).ok()
}

/// A debug build gets its own identifier, so it runs beside an installed Spawner: its own single-instance lock,
/// its own app data directory (roots, MCP port file) and a "(dev)" window title.
fn context() -> tauri::Context {
    let mut context = tauri::generate_context!();
    if cfg!(debug_assertions) {
        let config = context.config_mut();
        config.identifier.push_str(".dev");
        for window in &mut config.app.windows {
            window.title.push_str(" (dev)");
        }
    }
    context
}

/// A file in Spawner's app data directory, next to `mcp-port.txt`.
fn data_file(app: &AppHandle, name: &str) -> tauri::Result<PathBuf> {
    Ok(app.path().app_data_dir()?.join(name))
}

fn requested_mcp_port() -> Option<u16> {
    std::env::var("SPAWNER_MCP_PORT").or_else(|_| std::env::var("UMBLER_HUB_MCP_PORT")).ok().and_then(|p| p.parse().ok())
}

/// Where the MCP server listens. Both fields empty means it is still starting.
#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct McpInfo {
    url: Option<String>,
    error: Option<String>,
    /// The port Hub would normally use was taken, so clients configured for it need updating.
    port_changed: bool,
}

type McpState = Arc<Mutex<McpInfo>>;

#[tauri::command]
async fn scan(hub: State<'_, Arc<Hub>>, initial: Option<bool>) -> Result<Vec<Group>, String> {
    Ok(if initial.unwrap_or(false) { hub.ensure_scanned().await } else { hub.rescan().await })
}

#[tauri::command]
fn get_roots(hub: State<'_, Arc<Hub>>) -> Vec<Root> {
    hub.roots()
}

#[tauri::command]
async fn add_root(hub: State<'_, Arc<Hub>>, path: String, label: Option<String>) -> Result<Vec<Root>, String> {
    let roots = hub.add_root(&path, label)?;
    hub.inner().rescan().await;
    Ok(roots)
}

#[tauri::command]
async fn remove_root(hub: State<'_, Arc<Hub>>, path: String) -> Result<Vec<Root>, String> {
    let roots = hub.remove_root(&path)?;
    hub.inner().rescan().await;
    Ok(roots)
}

#[tauri::command]
async fn conclude_worktree(hub: State<'_, Arc<Hub>>, group_id: String, force: Option<bool>) -> Result<worktree::Concluded, String> {
    hub.inner().conclude(&group_id, force.unwrap_or(false)).await
}

#[tauri::command]
async fn restore_worktrees(hub: State<'_, Arc<Hub>>, removed: Vec<worktree::Removed>) -> Result<(), String> {
    hub.inner().restore(removed).await
}

/// Presets and pins, kept as one JSON document the UI owns (the MCP server reads the presets from it). They live in the app data directory so a webview reset cannot wipe them.
const UI_STATE_FILE: &str = presets::FILE_NAME;

/// The port overrides the user set per checkout. Never committed: a worktree can move a port without touching a repo.
const PORTS_FILE: &str = "ports.json";

#[tauri::command]
fn load_ui_state(app: AppHandle) -> Result<Option<String>, String> {
    let file = data_file(&app, UI_STATE_FILE).map_err(|e| e.to_string())?;
    match std::fs::read_to_string(&file) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", file.display())),
    }
}

#[tauri::command]
fn save_ui_state(app: AppHandle, json: String) -> Result<(), String> {
    let file = data_file(&app, UI_STATE_FILE).map_err(|e| e.to_string())?;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    // Write beside the target and rename, so a crash mid-write never leaves a half file.
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &file).map_err(|e| format!("cannot write {}: {e}", file.display()))
}

#[tauri::command]
fn get_watched(hub: State<'_, Arc<Hub>>) -> Vec<String> {
    hub.watched()
}

#[tauri::command]
fn set_watch(hub: State<'_, Arc<Hub>>, repo: String, app_id: String, on: bool) -> Result<Vec<String>, String> {
    hub.set_watch(&repo, &app_id, on)
}

#[tauri::command]
fn get_settings(store: State<'_, Arc<SettingsStore>>) -> Settings {
    store.settings()
}

/// Every window keeps its own copy of the settings, so a change is sent to all of them.
#[tauri::command]
fn set_settings(app: AppHandle, store: State<'_, Arc<SettingsStore>>, companion: State<'_, Arc<Companion>>, settings: Settings) -> Result<(), String> {
    store.save(settings)?;
    companion.set_enabled(&app, settings.companion);
    let _ = app.emit("settings-changed", settings);
    Ok(())
}

/// The last scan, without scanning again: the companion only needs the app names.
#[tauri::command]
fn groups(hub: State<'_, Arc<Hub>>) -> Vec<Group> {
    hub.groups()
}

/// Brings Spawner to the front. With an `instance` it shows only that app's log; without one it takes over the view
/// the companion saved (apps, level, search and scroll position).
#[tauri::command]
fn companion_open(app: AppHandle, instance: Option<String>) {
    show_main_window(&app);
    let _ = match instance {
        Some(id) => app.emit_to("main", "focus-instance", id),
        None => app.emit_to("main", "restore-view", ()),
    };
}

/// Stops showing an app that ended in an error, so the companion can go away once nothing else needs it.
#[tauri::command]
fn companion_dismiss(app: AppHandle, companion: State<'_, Arc<Companion>>, instance: String) {
    companion.dismiss(&app, &instance);
}

#[tauri::command]
fn mcp_info(state: State<'_, McpState>) -> McpInfo {
    state.lock().unwrap().clone()
}

#[tauri::command]
async fn agent_check(kind: agent::Agent) -> agent::AgentStatus {
    tauri::async_runtime::spawn_blocking(move || agent::check(kind)).await.unwrap_or(agent::AgentStatus { installed: false, version: None })
}

#[tauri::command]
async fn agent_link(kind: agent::Agent, state: State<'_, McpState>) -> Result<agent::LinkStatus, String> {
    let url = state.lock().unwrap().url.clone().unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || agent::link_status(kind, &url)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn agent_connect(kind: agent::Agent, state: State<'_, McpState>) -> Result<(), String> {
    let url = state.lock().unwrap().url.clone().ok_or("the MCP server is not running")?;
    tauri::async_runtime::spawn_blocking(move || agent::connect(kind, &url)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn agent_add_guidance(kind: agent::Agent, snippet: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || agent::add_guidance(kind, &snippet)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
fn open_port(port: u16) -> Result<(), String> {
    open_url(format!("http://localhost:{port}"))
}

/// Opens a link in the user's browser. WebView2 refuses `window.open`, so the OS does it; only http(s) is allowed.
#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("only http and https links can be opened".into());
    }
    let mut cmd = std::process::Command::new("explorer");
    cmd.arg(&url);
    discovery::no_window(&mut cmd);
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[tauri::command]
fn start(hub: State<'_, Arc<Hub>>, project_id: String, app_id: String, force: Option<bool>) -> Result<(), String> {
    hub.inner().start_with(&project_id, &app_id, force.unwrap_or(false))
}

#[tauri::command]
fn stop(hub: State<'_, Arc<Hub>>, instance_id: String) -> Result<(), String> {
    hub.stop(&instance_id)
}

#[tauri::command]
fn instance_states(hub: State<'_, Arc<Hub>>) -> HashMap<String, InstanceState> {
    hub.states()
}

#[tauri::command]
fn instance_ports(hub: State<'_, Arc<Hub>>) -> HashMap<String, u16> {
    hub.ports()
}

#[tauri::command]
fn logs_since(hub: State<'_, Arc<Hub>>, since: u64) -> Vec<LogLine> {
    hub.logs_since(since)
}

/// The stack card of a worktree: its local saved stack, reusable repository default, or legacy `spawner.stack.json`
/// resolved with the saved port overrides, or its detected service apps when it has no stack.
#[tauri::command]
async fn stack(hub: State<'_, Arc<Hub>>, worktree: String) -> Result<stack::StackOut, String> {
    hub.ensure_scanned().await;
    stack::current(hub.inner(), &worktree)
}

#[tauri::command]
async fn provide_stack_checkout(
    app: AppHandle,
    hub: State<'_, Arc<Hub>>,
    worktree: String,
    repo: String,
    remote: Option<String>,
) -> Result<stack::StackOut, String> {
    let managed_dir = data_file(&app, "stack-checkouts").map_err(|e| e.to_string())?;
    provide_checkout::provide(hub.inner(), &managed_dir, &worktree, &repo, remote.as_deref()).await
}

/// Saves a stack locally in Spawner for `worktree`, never in its checkout. With `reuseProjectId`, also saves it as
/// the default for new worktrees of that project's repository on this machine.
#[tauri::command]
async fn save_local_stack(
    hub: State<'_, Arc<Hub>>,
    worktree: String,
    definition: stack::StackFile,
    reuse_project_id: Option<String>,
) -> Result<stack::StackOut, String> {
    hub.ensure_scanned().await;
    stack::save_local(hub.inner(), &worktree, definition, reuse_project_id.as_deref())
}

/// Compatibility shim for the old "Use detected apps" IPC: saves the detected service apps locally for the worktree
/// instead of writing `spawner.stack.json`. `apps` keeps only the ones ticked on the card.
#[tauri::command]
async fn write_stack(hub: State<'_, Arc<Hub>>, worktree: String, apps: Option<Vec<String>>) -> Result<stack::StackOut, String> {
    hub.ensure_scanned().await;
    stack::write(hub.inner(), &worktree, apps.as_deref())
}

#[tauri::command]
fn set_port(hub: State<'_, Arc<Hub>>, project_id: String, app_id: String, port: Option<u16>) -> Result<(), String> {
    hub.set_port_override(&project_id, &app_id, port)
}

/// The next port that nothing listens on and no app is assigned, for the "Use N and start" answer to a busy port.
#[tauri::command]
fn free_port(hub: State<'_, Arc<Hub>>, port: u16) -> u16 {
    hub.free_port_suggestion(port)
}

#[tauri::command]
async fn start_stack(hub: State<'_, Arc<Hub>>, worktree: String, apps: Option<Vec<String>>) -> Result<Vec<stack::Run>, String> {
    // The window waits this long; the MCP start uses its own timeout.
    stack::start(hub.inner(), &worktree, apps, Duration::from_secs(240)).await
}

#[tauri::command]
async fn stop_stack(
    hub: State<'_, Arc<Hub>>,
    worktree: String,
    keep_shared: Option<bool>,
    apps: Option<Vec<String>>,
) -> Result<Vec<stack::Stop>, String> {
    stack::stop(hub.inner(), &worktree, keep_shared.unwrap_or(false), apps).await
}

/// The open PRs of every repo in the scan, for the rail's "In review" section. Read-only, and cached per repo.
#[tauri::command]
async fn open_prs(hub: State<'_, Arc<Hub>>, force: Option<bool>) -> Result<review::PrFeed, String> {
    let checkouts = review::checkouts(&hub.ensure_scanned().await);
    let force = force.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || review::open_prs(&checkouts, force)).await.map_err(|e| e.to_string())
}

/// Every window keeps its own copy of the log, so they are told which part was cleared.
#[tauri::command]
fn clear_logs(app: AppHandle, hub: State<'_, Arc<Hub>>, instance_id: Option<String>) {
    hub.clear_logs(instance_id.as_deref());
    let _ = app.emit("logs-cleared", instance_id);
}

fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// Turns on start-on-login the first time a release build runs; after that the tray toggle owns it.
fn enable_autostart_once(app: &AppHandle) {
    if cfg!(debug_assertions) {
        return;
    }
    let Ok(marker) = data_file(app, AUTOSTART_MARKER) else { return };
    if marker.exists() {
        return;
    }
    if app.autolaunch().enable().is_ok() {
        if let Some(dir) = marker.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&marker, "");
    }
}

/// The tray's "Start on login" check, kept in managed state so the window toggle can update it.
struct TrayLogin(CheckMenuItem<tauri::Wry>);

/// The OS owns start-on-login (the login entry), so the state is read and written there, not in the saved settings.
fn apply_start_on_login(app: &AppHandle, on: bool) -> Result<(), String> {
    let autolaunch = app.autolaunch();
    let result = if on { autolaunch.enable() } else { autolaunch.disable() };
    result.map_err(|e| e.to_string())?;
    let actual = autolaunch.is_enabled().map_err(|e| e.to_string())?;
    if let Some(login) = app.try_state::<TrayLogin>() {
        let _ = login.0.set_checked(actual);
    }
    let _ = app.emit("start-on-login-changed", actual);
    Ok(())
}

#[tauri::command]
fn get_start_on_login(app: AppHandle) -> Result<bool, String> {
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
fn set_start_on_login(app: AppHandle, on: bool) -> Result<(), String> {
    apply_start_on_login(&app, on)
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Show Spawner", true, None::<&str>)?;
    let login = CheckMenuItem::with_id(app, "login", "Start on login", true, app.autolaunch().is_enabled().unwrap_or(false), None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &login, &quit])?;
    app.manage(TrayLogin(login.clone()));
    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip("Spawner")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "show" => show_main_window(app),
            "login" => {
                let _ = apply_start_on_login(app, login.is_checked().unwrap_or(false));
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main_window(app)))
        .plugin(tauri_plugin_dialog::init())

        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec![AUTOSTART_ARG])))
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            match event {
                WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let _ = window.hide();
                }
                WindowEvent::Focused(focused) => {
                    if let Some(companion) = window.try_state::<Arc<Companion>>() {
                        companion.set_main_focused(window.app_handle(), *focused);
                    }
                }
                _ => {}
            }
        })
        .plugin(tauri_plugin_process::init())
        .setup(|app| {
            #[cfg(desktop)]
            app.handle().plugin(tauri_plugin_updater::Builder::new().build())?;
            enable_autostart_once(app.handle());
            build_tray(app.handle())?;
            if std::env::args().any(|a| a == AUTOSTART_ARG) {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
            }
            let handle = app.handle().clone();
            let roots_file = data_file(app.handle(), roots::FILE_NAME)?;
            let store = Arc::new(SettingsStore::load(data_file(app.handle(), settings::FILE_NAME)?));
            app.manage(store.clone());
            let companion = Arc::new(Companion::new(store.settings().companion));
            app.manage(companion.clone());
            let hub = Hub::new(roots::load(&roots_file, env_roots().as_deref()), move |event| {
                let _ = match event {
                    HubEvent::State(s) => {
                        companion.on_state(&handle, &s);
                        handle.emit("instance-state", s)
                    }
                    HubEvent::Log(l) => handle.emit("log-line", l),
                    HubEvent::Port(p) => handle.emit("instance-port", p),
                    HubEvent::Groups(g) => handle.emit("groups-changed", g),
                };
            });
            let mcp_state: McpState = Arc::default();
            hub.persist_roots_to(roots_file);
            hub.persist_watch_to(data_file(app.handle(), watch::FILE_NAME)?);
            hub.read_ui_state_from(data_file(app.handle(), UI_STATE_FILE)?);
            let ports_file = data_file(app.handle(), PORTS_FILE)?;
            hub.read_ports_from(ports_file.clone());
            hub.persist_ports_to(ports_file);
            let stacks_file = data_file(app.handle(), stack::STORED_FILE)?;
            hub.persist_stacks_to(stacks_file);
            app.manage(hub.clone());
            app.manage(mcp_state.clone());
            let port_file = data_file(app.handle(), "mcp-port.txt")?;
            tauri::async_runtime::spawn(async move {
                let saved = std::fs::read_to_string(&port_file).ok().and_then(|t| t.trim().parse::<u16>().ok());
                let usual = requested_mcp_port().or(saved).unwrap_or(mcp::DEFAULT_PORT);
                let ports = mcp::candidate_ports(saved, requested_mcp_port());
                let info = match mcp::serve(hub.clone(), &ports).await {
                    Ok(addr) => {
                        if let Some(dir) = port_file.parent() {
                            let _ = std::fs::create_dir_all(dir);
                        }
                        let _ = std::fs::write(&port_file, addr.port().to_string());
                        McpInfo { url: Some(format!("http://{addr}/mcp")), error: None, port_changed: addr.port() != usual }
                    }
                    Err(e) => McpInfo { url: None, error: Some(e), port_changed: false },
                };
                *mcp_state.lock().unwrap() = info;
                hub.ensure_scanned().await;
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            scan,
            get_roots,
            add_root,
            remove_root,
            conclude_worktree,
            restore_worktrees,
            mcp_info,
            get_settings,
            set_settings,
            get_start_on_login,
            set_start_on_login,
            groups,
            companion_open,
            companion_dismiss,
            companion::companion_place,
            companion::companion_drag,
            companion::companion_focus,
            companion::companion_pointer,
            get_watched,
            set_watch,
            load_ui_state,
            save_ui_state,
            agent_check,
            agent_link,
            agent_connect,
            agent_add_guidance,
            open_port,
            open_url,
            start,
            stop,
            instance_states,
            instance_ports,
            logs_since,
            clear_logs,
            stack,
            save_local_stack,
            write_stack,
            provide_stack_checkout,
            set_port,
            free_port,
            start_stack,
            stop_stack,
            open_prs
        ])
        .build(context())
        .expect("error while building tauri application");

    app.run(|handle, event| {
        if let RunEvent::Exit = event {
            if let Some(hub) = handle.try_state::<Arc<Hub>>() {
                hub.stop_all();
            }
        }
    });
}
