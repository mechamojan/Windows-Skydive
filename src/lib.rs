//! Both the tray app and CLI run this bridge. Start at run_with_runtime for startup.
//! For a single Hermes request, follow authorize -> handle -> exchange.

pub mod dom;
mod gui;
pub mod indicators;

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    sync::{mpsc, oneshot},
    time::{sleep, timeout},
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};

pub const PORT: u16 = 8766;

/// Mark a window as private to the person at the PC: synthetic input
/// aimed at it is refused. The desktop app registers the avatar and
/// chat balloon and also excludes them from screen capture.
pub fn register_private_window(hwnd: isize) {
    gui::register_private_window(hwnd);
}
const HIDDEN: u32 = 0x08000000;

pub fn config_dir() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA missing")?)
            .join("GUI-Owl-MCP"),
    )
}

// Reading for Settings must never create credentials or rewrite the client YAML.
pub fn read_token(dir: &Path) -> Result<String> {
    let path = dir.join("hermes-token.txt");
    let token = fs::read_to_string(path)?;
    let token = token.trim();
    ensure!(
        token.len() >= 32
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "Invalid token file"
    );

    Ok(token.to_owned())
}

// Keep the same token across restarts so previously configured clients still work.
fn credentials(dir: &Path, host: &str) -> Result<String> {
    fs::create_dir_all(dir)?;
    let path = dir.join("hermes-token.txt");
    if !path.exists() {
        let mut file = fs::File::create_new(&path)?;
        for b in rand::random::<[u8; 32]>() {
            write!(file, "{b:02x}")?;
        }
    }

    let token = read_token(dir)?;
    fs::write(
        dir.join("windows_gui.yaml"),
        format!(
            "  windows_gui:\n    url: \"http://{host}/mcp\"\n    timeout: 120\n    headers:\n      Authorization: \"Bearer {token}\"\n"
        ),
    )?;
    Ok(format!("Bearer {token}"))
}

// Each queued request carries a private return address. The desktop loop sends
// exactly one JSON reply back to the HTTP handler that queued it.
type Call = (Value, oneshot::Sender<Value>);

#[derive(Clone)]
struct Bridge {
    host: String,
    magic_dns_hosts: Vec<String>,
    auth: String,
    tx: mpsc::Sender<Call>,
}

// A wildcard listener still requires the exact destination IP and port on each connection.
#[derive(Clone)]
struct Destination(String);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, TcpListener>>
    for Destination
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, TcpListener>) -> Self {
        Self(
            stream
                .io()
                .local_addr()
                .expect("accepted TCP socket")
                .to_string(),
        )
    }
}

async fn authorize(State(s): State<Bridge>, req: Request, next: Next) -> Response {
    let h = req.headers();
    let host = req
        .extensions()
        .get::<axum::extract::ConnectInfo<Destination>>()
        .map_or(&s.host, |info| &info.0.0);

    // Hermes connects directly. Reject browser requests that carry an Origin header
    // and require the listening IP and port or a discovered MagicDNS name.
    if h.contains_key(header::ORIGIN)
        || !h.get(header::HOST).is_some_and(|v| {
            v.as_bytes() == host.as_bytes()
                || s.magic_dns_hosts
                    .iter()
                    .any(|name| v.as_bytes().eq_ignore_ascii_case(name.as_bytes()))
        })
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !bool::from(
        h.get(header::AUTHORIZATION)
            .map_or(&[][..], |v| v.as_bytes())
            .ct_eq(s.auth.as_bytes()),
    ) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

fn router(s: Bridge) -> Router {
    Router::new()
        .route("/mcp", post(handle))
        .layer(middleware::from_fn_with_state(s.clone(), authorize))
        .with_state(s)
}

async fn handle(State(s): State<Bridge>, Json(q): Json<Value>) -> Response {
    let id = &q["id"];
    let method = q["method"].as_str().unwrap_or_default();
    if q["jsonrpc"] != "2.0" || method.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if q.get("id").is_none() && method.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }
    if !(id.is_string() || id.is_number()) {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let reply = |r: Value| Json(json!({"jsonrpc":"2.0","id":id,"result":r})).into_response();
    let error = |code: i32, message: &str| {
        Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}))
            .into_response()
    };

    // Hermes and HCU each have their own initialization exchange. Reconnecting
    // Hermes should leave the existing HCU session and its window references intact.
    match method {
        "initialize" => {
            let version = match q["params"]["protocolVersion"].as_str() {
                Some("2025-03-26") => "2025-03-26",
                _ => "2025-06-18",
            };
            return reply(
                json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"windows-skydive","version":env!("CARGO_PKG_VERSION")}}),
            );
        }
        "ping" => return reply(json!({})),
        "tools/list" => {}
        "tools/call"
            if matches!(
                q["params"]["name"].as_str(),
                Some("AX" | "system_info" | "screenshot" | "mouse" | "keyboard" | "sequence" | "dom")
            ) => {}
        "tools/call" => return error(-32602, "Unknown Skydive tool"),
        _ => return error(-32601, "Unsupported method"),
    }

    // The shared queue takes the request and the sending end (tx) of its reply channel.
    // This handler waits on the receiving end (rx). A full queue fails immediately.
    let (tx, rx) = oneshot::channel();
    if s.tx.try_send((q.clone(), tx)).is_err() {
        return error(-32000, "Desktop busy or stopped");
    }

    match rx.await {
        Ok(r) => Json(r).into_response(),
        Err(_) => error(
            -32001,
            "Connection closed. Verify desktop state before retrying.",
        ),
    }
}

// HCU reads one JSON object per line from standard input. Flush the newline
// before waiting for a response or both sides can end up waiting for each other.
async fn send(w: &mut (impl AsyncWrite + Unpin), q: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(q)?;
    line.push(b'\n');
    w.write_all(&line).await?;
    w.flush().await?;
    Ok(())
}

// AX schemas can repeat observe in multiple mode branches.
fn text_only_ax(schema: &mut Value) {
    match schema {
        Value::Array(items) => items.iter_mut().for_each(text_only_ax),
        Value::Object(fields) => {
            if let Some(observe) = fields.get_mut("observe").and_then(Value::as_object_mut) {
                if let Some(values) = observe.get_mut("enum").and_then(Value::as_array_mut) {
                    values.retain(|v| v != "full" && v != "screenshot");
                }
                observe.insert(
                    "description".into(),
                    json!("Text evidence only. Use screenshot for one monitor."),
                );
            }
            fields.values_mut().for_each(text_only_ax);
        }
        _ => {}
    }
}

async fn exchange(
    r: &mut (impl AsyncBufRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    q: &Value,
) -> Result<Value> {
    send(w, q).await?;
    loop {
        let mut line = String::new();
        ensure!(r.read_line(&mut line).await? > 0, "HCU disconnected");
        let mut response: Value = serde_json::from_str(&line)?;
        // HCU can send notifications while we wait. Only the matching request ID
        // tells us which message answers the current call.
        if response.get("id").is_none() && response["method"].is_string() {
            continue;
        }
        ensure!(
            response["id"] == q["id"]
                && response["jsonrpc"] == "2.0"
                && (response.get("result").is_some() || response.get("error").is_some()),
            "Unexpected HCU reply"
        );
        if q["method"] == "tools/list" && response.get("result").is_some() {
            let tools = response["result"]["tools"]
                .as_array_mut()
                .context("Missing tools")?;
            // Keep discovery consistent with the tool names accepted by handle.
            tools.retain(|v| v["name"] == "AX");
            ensure!(tools.len() == 1, "HCU must expose AX");
            if let Some(schema) = tools[0].get_mut("inputSchema") {
                text_only_ax(schema);
            }
            tools.extend(gui::tools());
            tools.push(dom::tool());
        }
        return Ok(response);
    }
}

async fn handshake(
    r: &mut (impl AsyncBufRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    let init=exchange(r,w,&json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"windows-skydive","version":env!("CARGO_PKG_VERSION")}}})).await?;
    ensure!(
        init["result"]["protocolVersion"].is_string(),
        "HCU initialization failed"
    );

    send(
        w,
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await?;

    let tools = exchange(
        r,
        w,
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
    )
    .await?;
    ensure!(tools.get("result").is_some(), "HCU tool discovery failed");
    Ok(())
}
// Use the same socket as other HCU clients on this desktop. A different path
// could start a second daemon with its own input lock.
fn daemon_socket(custom: Option<&str>, temp: PathBuf) -> PathBuf {
    if let Some(path) = custom.map(str::trim).filter(|s| !s.is_empty()) {
        return path.into();
    }

    let suffix = Path::new("hcu--1").join("desktop-default.sock");
    let path = temp.join(&suffix);

    // Match HCU's short path fallback for Windows Unix sockets.
    if path.to_string_lossy().len() >= 108 {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = temp.as_os_str().encode_wide().chain([0]).collect();
        let mut buf = [0u16; 260];
        let n = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(
                wide.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
            )
        } as usize;
        if n > 0 && n < buf.len() {
            let short = String::from_utf16_lossy(&buf[..n]);
            if short.len() < temp.to_string_lossy().len() {
                return PathBuf::from(short).join(suffix);
            }
        }
    }
    path
}

pub mod network;

pub async fn run(network: String, ready: impl FnOnce(String, String)) -> Result<()> {
    let dir = std::env::current_exe()?.parent().unwrap().join("bin");
    run_with_runtime(dir, network, ready).await
}

pub async fn run_with_runtime(
    dir: PathBuf,
    network: String,
    ready: impl FnOnce(String, String),
) -> Result<()> {
    serve_desktop(
        dir,
        PORT,
        network,
        ready,
        |_, _, _, _| {},
        indicators::ToastSettings::default,
    )
    .await
}

// Stop, Escape or child exit can cancel exchange after Windows received input.
// In that case there is no reply to confirm the outcome.
struct PendingCall<F: FnOnce(Option<&Value>, Option<dom::BrowserRead>)>(Option<F>);

impl<F: FnOnce(Option<&Value>, Option<dom::BrowserRead>)> Drop for PendingCall<F> {
    fn drop(&mut self) {
        if let Some(finish) = self.0.take() {
            finish(None, None)
        }
    }
}

pub async fn serve_desktop(
    dir: PathBuf,
    port: u16,
    network: String,
    ready: impl FnOnce(String, String),
    record: impl Fn(&Value, Option<&Value>, Duration, Option<dom::BrowserRead>),
    toast_settings: impl Fn() -> indicators::ToastSettings,
) -> Result<()> {
    for file in [
        "computer-use.exe",
        "computer-use-windows-provider.exe",
        "computer-use-input-ack.dll",
    ] {
        ensure!(
            dir.join(file).is_file(),
            "Missing {} in {}",
            file,
            dir.display()
        );
    }

    let ip = network::address(&network)?;
    let advertised = if ip.is_unspecified() {
        std::net::Ipv4Addr::LOCALHOST
    } else {
        ip
    };
    let host = format!("{advertised}:{port}");
    // Tailscale Serve terminates HTTPS on 443 and forwards the bare
    // MagicDNS name as Host to the loopback listener, so accept both.
    let magic_dns_hosts: Vec<_> = network::magic_dns_names(ip)
        .await
        .into_iter()
        .flat_map(|name| [format!("{name}:{port}"), name])
        .collect();
    let endpoint_host = magic_dns_hosts.first().unwrap_or(&host);
    let accepted_hosts = if ip.is_unspecified() {
        format!("TCP destination IP:{port}")
    } else {
        std::iter::once(&host)
            .chain(&magic_dns_hosts)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    };
    let listener = TcpListener::bind((ip, port)).await.with_context(|| {
        if network.starts_with("custom:") {
            format!("Custom address {ip}:{port} unavailable. Check the local address and port.")
        } else {
            format!("Port {port} unavailable. Check for an existing server")
        }
    })?;

    // With --attach, HCU joins the desktop daemon or starts it if missing.
    // Bare "mcp" can still read windows but refuses input when a daemon is listening.
    let mut child = Command::new(dir.join("computer-use.exe"))
        .args(["mcp", "--attach"])
        .arg(daemon_socket(
            std::env::var("HCU_SOCKET").ok().as_deref(),
            std::env::temp_dir(),
        ))
        .current_dir(&dir)
        .creation_flags(HIDDEN)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut r = BufReader::new(child.stdout.take().unwrap());
    let mut w = child.stdin.take().unwrap();

    // Read diagnostics in parallel so a full error pipe cannot stall the handshake.
    // Only startup failures show the last nonempty line in the tray or CLI.
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let diagnostics = tokio::spawn(async move {
        let mut message = String::new();
        while let Ok(Some(line)) = stderr.next_line().await {
            if !line.trim().is_empty() {
                message = line.chars().take(512).collect();
            }
        }
        message
    });

    if let Err(error) = timeout(Duration::from_secs(20), handshake(&mut r, &mut w))
        .await
        .context("HCU startup timed out")
        .and_then(|result| result)
    {
        let _ = child.start_kill();
        let detail = timeout(Duration::from_millis(500), diagnostics)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        return Err(error.context(format!("HCU daemon attachment failed. {detail}")));
    }

    let auth = credentials(&config_dir()?, endpoint_host)?;
    let endpoint = format!("http://{endpoint_host}/mcp");
    let (tx, mut rx) = mpsc::channel::<Call>(1);
    let app = router(Bridge {
        host,
        magic_dns_hosts,
        auth,
        tx,
    });
    let mut renderer = indicators::Session::start().context("Cannot launch activity indicators")?;
    ready(endpoint, accepted_hosts);

    // One loop owns both pipes. Finish each call before sending another so a click
    // or keystroke cannot overtake the observation that preceded it.
    let mut browser = dom::listen().ok();
    let desktop = async {
        let mut frame = None;
        loop {
            let Some((q, reply)) = (tokio::select! {
                request = rx.recv() => request,
                _ = async { browser.as_mut().unwrap().wait().await }, if browser.is_some() => continue,
            }) else {
                break;
            };
            // Skip abandoned requests before sending them. Once sent, an action may
            // have reached Windows even if the HTTP client disconnects.
            if reply.is_closed() {
                continue;
            }
            let start = std::time::Instant::now();
            let showing =
                q["method"] == "tools/call" && renderer.begin(&q["params"], toast_settings());
            let mut pending = PendingCall((q["method"] == "tools/call").then_some(
                |response: Option<&Value>, read| {
                    record(&q["params"], response, start.elapsed(), read)
                },
            ));
            let mut read = None;
            let r = if q["method"] == "tools/call" && q["params"]["name"] == "dom" {
                let (response, details) = dom::call(&q, browser.as_mut()).await;
                read = details;
                Ok(response)
            } else if q["method"] == "tools/call" && q["params"]["name"] != "AX" {
                Ok(gui::call(&q, &mut frame).await)
            } else {
                let mut q = q.clone();
                if q["method"] == "tools/call" {
                    // Only native GUI may supply screenshots. AX stays text-only.
                    let observe = &q["params"]["arguments"]["observe"];
                    if observe == "full" || observe == "screenshot" {
                        q["params"]["arguments"]["observe"] = json!("tree");
                    }
                }
                timeout(Duration::from_secs(105), exchange(&mut r, &mut w, &q))
                    .await
                    .context("HCU timeout. Check desktop before retrying")
                    .and_then(|result| result)
                    .map(|mut response| {
                        if let Some(blocks) = response
                            .pointer_mut("/result/content")
                            .and_then(Value::as_array_mut)
                        {
                            blocks.retain(|b| b["type"] != "image");
                        }
                        response
                    })
            };
            if showing {
                let clicked = q["params"]["name"] == "mouse"
                    && matches!(
                        q["params"]["arguments"]["action"].as_str(),
                        Some("click" | "double_click")
                    )
                    && r.as_ref().is_ok_and(|response| {
                        response["result"].is_object() && response["result"]["isError"] != true
                    });
                renderer.end(clicked);
            }
            if let Some(finish) = pending.0.take() {
                finish(r.as_ref().ok(), read);
            }
            let _ = reply.send(r?);
        }
        Ok(())
    };

    let escape = async {
        loop {
            sleep(Duration::from_millis(30)).await;
            // Read only the current down state. No keystrokes are recorded.
            if unsafe { GetAsyncKeyState(VK_ESCAPE as i32) } < 0 {
                break;
            }
        }
    };

    // The first branch to finish ends this server run. Leaving the function closes
    // the listener and stops the MCP child via kill_on_drop. HCU manages the shared daemon.
    tokio::select! {
    res=axum::serve(listener,app.into_make_service_with_connect_info::<Destination>())=>res.map_err(Into::into),
    res=desktop=>res,
    _=escape=>bail!("Stopped by Escape"),
    _=child.wait()=>bail!("HCU exited"),
    }
}

#[cfg(test)]
mod tests;
