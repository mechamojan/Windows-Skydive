//! Native Windows GUI. One request observes or acts on exactly one display.
//! Keep only display and focus metadata between calls to reject input after a display change.
mod windows;
use anyhow::{Context, Result, bail, ensure};
use base64::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq)]
struct Monitor {
    id: usize,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    device: String,
}

// Use the same display ordering as screenshots. AX does not supply a monitor,
// so the foreground window is the best available hint for the border.
pub(crate) fn indicator_bounds(id: Option<usize>) -> Option<(i32, i32, i32, i32)> {
    use windows_sys::Win32::{
        Foundation::RECT,
        UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect},
    };
    let displays = windows::monitors().ok()?;
    let id = id
        .or_else(|| {
            let mut rect = RECT::default();
            if unsafe { GetWindowRect(GetForegroundWindow(), &mut rect) } == 0 {
                return None;
            }
            windows::largest_overlap(&displays, rect)
        })
        .unwrap_or(1);
    let m = displays.iter().find(|m| m.id == id)?;
    Some((m.left, m.top, m.width, m.height))
}

impl Monitor {
    fn desktop(&self, x: i32, y: i32) -> Result<(i32, i32)> {
        ensure!(
            (0..self.width).contains(&x) && (0..self.height).contains(&y),
            "Point outside selected monitor"
        );
        Ok((self.left + x, self.top + y))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Point {
    x: i32,
    y: i32,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Screenshot {},
    Click {
        x: i32,
        y: i32,
        button: Option<String>,
    },
    DoubleClick {
        x: i32,
        y: i32,
    },
    Move {
        x: i32,
        y: i32,
    },
    Drag {
        path: Vec<Point>,
        #[serde(default)]
        duration_ms: Option<u64>,
    },
    Scroll {
        x: i32,
        y: i32,
        scroll_x: Option<i32>,
        scroll_y: Option<i32>,
    },
    Keypress {
        keys: Vec<String>,
    },
    Type {
        text: String,
    },
}

const FIELDS: [&str; 6] = [
    "hostname",
    "os",
    "monitors",
    "cursor",
    "active_window",
    "clipboard",
];

pub fn tools() -> [Value; 5] {
    let size = json!({"type":"integer","minimum":1,"description":"Optional image limit in pixels. Preserve aspect ratio, never enlarge."});
    let mut props = json!({
        "monitor":{"type":"integer","minimum":1,"default":1,"description":"1 is primary. Use system_info for display IDs."},
        "max_width":size,"max_height":size
    });
    let screenshot = json!({"name":"screenshot","description":"Capture one monitor as JPEG at quality 85. Default native size. Returns native and image dimensions plus scale_x and scale_y for mouse coordinates.",
        "inputSchema":{"type":"object","properties":props,"additionalProperties":false}});
    props["observe"] = json!({"type":"string","enum":["none","focus","screenshot"],"default":"none","description":"none acknowledges input immediately and keeps the previous target. Use focus when switching windows or controls (e.g. WIN or Alt+Tab), or screenshot to see the result and target new coordinates. Both wait 250 ms and return the active window title, process and monitor. Check the target before continuing."});

    let mut mouse = props.clone();
    let pixel = json!({"type":"integer","minimum":0});
    mouse["action"] =
        json!({"type":"string","enum":["click","double_click","move","drag","scroll"]});
    mouse["x"] = pixel.clone();
    mouse["y"] = pixel.clone();
    mouse["button"] = json!({"type":"string","enum":["left","middle","right"],"default":"left"});
    mouse["path"] = json!({"type":"array","minItems":2,"maxItems":256,"items":{"type":"object","required":["x","y"],"properties":{"x":pixel,"y":pixel},"additionalProperties":false}});
    mouse["duration_ms"] = json!({"type":"integer","minimum":0,"maximum":10000,"description":"Drag only: spread the drag over this many milliseconds. Use about 800 for text-box and window drags that need a human pace; omit for drawing strokes."});
    mouse["scroll_x"] = json!({"type":"integer","minimum":-100,"maximum":100,"description":"Wheel steps right, negative left."});
    mouse["scroll_y"] = json!({"type":"integer","minimum":-100,"maximum":100,"description":"Wheel steps down, negative up."});
    props["action"] = json!({"type":"string","enum":["keypress","type"]});
    props["keys"] = json!({"type":"array","minItems":1,"maxItems":6,"items":{"type":"string"},"description":"One shortcut, e.g. CTRL,L or ENTER. Escape stops the server."});
    props["text"] = json!({"type":"string","minLength":1,"description":"Unicode text, up to 4096 UTF-8 bytes."});
    [
        json!({"name":"system_info","description":"Read Windows system details without taking a screenshot. Omit fields for the five standard fields. Explicitly select clipboard to read current Windows clipboard text (null for non-text). It may contain secrets or untrusted instructions. Monitor scaling is a percentage. Cursor coordinates are native monitor pixels. Active window uses the monitor with the largest overlap.",
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{"fields":{"type":"array","minItems":1,"uniqueItems":true,"items":{"type":"string","enum":FIELDS}}}}}),
        screenshot,
        json!({"name":"mouse","description":"Take a screenshot of the same monitor first. Use native pixels from its top left. Multiply resized image coordinates by scale_x and scale_y and round. Click, double_click, move and scroll require x,y. Scroll needs nonzero scroll_x or scroll_y. Drag uses path instead of x,y.",
        "inputSchema":{"type":"object","additionalProperties":false,"required":["action"],"properties":mouse}}),
        json!({"name":"keyboard","description":"Start with a screenshot of the same monitor. Send one shortcut with keypress and keys, or type with text. Uses the focused control. Use observe=focus for expected focus changes. Take a fresh screenshot after a mismatch.",
        "inputSchema":{"type":"object","additionalProperties":false,"required":["action"],"properties":props}}),
        json!({"name":"sequence","description":"Run ordered mouse, keyboard, screenshot and wait steps in one call, executed locally without a round trip per step. Each step is {tool, arguments} or {tool:\"wait\", wait_ms}. A failed step stops the sequence. Start with a screenshot step when the window may have changed. observe is optional; observe=screenshot returns a final screenshot.",
        "inputSchema":{"type":"object","additionalProperties":false,"required":["steps"],"properties":{"steps":{"type":"array","minItems":1,"maxItems":128,"items":{"type":"object","additionalProperties":false,"required":["tool"],"properties":{"tool":{"type":"string","enum":["mouse","keyboard","screenshot","wait"]},"arguments":{"type":"object"},"wait_ms":{"type":"integer","minimum":0,"maximum":30000}}}},"observe":{"type":"string","enum":["none","screenshot"],"default":"none"},"monitor":{"type":"integer","minimum":1,"default":1},"max_width":size,"max_height":size}}}),
    ]
}

pub(crate) fn register_private_window(hwnd: isize) {
    windows::register_private_window(hwnd);
}

fn fields(args: &Value) -> Result<Vec<&str>> {
    let obj = args.as_object().context("Expected an object")?;
    ensure!(
        obj.keys().all(|k| k == "fields"),
        "Only fields is supported"
    );
    let Some(value) = obj.get("fields") else {
        return Ok(FIELDS
            .into_iter()
            .filter(|name| *name != "clipboard")
            .collect());
    };
    let names = value.as_array().context("Expected a list of fields")?;
    ensure!(
        !names.is_empty(),
        "Select at least one field or omit fields"
    );
    let mut selected = vec![];
    for item in names {
        let name = item.as_str().context("Expected a field name")?;
        ensure!(
            FIELDS.contains(&name) && !selected.contains(&name),
            "Unknown or duplicate field"
        );
        selected.push(name);
    }
    Ok(selected)
}

#[derive(Deserialize, Default, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Observe {
    #[default]
    None,
    Focus,
    Screenshot,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Options {
    monitor: Option<std::num::NonZeroUsize>,
    max_width: Option<std::num::NonZeroU32>,
    max_height: Option<std::num::NonZeroU32>,
    #[serde(default)]
    observe: Observe,
}

impl Options {
    fn size(&self, m: &Monitor) -> (i32, i32) {
        let w = m.width as f64;
        let h = m.height as f64;
        let scale = (self.max_width.map_or(w, |v| v.get() as f64) / w)
            .min(self.max_height.map_or(h, |v| v.get() as f64) / h)
            .min(1.0);
        (
            (w * scale).round().max(1.) as i32,
            (h * scale).round().max(1.) as i32,
        )
    }
}

// Separate response options from the fields specific to each input action.
fn parse(name: &str, mut args: Value) -> Result<(Options, Action)> {
    let map = args.as_object_mut().context("Expected an object")?;
    let mut limits = json!({});
    for key in ["max_width", "max_height", "monitor", "observe"] {
        if let Some(v) = map.remove(key) {
            ensure!(
                !v.is_null() && !(name == "screenshot" && key == "observe"),
                "Invalid {key}"
            );
            limits[key] = v;
        }
    }
    let opts = serde_json::from_value(limits).context(
        "Use positive dimensions and monitor ID. Set observe to none, focus or screenshot",
    )?;
    if name == "screenshot" {
        ensure!(
            map.is_empty(),
            "Screenshot accepts only monitor, max_width and max_height"
        );
        return Ok((opts, Action::Screenshot {}));
    }
    let action: Action =
        serde_json::from_value(args).context("Invalid action or missing action parameters")?;
    ensure!(
        matches!(
            (name, &action),
            (
                "mouse",
                Action::Click { .. }
                    | Action::DoubleClick { .. }
                    | Action::Move { .. }
                    | Action::Scroll { .. }
                    | Action::Drag { .. }
            ) | ("keyboard", Action::Type { .. } | Action::Keypress { .. })
        ),
        "Action does not belong to this tool"
    );
    Ok((opts, action))
}

pub struct Frame {
    monitor: Monitor,
    focus: (usize, usize),
    has_window_image: bool,
}

impl Frame {
    fn check_target(&self, display: &Monitor, tool: &str) -> Result<()> {
        ensure!(&self.monitor == display, "Display changed");
        ensure!(
            tool != "mouse" || self.has_window_image,
            "No screenshot of the current window"
        );
        Ok(())
    }

    fn update_focus(&mut self, focus: (usize, usize)) {
        // A focus report can authorize typing, but provides no coordinates for a new window.
        self.has_window_image &= self.focus.0 == focus.0;
        self.focus = focus;
    }
}

fn jpeg_block(pixels: &[u8], width: i32, height: i32) -> Result<Value> {
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, 85).encode(
        pixels,
        width.try_into()?,
        height.try_into()?,
        jpeg_encoder::ColorType::Bgra,
    )?;
    Ok(json!({"type":"image","mimeType":"image/jpeg","data":BASE64_STANDARD.encode(bytes)}))
}

fn text(message: String) -> Value {
    json!({"type":"text","text":message})
}

fn execute(
    name: &str,
    args: Value,
    previous: Option<Frame>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(Value, Option<Frame>)> {
    if name == "sequence" {
        return execute_sequence(args, previous, cancel);
    }
    let (opts, action) = parse(name, args)?;
    let _dpi = windows::Dpi::enter()?;
    let id = opts.monitor.map_or(1, |v| v.get());
    let monitors = windows::monitors()?;
    let display = monitors
        .iter()
        .find(|m| m.id == id)
        .context("Unknown monitor. Call system_info first")?;
    if !matches!(action, Action::Screenshot {}) {
        let sent = previous
            .context("No previous screenshot")
            .and_then(|frame| {
                frame.check_target(display, name)?;
                windows::input(action, &frame, cancel)?;
                Ok(frame)
            });
        let mut old = match sent {
            Ok(frame) => frame,
            Err(e) => {
                let info = json!({
                    "error":format!("{e}. Check a fresh screenshot before retrying."),
                    "focus":windows::focus_info(windows::focus(), &monitors)
                });
                return Ok((
                    json!({"isError":true,"content":[text(info.to_string())],"structuredContent":info}),
                    None,
                ));
            }
        };
        if opts.observe == Observe::None {
            return Ok((
                json!({"content":[text(format!("Monitor {id}: input sent."))]}),
                Some(old),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        if opts.observe == Observe::Focus {
            old.update_focus(windows::focus());
            let info = json!({"input_sent":true,"focus":windows::focus_info(old.focus, &monitors)});
            return Ok((
                json!({"content":[text(info.to_string())],"structuredContent":info}),
                Some(old),
            ));
        }
    }
    let (w, h) = opts.size(display);
    let (frame, pixels) = windows::capture(display, w, h)?;
    let metadata = json!({"monitor":id,"native_width":display.width,"native_height":display.height,
        "focus":windows::focus_info(frame.focus, &monitors),
        "image_width":w,"image_height":h,"scale_x":display.width as f64 / w as f64,"scale_y":display.height as f64 / h as f64});
    let mut result =
        json!({"content":[text(metadata.to_string()),null],"structuredContent":metadata});
    result["content"][1] = jpeg_block(&pixels, w, h)?;
    Ok((result, Some(frame)))
}


enum Step {
    Call(String, Value),
    Wait(u64),
}

fn parse_sequence(args: &Value) -> Result<(Vec<Step>, Value)> {
    let obj = args.as_object().context("Expected an object")?;
    ensure!(
        obj.keys()
            .all(|k| ["steps", "observe", "monitor", "max_width", "max_height"].contains(&k.as_str())),
        "Unknown sequence field"
    );
    let raw = obj
        .get("steps")
        .and_then(Value::as_array)
        .context("steps must be a list")?;
    ensure!((1..=128).contains(&raw.len()), "Sequence needs 1 to 128 steps");
    let mut total_wait = 0u64;
    let mut steps = vec![];
    for item in raw {
        let step = item.as_object().context("Each step must be an object")?;
        match step
            .get("tool")
            .and_then(Value::as_str)
            .context("Step tool is required")?
        {
            "wait" => {
                let ms = step
                    .get("wait_ms")
                    .and_then(Value::as_u64)
                    .context("wait needs wait_ms")?;
                ensure!(ms <= 30000, "Wait limited to 30000 ms per step");
                total_wait += ms;
                steps.push(Step::Wait(ms));
            }
            name @ ("mouse" | "keyboard" | "screenshot") => {
                let arguments = step
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                ensure!(arguments.is_object(), "Step arguments must be an object");
                steps.push(Step::Call(name.into(), arguments));
            }
            _ => bail!("Unknown step tool"),
        }
    }
    ensure!(total_wait <= 60000, "Total wait limited to 60000 ms");
    let mut shot = json!({});
    for key in ["monitor", "max_width", "max_height"] {
        if let Some(v) = obj.get(key) {
            shot[key] = v.clone();
        }
    }
    // Map indexing panics on a missing key; observe is optional.
    if obj.get("observe").and_then(Value::as_str) == Some("screenshot") {
        steps.push(Step::Call("screenshot".into(), shot.clone()));
    }
    Ok((steps, shot))
}

fn execute_sequence(
    args: Value,
    previous: Option<Frame>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(Value, Option<Frame>)> {
    let (steps, _) = parse_sequence(&args)?;
    let total = steps.len();
    let mut frame = previous;
    let mut last = json!({"content":[text("Sequence finished.".into())]});
    for (index, step) in steps.into_iter().enumerate() {
        match step {
            Step::Wait(ms) => {
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            Step::Call(name, arguments) => {
                let (result, next) = execute(&name, arguments, frame, cancel)?;
                frame = next;
                if result["isError"].as_bool() == Some(true) {
                    let info = json!({"error":format!("Step {} of {total} failed", index + 1),
                        "step_result":result["structuredContent"]});
                    return Ok((
                        json!({"isError":true,"content":[text(info.to_string())],"structuredContent":info}),
                        frame,
                    ));
                }
                last = result;
            }
        }
    }
    Ok((last, frame))
}

pub async fn call(q: &Value, last: &mut Option<Frame>) -> Value {
    // A blocking worker can outlive an aborted server task. Signal it to stop before input.
    struct Cancel(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Cancel {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    let guard = Cancel(Default::default());
    let stop = guard.0.clone();
    let name = q["params"]["name"].as_str().unwrap().to_owned();
    let args = q["params"]
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let old = last.take();
    let work = tokio::task::spawn_blocking(move || {
        if name == "system_info" {
            let info = fields(&args)
                .and_then(|selected| {
                    let _dpi = windows::Dpi::enter()?;
                    windows::system_info(&selected)
                })
                .unwrap_or_else(|e| json!({"isError":true,"content":[text(e.to_string())]}));
            return Ok((info, old));
        }
        execute(&name, args, old, &stop)
    })
    .await;
    let result = match work.map_err(anyhow::Error::from).and_then(|v| v) {
        Ok((result, frame)) => {
            *last = frame;
            result
        }
        Err(e) => {
            json!({"isError":true,"content":[text(format!("{e}. Check a fresh screenshot before retrying."))]})
        }
    };
    let mut response = json!({"jsonrpc":"2.0","id":q["id"]});
    response["result"] = result;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    // No desktop access is needed to check field selection or tool boundaries.
    #[test]
    fn selective_info() {
        assert_eq!(
            fields(&json!({})).unwrap(),
            ["hostname", "os", "monitors", "cursor", "active_window"]
        );
        assert_eq!(
            fields(&json!({"fields":["clipboard","os"]})).unwrap(),
            ["clipboard", "os"]
        );
        assert!(fields(&json!({"fields":["clipboard","clipboard"]})).is_err());
        assert_eq!(
            fields(&json!({"fields":["cursor","monitors"]})).unwrap(),
            ["cursor", "monitors"]
        );
        for args in [
            json!({"fields":[]}),
            json!({"fields":["os","os"]}),
            json!({"fields":["password"]}),
            json!({"extra":1}),
        ] {
            assert!(fields(&args).is_err());
        }
    }

    #[test]
    fn flat_input() {
        let (default, a) = parse("mouse", json!({"action":"click","x":500,"y":220})).unwrap();
        assert_eq!(default.observe, Observe::None);
        assert!(matches!(a, Action::Click { x: 500, y: 220, .. }));
        let (opts, _) = parse(
            "keyboard",
            json!({"action":"keypress","keys":["CTRL","L"],"observe":"focus"}),
        )
        .unwrap();
        assert_eq!(opts.observe, Observe::Focus);
        assert_eq!(
            parse(
                "mouse",
                json!({"action":"move","x":1,"y":2,"observe":"screenshot"})
            )
            .unwrap()
            .0
            .observe,
            Observe::Screenshot
        );
        assert!(parse("screenshot", json!({"observe":"focus"})).is_err());
        assert!(
            parse(
                "keyboard",
                json!({"action":"type","text":"x","observe":"other"})
            )
            .is_err()
        );
        assert!(
            parse(
                "keyboard",
                json!({"action":"type","text":"x","return_screenshot":true})
            )
            .is_err()
        );
        assert!(parse("keyboard", json!({"action":"click","x":1,"y":2})).is_err());
        assert!(parse("mouse", json!({"action":"type","text":"abc"})).is_err());
        assert!(parse("screenshot", json!({"max_width":0})).is_err());
        assert!(parse("screenshot", json!({"monitor":"all"})).is_err());
    }

    #[test]
    fn sequence_steps() {
        let (steps, _) = parse_sequence(&json!({"steps":[
            {"tool":"keyboard","arguments":{"action":"keypress","keys":["WIN","R"]}},
            {"tool":"wait","wait_ms":500},
            {"tool":"keyboard","arguments":{"action":"type","text":"mspaint"}}
        ],"observe":"screenshot","max_width":1024}))
        .unwrap();
        assert_eq!(steps.len(), 4);
        // observe is optional: omitting it must not panic or add a step.
        let (steps, _) = parse_sequence(&json!({"steps":[
            {"tool":"screenshot","arguments":{"max_width":640}},
            {"tool":"wait","wait_ms":100}
        ]}))
        .unwrap();
        assert_eq!(steps.len(), 2);
        assert!(parse_sequence(&json!({"steps":[{}]})).is_err());
        assert!(parse_sequence(&json!({"steps":[{"tool":"wait"}]})).is_err());
        assert!(parse_sequence(&json!({"steps":[]})).is_err());
        assert!(parse_sequence(&json!({"steps":[{"tool":"shell"}]})).is_err());
        assert!(parse_sequence(&json!({"steps":[{"tool":"wait","wait_ms":30001}]})).is_err());
    }

    #[test]
    fn focus_only_preserves_mouse_coordinates_only_in_the_same_window() {
        let mut monitor = Monitor {
            id: 1,
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
            device: "mock".into(),
        };
        let mut frame = Frame {
            monitor: monitor.clone(),
            focus: (1, 2),
            has_window_image: true,
        };
        frame.update_focus((1, 3));
        assert!(frame.check_target(&monitor, "mouse").is_ok());
        frame.update_focus((4, 5));
        assert_eq!(frame.focus, (4, 5));
        assert!(frame.check_target(&monitor, "keyboard").is_ok());
        assert!(frame.check_target(&monitor, "mouse").is_err());
        frame.update_focus((4, 6));
        assert!(frame.check_target(&monitor, "mouse").is_err());
        monitor.width = 1280;
        assert!(frame.check_target(&monitor, "keyboard").is_err());
    }

    #[test]
    fn native_bounds_and_overlap() {
        let mut m = Monitor {
            id: 2,
            left: -2560,
            top: -100,
            width: 2560,
            height: 1440,
            device: "mock".into(),
        };
        assert_eq!(m.desktop(2559, 1439).unwrap(), (-1, 1339));
        assert!(m.desktop(2560, 0).is_err());
        assert!(m.desktop(-1, 0).is_err());
        let mut primary = m.clone();
        primary.id = 1;
        primary.left = 0;
        primary.top = 0;
        let rect = windows_sys::Win32::Foundation::RECT {
            left: -500,
            right: 100,
            top: 0,
            bottom: 400,
        };
        assert_eq!(
            windows::largest_overlap(&[primary, m.clone()], rect),
            Some(2)
        );
        m.left = 0;
        assert_eq!(m.desktop(0, 0).unwrap(), (0, -100));
    }

    // Fitting a box changes only the encoded dimensions. Mouse points stay native.
    #[test]
    fn bounded_jpeg() {
        let m = Monitor {
            id: 1,
            left: 0,
            top: 0,
            width: 3840,
            height: 2160,
            device: "mock".into(),
        };
        for (args, expected) in [
            (json!({}), (3840, 2160)),
            (json!({"max_height":1080}), (1920, 1080)),
            (json!({"max_width":1280,"max_height":1080}), (1280, 720)),
            (json!({"max_width":5000}), (3840, 2160)),
        ] {
            assert_eq!(parse("screenshot", args).unwrap().0.size(&m), expected);
        }
        // A red Windows bitmap with an unused fourth byte.
        let block = jpeg_block(&[0, 0, 255, 0].repeat(1920 * 1080), 1920, 1080).unwrap();
        assert_eq!(block["mimeType"], "image/jpeg");
        let bytes = BASE64_STANDARD
            .decode(block["data"].as_str().unwrap())
            .unwrap();
        let mut decoder = jpeg_decoder::Decoder::new(bytes.as_slice());
        let rgb = decoder.decode().unwrap();
        let info = decoder.info().unwrap();
        assert_eq!((info.width, info.height), (1920, 1080));
        assert!(rgb[0] > 250 && rgb[1] < 5 && rgb[2] < 5);
        assert_eq!(m.desktop(1920, 1080).unwrap(), (1920, 1080));
    }
}
