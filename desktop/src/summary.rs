use crate::activity::Log;
use serde_json::Value;
use std::time::Duration;
use windows_skydive::dom::BrowserRead;

fn point(a: &Value) -> Option<String> {
    Some(format!("({}, {})", a["x"].as_i64()?, a["y"].as_i64()?))
}

fn shortcut(a: &Value) -> String {
    let keys = a["keys"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut names = vec![];
    let mut modifier = false;
    for key in keys.iter().take(8) {
        let k = key.as_str().unwrap_or("").to_ascii_uppercase();
        match k.as_str() {
            "CTRL" | "CONTROL" | "ALT" | "WIN" | "META" | "CMD" => modifier = true,
            "SHIFT" | "ENTER" | "RETURN" | "TAB" | "SPACE" | "ESC" | "ESCAPE" | "DELETE"
            | "BACKSPACE" | "UP" | "DOWN" | "RIGHT" | "LEFT" | "HOME" | "END" | "PAGEUP"
            | "PAGEDOWN" => {}
            _ if k.starts_with('F') && k[1..].parse::<u8>().is_ok() => {}
            _ if modifier && k.len() == 1 => {}
            _ => return "Key press".into(),
        }
        names.push(k);
    }
    if names.is_empty() {
        return "Key press".into();
    }
    format!("Key press · {}", names.join("+"))
}

fn action(a: &Value) -> String {
    let pos = point(a).map(|p| format!(" · {p}")).unwrap_or_default();
    let mut label = match a["type"].as_str().unwrap_or_default() {
        "screenshot" => "Screenshot".into(),
        "monitors" => "List monitors".into(),
        "zoom" => match a["region"].as_array().map(Vec::as_slice) {
            Some([x, y, r, b]) if [x, y, r, b].iter().all(|v| v.is_i64()) => {
                format!("Zoom · ({x}, {y}) → ({r}, {b})")
            }
            _ => "Zoom into region".into(),
        },
        "click" => format!(
            "{} click{pos}",
            match a["button"].as_str() {
                Some("right") => "Right",
                Some("middle") => "Middle",
                Some("left") => "Left",
                _ if pos.is_empty() => return with_ref("Click".into(), a),
                _ => "Left",
            }
        ),
        "double_click" => format!("Double click{pos}"),
        "move" => format!("Move pointer{pos}"),
        "drag" => match a["path"]
            .as_array()
            .and_then(|p| point(p.first()?).zip(point(p.last()?)))
        {
            Some((start, end)) => format!("Drag · {start} → {end}"),
            None => "Drag".into(),
        },
        "scroll" => match a["direction"].as_str() {
            Some(dir @ ("up" | "down" | "left" | "right")) => format!("Scroll {dir}"),
            _ => format!(
                "Scroll · X {} · Y {}{pos}",
                a["scroll_x"].as_i64().unwrap_or_default(),
                a["scroll_y"].as_i64().unwrap_or_default()
            ),
        },
        "keys" | "keypress" | "key" => shortcut(a),
        "text" | "type" | "type_text" | "set_value" => "Enter text".into(),
        "invoke" => "Invoke control".into(),
        "focus" => "Focus".into(),
        "activate" => "Activate window".into(),
        "select" => "Select".into(),
        "close" => "Close window".into(),
        "wait" => "Wait".into(),
        "toggle" => "Toggle".into(),
        "expand" => "Expand".into(),
        "collapse" => "Collapse".into(),
        _ => "Desktop action".into(),
    };
    if let Some(pages) = a["pages"].as_u64() {
        label.push_str(&format!(" · {pages} pages"))
    }
    with_ref(label, a)
}

fn with_ref(mut label: String, a: &Value) -> String {
    for field in ["app", "window_ref", "root", "ref", "role", "name", "window"] {
        if let Some(s) = a[field].as_str().filter(|s| !s.is_empty()) {
            if matches!(field, "ref" | "window_ref" | "root")
                && !(s.starts_with(['r', 'w']) && s[1..].parse::<u64>().is_ok())
            {
                continue;
            }
            label.push_str(" · ");
            label.extend(s.chars().filter(|c| !c.is_control()).take(80));
        }
    }
    label
}

fn browser_title(args: &Value, read: Option<BrowserRead>) -> String {
    let (action, unit) = match args["properties"].as_array() {
        None => ("Read page structure", "element"),
        Some(fields) if fields.iter().any(|p| p == "href") => ("Get links", "link"),
        Some(fields) if fields.iter().any(|p| p == "currentSrc" || p == "src") => {
            if args["selector"].as_str().is_some_and(|s| {
                s.split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|tag| tag.eq_ignore_ascii_case("img"))
            }) {
                ("Get image URLs", "image URL")
            } else {
                ("Get source URLs", "source URL")
            }
        }
        Some(fields) if fields.iter().any(|p| p == "innerText") => {
            ("Read visible text", "text row")
        }
        Some(_) => ("Read element properties", "element"),
    };
    let Some(read) = read else {
        return action.into();
    };
    let site = read
        .domain
        .map(|host| format!("{host} · "))
        .unwrap_or_default();
    let total = read.matches;
    if read.partial {
        return format!("{site}{action} · Partial row");
    }
    let Some(n) = read.count else {
        let noun = if total == 1 { "match" } else { "matches" };
        return format!("{site}{action} · {total} {noun}");
    };
    if n == 1 && total == 1 && matches!(unit, "element" | "text row") {
        return format!("{site}{action}");
    }
    let count = if n == total {
        n.to_string()
    } else {
        format!("{n} of {total}")
    };
    let plural = if total == 1 { "" } else { "s" };
    if unit == "element" {
        return format!("{site}{action} · {count} element{plural}");
    }
    format!("{site}{count} {unit}{plural}")
}

fn describe(params: &Value, read: Option<BrowserRead>) -> (&'static str, String) {
    let args = &params["arguments"];
    let monitor = args["monitor"].as_u64().unwrap_or(1);
    match params["name"].as_str() {
        Some("dom") => return ("Browser", browser_title(args, read)),
        Some("system_info")
            if args["fields"]
                .as_array()
                .is_some_and(|fields| fields.iter().any(|field| field == "clipboard")) =>
        {
            return ("System", "Read clipboard text".into());
        }
        Some("system_info") => return ("System", "Read system info".into()),
        Some("screenshot") => return ("Capture", format!("Monitor {monitor} · Screenshot")),
        Some("sequence") => {
            // Expand every step so the log shows exactly what ran, in order.
            // Typed text stays private, only the action kind is recorded.
            let steps = args["steps"].as_array().map(Vec::as_slice).unwrap_or_default();
            let mut title = steps.iter().take(12).map(|step| {
                match step["tool"].as_str() {
                    Some("wait") => format!("Wait {}ms", step["wait_ms"].as_u64().unwrap_or(0)),
                    Some("screenshot") => "Screenshot".into(),
                    _ => {
                        let sa = &step["arguments"];
                        let mut a = serde_json::json!({"type":sa["action"]});
                        for key in ["x", "y", "button", "keys", "path", "scroll_x", "scroll_y"] {
                            if let Some(v) = sa.get(key) { a[key] = v.clone(); }
                        }
                        action(&a)
                    }
                }
            }).collect::<Vec<_>>().join(" → ");
            if steps.len() > 12 { title.push_str(&format!(" + {} more", steps.len() - 12)); }
            if title.is_empty() { title = "Sequence".into(); }
            return ("Input", format!("Monitor {monitor} · {title}"));
        }
        Some("mouse" | "keyboard") => {
            // Map only known action fields. Never copy arbitrary input text to history.
            let mut a = serde_json::json!({"type":args["action"]});
            for key in ["x", "y", "button", "keys", "path", "scroll_x", "scroll_y"] {
                if let Some(v) = args.get(key) {
                    a[key] = v.clone();
                }
            }
            return ("Input", format!("Monitor {monitor} · {}", action(&a)));
        }
        _ => {}
    }
    {
        match args["mode"].as_str() {
            Some("apps") => return ("AX", "List applications".into()),
            Some("observe") => return ("AX", with_ref("Observe window".into(), args)),
            Some("find") => {
                return (
                    "AX",
                    with_ref(with_ref("Find control".into(), &args["query"]), args),
                );
            }
            Some("act") => {}
            _ => return ("AX", "Accessibility request".into()),
        }
    }
    let actions = args["actions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut title = actions
        .iter()
        .take(6)
        .map(action)
        .collect::<Vec<_>>()
        .join(" → ");
    if actions.len() > 6 {
        title.push_str(&format!(" + {} more", actions.len() - 6))
    }
    if title.is_empty() {
        title = "Desktop request".into()
    }
    ("AX", with_ref(title, args))
}

pub fn record(
    log: &Log,
    params: &Value,
    reply: Option<&Value>,
    elapsed: Duration,
    read: Option<BrowserRead>,
) {
    let result = match reply {
        None => "Unknown",
        Some(r) if r.get("error").is_some() || r["result"]["isError"] == true => "Failed",
        Some(r) if r["result"].is_object() => "OK",
        _ => "Unknown",
    };
    let (kind, title) = describe(params, read);
    log.append(kind, &title, result, Some(elapsed.as_millis()));
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn browser_counts_and_partial_results() {
        let args = json!({"selector":"article img","properties":["currentSrc","alt"]});
        for (count, matches, partial, expected) in [
            (Some(20), 20, false, "20 image URLs"),
            (Some(1), 1, false, "1 image URL"),
            (Some(0), 0, false, "0 image URLs"),
            (Some(1), 2, true, "Get image URLs · Partial row"),
            (None, 7, false, "Get image URLs · 7 matches"),
        ] {
            let read = BrowserRead {
                domain: Some("example.org".into()),
                count,
                matches,
                partial,
            };
            assert_eq!(
                browser_title(&args, Some(read)),
                format!("example.org · {expected}")
            );
        }
    }

    #[test]
    fn native_tools_and_drag() {
        assert_eq!(
            describe(
                &json!({"name":"system_info","arguments":{"fields":["os","clipboard"]}}),
                None
            ),
            ("System", "Read clipboard text".into())
        );
        assert_eq!(
            describe(
                &json!({"name":"dom","arguments":{"selector":"#private"}}),
                None
            ),
            ("Browser", "Read page structure".into())
        );
        for (properties, title) in [
            (json!(["href", "innerText"]), "Get links"),
            (json!(["currentSrc", "alt"]), "Get image URLs"),
            (json!(["src"]), "Get image URLs"),
            (json!(["innerText"]), "Read visible text"),
            (json!(["role"]), "Read element properties"),
        ] {
            assert_eq!(
                describe(
                    &json!({"name":"dom","arguments":{"selector":"img","properties":properties}}),
                    None
                ),
                ("Browser", title.into())
            );
        }
        assert_eq!(
            describe(
                &json!({"name":"screenshot","arguments":{"monitor":2}}),
                None
            ),
            ("Capture", "Monitor 2 · Screenshot".into())
        );
        assert_eq!(
            describe(&json!({"name":"system_info"}), None),
            ("System", "Read system info".into())
        );
        assert_eq!(
            describe(
                &json!({"name":"mouse","arguments":{"action":"click","x":10,"y":20}}),
                None
            )
            .0,
            "Input"
        );
        assert_eq!(
            action(&json!({"type":"drag","path":[{"x":5,"y":6},{"x":21,"y":32}]})),
            "Drag · (5, 6) → (21, 32)"
        );
    }
    #[test]
    fn ax_and_private_input() {
        let args = json!({"name":"AX","arguments":{"mode":"act","actions":[{"type":"click","ref":"r12"},{"type":"type","text":"private"},{"type":"keypress","keys":["CTRL","T"]},{"type":"keypress","keys":["A"]}]}});
        assert_eq!(
            describe(&args, None),
            (
                "AX",
                "Click · r12 → Enter text → Key press · CTRL+T → Key press".into()
            )
        );
        assert_eq!(describe(&json!({"name":"AX","arguments":{"mode":"find","query":{"role":"button","name":"Save","value":"private"}}}), None).1,"Find control · button · Save");
    }
}
