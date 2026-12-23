#![windows_subsystem = "windows"]

#[cfg(feature = "portable")]
mod portable;

mod activity;
mod chrome;
mod startup;
mod summary;
use activity::Log;
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};
use tauri::{Manager, State, menu::MenuBuilder, tray::TrayIconBuilder};
use tokio::sync::oneshot;
use windows_skydive::network;

fn legacy_network() -> String {
    "tailscale".into()
}

// The avatar and its chat balloon belong to Jan alone: keep them out
// of screen capture so they never block the agent's view of the
// desktop, and register them so synthetic input refuses to click them.
fn hide_from_capture(window: &tauri::WebviewWindow) {
    if let Ok(hwnd) = window.hwnd() {
        let raw = hwnd.0 as isize;
        windows_skydive::register_private_window(raw);
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SetWindowDisplayAffinity(
                raw as windows_sys::Win32::Foundation::HWND,
                windows_sys::Win32::UI::WindowsAndMessaging::WDA_EXCLUDEFROMCAPTURE,
            );
        }
    }
}

#[tauri::command]
fn start_avatar_drag(window: tauri::WebviewWindow) {
    let _ = window.start_dragging();
}

#[tauri::command]
fn toggle_chat(app: tauri::AppHandle) {
    let (Some(avatar), Some(chat)) = (
        app.get_webview_window("avatar"),
        app.get_webview_window("chat"),
    ) else {
        return;
    };
    if chat.is_visible().unwrap_or(false) {
        let _ = chat.hide();
        return;
    }
    if let (Ok(pos), Ok(size)) = (avatar.outer_position(), avatar.outer_size()) {
        let x = pos.x + size.width as i32 / 2 - 210;
        // The avatar image sits centered in a padded window so its
        // shadow is not clipped; open the balloon just under the image.
        let y = pos.y + size.height as i32 - 14;
        let _ = chat.set_position(tauri::PhysicalPosition::new(x.max(0), y));
    }
    let _ = chat.show();
    let _ = chat.set_focus();
}

#[tauri::command]
fn adapters() -> Result<Vec<network::Adapter>, String> {
    network::adapters().map_err(|e| e.to_string())
}
use windows_skydive::indicators::ToastSettings;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Settings {
    #[serde(default = "legacy_network")]
    network: String,
    port: u16,
    retention: u16,
    #[serde(flatten)]
    toast: ToastSettings,
}

impl Settings {
    fn valid(&self) -> bool {
        self.toast.valid() && self.port > 0 && (1..=3650).contains(&self.retention)
    }
}
struct Server {
    settings: Settings,
    path: PathBuf,
    phase: &'static str,
    endpoint: Option<String>,
    started: Option<Instant>,
    error: String,
    stop: Option<oneshot::Sender<()>>,
    log: Log,
}
type Control = Arc<Mutex<Server>>;

impl Server {
    fn start(&mut self, shared: Control, login: bool) {
        let (tx, rx) = oneshot::channel();
        self.stop = Some(tx);
        self.phase = "Starting";
        self.error.clear();
        let port = self.settings.port;
        let network = self.settings.network.clone();

        let log = self.log.clone();
        tauri::async_runtime::spawn(async move {
            let result = tokio::select! {
                biased;
                _=rx=>Ok(()),
                res=run(shared.clone(),port,network,log.clone(),login)=>res,
            };
            let mut server = shared.lock().unwrap();
            server.stop = None;
            server.started = None;
            server.endpoint = None;
            match result {
                Ok(()) => {
                    server.phase = "Stopped";
                    log.append("System", "Server stopped", "OK", None);
                }
                Err(message) => {
                    server.phase = "Error";
                    server.error = message;
                    log.append("System", "Server error", "Failed", None);
                }
            }
        });
    }

    fn stop(&mut self) {
        if let Some(tx) = self.stop.take() {
            self.phase = "Stopping";
            let _ = tx.send(());
        }
    }
    fn active(&self) -> bool {
        matches!(self.phase, "Running" | "Starting" | "Stopping")
    }
    fn status(&self) -> Value {
        let progress = self.log.progress.lock().unwrap();
        json!({"phase":self.phase,"endpoint":self.endpoint,"seconds":self.started.map(|t|t.elapsed().as_secs()),"error":self.error,"settings":self.settings,"version":env!("CARGO_PKG_VERSION"),"revision":progress.revision,"logError":progress.failed})
    }
}

#[cfg(not(feature = "portable"))]
fn runtime() -> std::io::Result<PathBuf> {
    Ok(std::env::current_exe()?.parent().unwrap().join("bin"))
}

async fn run(
    state: Control,
    port: u16,
    network: String,
    log: Log,
    login: bool,
) -> Result<(), String> {
    #[cfg(feature = "portable")]
    let dir = portable::prepare();
    #[cfg(not(feature = "portable"))]
    let dir = runtime();
    let dir = dir.map_err(|_| "Cannot prepare the HCU runtime.")?;
    // A VPN adapter may appear after Windows launches the tray app. Wait only
    // before starting HCU, with the same cancellation path as a manual start.
    if login && network != "local" && !network.starts_with("custom:") {
        for _ in 0..60 {
            if network::address(&network).is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
    let ready = |url, hosts: String| {
        let mut server = state.lock().unwrap();
        if server.phase == "Starting" {
            server.phase = "Running";
            server.started = Some(Instant::now());
            server.endpoint = Some(url);
            log.append(
                "System",
                &format!("Server started · Accepted hosts: {hosts}"),
                "OK",
                None,
            );
        }
    };
    match windows_skydive::serve_desktop(
        dir,
        port,
        network,
        ready,
        |p, r, t, read| summary::record(&log, p, r, t, read),
        || state.lock().unwrap().settings.toast,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(e) => {
            let message = e.to_string();
            if message == "Stopped by Escape" {
                return Ok(());
            }
            Err(if message.starts_with("Port ") {
                format!(
                    "Port {port} unavailable. Stop the other server or change the port in Settings."
                )
            } else if message.starts_with("Network adapter") || message.starts_with("Custom ") {
                message
            } else if message.starts_with("Missing ") {
                "HCU runtime files are missing. Check the installation.".into()
            } else if message.starts_with("HCU timeout") {
                "HCU timed out. Check desktop state before retrying.".into()
            } else if message == "HCU exited" {
                "HCU exited unexpectedly.".into()
            } else {
                "Server error. Check the HCU runtime and local configuration.".into()
            })
        }
    }
}

// Keep the secret out of the status response and saved preferences.
#[tauri::command]
fn bearer_token(state: State<Control>) -> Result<String, String> {
    if state.lock().unwrap().phase != "Running" {
        return Err("Start the server first.".into());
    }
    windows_skydive::config_dir()
        .and_then(|dir| windows_skydive::read_token(&dir))
        .map_err(|_| "Cannot read the bearer token.".into())
}

#[tauri::command]
async fn preview_toast(settings: ToastSettings, burst: bool) -> Result<(), String> {
    if !settings.valid() {
        return Err("Invalid toast settings.".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        windows_skydive::indicators::preview(settings, burst)
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| "Could not display preview.".into())
}

#[tauri::command]
fn control(
    state: State<Control>,
    action: &str,
    settings: Option<Settings>,
) -> Result<Value, String> {
    let mut server = state.lock().unwrap();
    match action {
        "start" if !server.active() => server.start(state.inner().clone(), false),
        "save" => {
            let next = settings
                .filter(Settings::valid)
                .ok_or("Invalid port, toast size, duration or retention period.")?;
            if let Some(host) = next.network.strip_prefix("custom:") {
                network::validate_custom(host).map_err(|e| e.to_string())?;
            }
            if server.active()
                && (next.port != server.settings.port || next.network != server.settings.network)
            {
                return Err("Stop the server before changing the network or port.".into());
            }
            let tmp = server.path.with_extension("tmp");
            fs::create_dir_all(server.path.parent().unwrap())
                .and_then(|_| fs::write(&tmp, serde_json::to_vec(&next)?))
                .and_then(|_| fs::rename(tmp, &server.path))
                .map_err(|_| "Cannot save settings.")?;
            server.log.retain(next.retention);
            server.settings = next;
        }
        "stop" => server.stop(),
        "status" | "start" => {}
        _ => return Err("Unknown action".into()),
    }
    Ok(server.status())
}

#[tauri::command]
async fn history(
    state: State<'_, Control>,
    filter: activity::Filter,
) -> Result<Vec<Value>, String> {
    let log = state.lock().unwrap().log.clone();
    tauri::async_runtime::spawn_blocking(move || log.read(filter))
        .await
        .map_err(|_| "Log reader stopped.")?
        .map_err(|_| "Cannot read activity logs.".into())
}

#[tauri::command]
fn clear_logs(state: State<Control>) -> Result<(), String> {
    let log = state.lock().unwrap().log.clone();
    log.clear()
}

#[tauri::command]
fn open_logs() -> Result<(), String> {
    std::process::Command::new("explorer.exe")
        .arg(data_dir().join("logs"))
        .spawn()
        .map(|_| ())
        .map_err(|_| "Cannot open logs folder.".into())
}

fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA missing"))
        .join("Windows-Skydive")
}

fn main() {
    if chrome::native_host() || windows_skydive::indicators::renderer_mode() {
        return;
    }

    let login = std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--start-at-login");
    if login && !startup::start_at_login(None).unwrap_or(false) {
        return;
    }
    let path = data_dir().join("settings.json");
    let mut error = String::new();
    let settings = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Settings>(&bytes)
            .ok()
            .filter(Settings::valid),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Settings {
            network: "local".into(),
            port: windows_skydive::PORT,
            retention: 30,
            toast: ToastSettings::default(),
        }),
        _ => None,
    }
    .unwrap_or_else(|| {
        error = "Cannot read settings. Review defaults in Settings.".into();
        Settings {
            network: "local".into(),
            port: windows_skydive::PORT,
            retention: 30,
            toast: ToastSettings::default(),
        }
    });
    #[cfg(feature = "portable")]
    if !login {
        // Portable builds can extract and verify the bundled files without opening
        // the tray or starting the server. Packaging checks use --prepare-runtime.
        let prepared = portable::prepare();
        if std::env::args_os()
            .nth(1)
            .is_some_and(|a| a == "--prepare-runtime")
        {
            std::process::exit(if prepared.is_ok() { 0 } else { 1 });
        }
        if prepared.is_err() {
            error = "HCU extraction failed.".into();
        }
    }

    let mut context = tauri::generate_context!();
    let auto_start = login && error.is_empty();
    if auto_start {
        context.config_mut().app.windows[0].visible = false;
    }
    let server = Server {
        log: Log::new(data_dir().join("logs"), settings.retention),
        settings,
        path,
        phase: if error.is_empty() { "Stopped" } else { "Error" },
        error,
        started: None,
        endpoint: None,
        stop: None,
    };
    tauri::Builder::default()
        .manage(Control::new(Mutex::new(server)))
        .invoke_handler(tauri::generate_handler![
            startup::start_at_login,
            chrome::register_browser_host,
            chrome::open_extension_store,
            adapters,
            control,
            history,
            clear_logs,
            open_logs,
            bearer_token,
            preview_toast,
            start_avatar_drag,
            toggle_chat
        ])
        .setup(move |app| {
            let menu = MenuBuilder::new(app)
                .text("show", "Open Windows Skydive")
                .text("stop", "Stop server")
                .separator()
                .text("exit", "Quit")
                .build()?;
            TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("Windows Skydive")
                .menu(&menu)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "stop" => app.state::<Control>().lock().unwrap().stop(),
                    "exit" => {
                        app.state::<Control>().lock().unwrap().stop();
                        let log = app.state::<Control>().lock().unwrap().log.clone();
                        log.append("System", "Application quit", "OK", None);
                        log.flush();
                        app.exit(0)
                    }
                    _ => {}
                })
                .build(app)?;
            if let Some(avatar) = app.get_webview_window("avatar") {
                hide_from_capture(&avatar);
                if let Ok(Some(monitor)) = app.primary_monitor() {
                    let w = monitor.size().width as i32;
                    let _ = avatar.set_position(tauri::PhysicalPosition::new((w - 104) / 2, 0));
                }
                let _ = avatar.show();
            }
            if let Some(chat) = app.get_webview_window("chat") {
                hide_from_capture(&chat);
            }
            if auto_start {
                let state = app.state::<Control>();
                state.lock().unwrap().start(state.inner().clone(), true);
            }
            Ok(())
        })
        .on_window_event(|w, e| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = e {
                api.prevent_close();
                let _ = w.hide();
            }
        })
        .run(context)
        .expect("Windows GUI startup failed");
}

#[test]
fn settings_limits() {
    for (port, retention, valid) in [
        (0, 30, false),
        (1, 1, true),
        (65535, 3650, true),
        (8766, 0, false),
        (8766, 3651, false),
    ] {
        assert_eq!(
            Settings {
                network: "local".into(),
                port,
                retention,
                toast: ToastSettings::default()
            }
            .valid(),
            valid
        );
    }
}

#[test]
fn saved_network_round_trip() {
    for id in ["local", "tailscale", "{adapter-id}", "custom:localhost"] {
        let settings: Settings =
            serde_json::from_value(json!({"port":8766,"retention":30,"network":id})).unwrap();
        assert_eq!(serde_json::to_value(settings).unwrap()["network"], id);
    }
}

// Older settings files have no corner preference.
#[test]
fn default_toast_corner() {
    let settings: Settings = serde_json::from_value(json!({"port":8766,"retention":30})).unwrap();
    assert!(settings.network == "tailscale");
    assert_eq!(
        settings.toast.toast_corner,
        windows_skydive::indicators::Corner::BottomLeft
    );
    assert_eq!(
        serde_json::to_value(settings).unwrap()["toast_corner"],
        "bottom_left"
    );
}

// Loading an older corner-only file preserves its corner and adds the new defaults.
#[test]
fn toast_preferences_round_trip() {
    let mut old: Settings =
        serde_json::from_value(json!({"port":8766,"retention":30,"toast_corner":"top_right"}))
            .unwrap();
    assert_eq!((old.toast.toast_size, old.toast.toast_ms), (125, 2000));
    old.toast.toast_size = 175;
    old.toast.toast_ms = 1500;
    let saved = serde_json::to_value(old).unwrap();
    assert_eq!(saved["toast_corner"], "top_right");
    let mut restored: Settings = serde_json::from_value(saved).unwrap();
    assert_eq!(
        (restored.toast.toast_size, restored.toast.toast_ms),
        (175, 1500)
    );
    assert!(restored.valid());
    restored.toast.toast_ms = 0;
    assert!(!restored.valid());
}
