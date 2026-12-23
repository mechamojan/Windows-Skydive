//! The same EXE runs a small indicator process while the server is listening.
//! Its input pipe closes on normal shutdown and if the server unexpectedly exits.
mod render;

use serde_json::Value;
use std::{
    io::{BufRead, Write},
    os::windows::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Corner {
    TopLeft,
    TopRight,
    #[default]
    BottomLeft,
    BottomRight,
}

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ToastSettings {
    pub toast_corner: Corner,
    pub toast_size: u16,
    pub toast_ms: u16,
}

impl Default for ToastSettings {
    fn default() -> Self {
        Self {
            toast_corner: Corner::default(),
            toast_size: 125,
            toast_ms: 2000,
        }
    }
}

impl ToastSettings {
    pub fn valid(&self) -> bool {
        matches!(self.toast_size, 100 | 125 | 150 | 175 | 200)
            && matches!(self.toast_ms, 1000 | 1500 | 2000 | 3000)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
enum Icon {
    Mouse,
    Keyboard,
    Typing,
    Capture,
    Accessibility,
}

pub use render::preview;

#[derive(serde::Serialize, serde::Deserialize)]
struct Notice {
    label: String,
    monitor: Option<usize>,
    point: Option<(i32, i32)>,
    settings: ToastSettings,
    icon: Icon,
}

// Never send request bodies, text, window titles or AX values to the renderer.
fn keys(a: &Value) -> String {
    let mut parts = vec![];
    let mut modified = false;
    for key in a["keys"].as_array().into_iter().flatten().take(6) {
        let k = key.as_str().unwrap_or("").to_ascii_uppercase();
        let name = match k.as_str() {
            "CTRL" | "CONTROL" => {
                modified = true;
                "Ctrl"
            }
            "ALT" => {
                modified = true;
                "Alt"
            }
            "WIN" | "META" => {
                modified = true;
                "Win"
            }
            "SHIFT" => "Shift",
            "ENTER" | "RETURN" => "Enter",
            "TAB" => "Tab",
            "SPACE" => "Space",
            "ESC" | "ESCAPE" => "Esc",
            "DELETE" => "Delete",
            "BACKSPACE" => "Backspace",
            "UP" => "Up",
            "DOWN" => "Down",
            "LEFT" => "Left",
            "RIGHT" => "Right",
            "HOME" => "Home",
            "END" => "End",
            "PAGEUP" => "Page Up",
            "PAGEDOWN" => "Page Down",
            _ if modified && k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => &k,
            _ if k.len() <= 3
                && k.strip_prefix('F')
                    .and_then(|s| s.parse::<u8>().ok())
                    .is_some_and(|n| (1..=24).contains(&n)) =>
            {
                &k
            }
            _ => return "Key press".into(),
        };
        parts.push(name.to_owned());
    }
    if parts.is_empty() {
        "Key press".into()
    } else {
        parts.join(" + ")
    }
}

fn notice(params: &Value, settings: ToastSettings) -> Option<Notice> {
    let tool = params["name"].as_str()?;
    let args = &params["arguments"];
    let mut action = args;
    let label = match tool {
        "screenshot" => "Screenshot",
        // A sequence runs many steps in one call. The frame must cover the
        // whole call so Jan always sees when Muse is acting on his PC.
        "sequence" => "Muse no PC",
        "mouse" | "keyboard" => "",
        "AX" => match args["mode"].as_str() {
            Some("apps") => "List apps",
            Some("observe") => "Observe",
            Some("find") => "Find control",
            Some("act") => {
                action = &args["actions"][0];
                ""
            }
            _ => "Accessibility",
        },
        _ => return None,
    };
    let kind = action[if tool == "AX" { "type" } else { "action" }]
        .as_str()
        .unwrap_or("");
    let label = if !label.is_empty() {
        label.into()
    } else {
        match kind {
            "keypress" | "key" | "keys" => keys(action),
            "type" | "type_text" | "set_value" | "text" => "Typing…".into(),
            "click" => match action["button"].as_str() {
                Some("right") => "Right click",
                Some("middle") => "Middle click",
                _ => "Left click",
            }
            .into(),
            "double_click" => "Double click".into(),
            "move" => "Move pointer".into(),
            "drag" => "Drag".into(),
            "scroll" => "Scroll".into(),
            "invoke" => "Invoke".into(),
            "focus" => "Focus".into(),
            "activate" => "Activate window".into(),
            "select" => "Select".into(),
            "toggle" => "Toggle".into(),
            "close" => "Close".into(),
            "wait" => "Wait".into(),
            _ => "Desktop action".into(),
        }
    };
    let point = if tool == "mouse" && matches!(kind, "click" | "double_click") {
        Some((
            action["x"].as_u64()?.try_into().ok()?,
            action["y"].as_u64()?.try_into().ok()?,
        ))
    } else {
        None
    };
    Some(Notice {
        label,
        point,
        monitor: (tool != "AX").then(|| args["monitor"].as_u64().unwrap_or(1) as usize),
        settings,
        icon: match kind {
            "keypress" | "key" | "keys" => Icon::Keyboard,
            "type" | "type_text" | "set_value" | "text" => Icon::Typing,
            "click" | "double_click" | "move" | "drag" | "scroll" => Icon::Mouse,
            _ if tool == "screenshot" => Icon::Capture,
            _ => Icon::Accessibility,
        },
    })
}

pub(crate) struct Session(Child);

impl Session {
    pub fn start() -> std::io::Result<Self> {
        let child = Command::new(std::env::current_exe()?)
            .arg("--skydive-indicators")
            .creation_flags(super::HIDDEN)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut session = Self(child);
        session.line("start")?;
        Ok(session)
    }

    fn line(&mut self, line: &str) -> std::io::Result<()> {
        writeln!(self.0.stdin.as_mut().unwrap(), "{line}")
    }

    pub fn begin(&mut self, params: &Value, settings: ToastSettings) -> bool {
        let Some(event) = notice(params, settings) else {
            return false;
        };
        self.line(&serde_json::to_string(&event).unwrap()).is_ok()
    }

    pub fn end(&mut self, clicked: bool) {
        let _ = self.line(if clicked { "clicked" } else { "end" });
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        // Let the renderer restore the user's arrow before a quick restart.
        for _ in 0..50 {
            if !matches!(self.0.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

// This branch runs before either the CLI server or the Tauri window is created.
pub fn renderer_mode() -> bool {
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("--skydive-indicators")) {
        return false;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    if rx.recv().as_deref() == Ok("start") {
        render::run(rx);
    }
    true
}

fn opacity(ended: Option<Instant>, now: Instant) -> f32 {
    ended.map_or(1., |end| {
        ((5.5 - now.saturating_duration_since(end).as_secs_f32()) * 2.).clamp(0., 1.)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Single letters and typed strings stay private, even for AX batches.
    #[test]
    fn toast_labels() {
        let label = |a| {
            notice(
                &json!({"name":"keyboard","arguments":a}),
                ToastSettings::default(),
            )
            .unwrap()
            .label
        };
        assert_eq!(label(json!({"action":"type","text":"secret"})), "Typing…");
        assert_eq!(
            label(json!({"action":"keypress","keys":["a"]})),
            "Key press"
        );
        assert_eq!(
            label(json!({"action":"keypress","keys":["SHIFT","1"]})),
            "Key press"
        );
        assert_eq!(
            label(json!({"action":"keypress","keys":["CTRL","L"]})),
            "Ctrl + L"
        );
        assert_eq!(
            label(json!({"action":"keypress","keys":["ENTER"]})),
            "Enter"
        );
        let ax=notice(&json!({"name":"AX","arguments":{"mode":"act","actions":[{"type":"type","text":"secret"}]}}),ToastSettings::default()).unwrap();
        assert_eq!(ax.icon, Icon::Typing);
        assert_eq!(ax.label, "Typing…");
        assert!(notice(&json!({"name":"system_info"}), ToastSettings::default()).is_none());
        let click=notice(&json!({"name":"mouse","arguments":{"action":"click","button":"right","x":70,"y":30,"monitor":2}}),ToastSettings::default()).unwrap();
        assert_eq!(click.icon, Icon::Mouse);
        assert_eq!(click.label, "Right click");
        assert_eq!(click.point, Some((70, 30)));
        assert_eq!(click.monitor, Some(2));
    }

    #[test]
    fn fade_only_after_completion() {
        let t = Instant::now();
        assert_eq!(opacity(None, t + Duration::from_secs(10)), 1.);
        for (ms, expected) in [(5000, 1.), (5250, 0.5), (5500, 0.)] {
            assert_eq!(opacity(Some(t), t + Duration::from_millis(ms)), expected);
        }
    }
}
