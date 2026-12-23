use super::*;
use std::{mem::size_of, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

// Restore the worker thread's DPI mode before it returns to the pool.
pub(super) struct Dpi(DPI_AWARENESS_CONTEXT);
impl Dpi {
    pub fn enter() -> Result<Self> {
        let prev =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        ensure!(!prev.is_null(), "Cannot enable physical pixel coordinates");
        Ok(Self(prev))
    }
}
impl Drop for Dpi {
    fn drop(&mut self) {
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

pub(super) fn monitors() -> Result<Vec<Monitor>> {
    unsafe extern "system" fn add(handle: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> i32 {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(handle, &mut info.monitorInfo) } == 0 {
            return 0;
        }
        let r = info.monitorInfo.rcMonitor;
        // EnumDisplayMonitors calls this synchronously while the vector is alive.
        let list = unsafe { &mut *(data as *mut Vec<Monitor>) };
        list.push(Monitor {
            id: 0,
            left: r.left,
            top: r.top,
            width: r.right - r.left,
            height: r.bottom - r.top,
            device: String::from_utf16_lossy(&info.szDevice),
        });
        1
    }
    let mut list: Vec<Monitor> = vec![];
    ensure!(
        unsafe {
            EnumDisplayMonitors(
                null_mut(),
                null_mut(),
                Some(add),
                &mut list as *mut _ as isize,
            )
        } != 0
            && !list.is_empty(),
        "Cannot enumerate monitors"
    );
    list.sort_by_key(|m| (m.left != 0 || m.top != 0, m.left, m.top));
    for (i, m) in list.iter_mut().enumerate() {
        m.id = i + 1;
    }
    Ok(list)
}

pub(super) fn focus() -> (usize, usize) {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(0, &mut info) } == 0 {
        return (0, 0);
    }
    (info.hwndActive as usize, info.hwndFocus as usize)
}

pub(super) fn focus_info(target: (usize, usize), displays: &[Monitor]) -> Value {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    let hwnd = target.0 as HWND;
    let mut rect = RECT::default();
    if hwnd.is_null() || unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return Value::Null;
    }
    let mut title = [0u16; 1024];
    let n = unsafe { GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32) };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    let mut process = None;
    if !handle.is_null() {
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut len) };
        unsafe { CloseHandle(handle) };
        if ok != 0 {
            let path = String::from_utf16_lossy(&path[..len as usize]);
            process = path.rsplit('\\').next().map(str::to_owned);
        }
    }
    json!({"title":String::from_utf16_lossy(&title[..n as usize]),"process":process,
           "monitor":largest_overlap(displays, rect)})
}

pub(super) fn capture(m: &Monitor, width: i32, height: i32) -> Result<(Frame, Vec<u8>)> {
    ensure!(monitors()?.contains(m), "Display layout changed");
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    let before = focus();
    // Copy only this monitor's rectangle. A negative bitmap height keeps row 0 at the top.
    let mut info = BITMAPINFO::default();
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: -height,
        biPlanes: 1,
        biBitCount: 32,
        ..Default::default()
    };
    unsafe {
        let screen = GetDC(null_mut());
        ensure!(!screen.is_null(), "Desktop unavailable");
        let dc = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let old = SelectObject(dc, bitmap);
        let copied = !dc.is_null()
            && !bitmap.is_null()
            && !old.is_null()
            && if (width, height) == (m.width, m.height) {
                BitBlt(
                    dc,
                    0,
                    0,
                    width,
                    height,
                    screen,
                    m.left,
                    m.top,
                    SRCCOPY | CAPTUREBLT,
                ) != 0
            } else {
                // Downsample at capture time so JPEG encoding only processes the requested size.
                SetStretchBltMode(dc, HALFTONE) != 0
                    && SetBrushOrgEx(dc, 0, 0, null_mut()) != 0
                    && StretchBlt(
                        dc,
                        0,
                        0,
                        width,
                        height,
                        screen,
                        m.left,
                        m.top,
                        m.width,
                        m.height,
                        SRCCOPY | CAPTUREBLT,
                    ) != 0
            };
        SelectObject(dc, old);
        let read = copied
            && GetDIBits(
                dc,
                bitmap,
                0,
                height as u32,
                pixels.as_mut_ptr().cast(),
                &mut info,
                DIB_RGB_COLORS,
            ) == height;
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(null_mut(), screen);
        ensure!(read, "Windows screen capture failed");
    }
    ensure!(
        monitors()?.contains(m),
        "Display layout changed during capture"
    );
    Ok((
        Frame {
            monitor: m.clone(),
            has_window_image: true,
            focus: if before == focus() { before } else { (0, 0) },
        },
        pixels,
    ))
}

fn mouse(flags: u32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                mouseData: data as u32,
                ..Default::default()
            },
        },
    }
}

fn key(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn send(events: &[INPUT]) -> Result<()> {
    ensure!(
        !events.is_empty()
            && unsafe {
                SendInput(
                    events.len() as u32,
                    events.as_ptr(),
                    size_of::<INPUT>() as i32,
                )
            } == events.len() as u32,
        "Windows did not accept all input"
    );
    Ok(())
}

fn shortcut(names: Vec<String>) -> Result<Vec<INPUT>> {
    ensure!((1..=6).contains(&names.len()), "Expected one shortcut");
    let mut codes = Vec::new();
    for name in names {
        let name = name.to_ascii_uppercase();
        let code = match name.as_str() {
            "CTRL" | "CONTROL" => VK_CONTROL,
            "SHIFT" => VK_SHIFT,
            "ALT" => VK_MENU,
            "WIN" => VK_LWIN,
            "ENTER" => VK_RETURN,
            "TAB" => VK_TAB,
            "SPACE" => VK_SPACE,
            "BACKSPACE" => VK_BACK,
            "DELETE" => VK_DELETE,
            "LEFT" => VK_LEFT,
            "RIGHT" => VK_RIGHT,
            "UP" => VK_UP,
            "DOWN" => VK_DOWN,
            "HOME" => VK_HOME,
            "END" => VK_END,
            "PAGEUP" => VK_PRIOR,
            "PAGEDOWN" => VK_NEXT,
            "ESC" | "ESCAPE" => bail!("Escape is reserved for stopping Skydive"),
            _ if name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric() => {
                name.as_bytes()[0] as u16
            }
            _ => {
                VK_F1
                    + name
                        .strip_prefix('F')
                        .and_then(|s| s.parse::<u16>().ok())
                        .filter(|n| (1..=24).contains(n))
                        .ok_or_else(|| anyhow::anyhow!("Unsupported key"))?
                    - 1
            }
        };
        codes.push(code);
    }
    Ok(codes
        .iter()
        .map(|&c| key(c, 0, 0))
        .chain(codes.iter().rev().map(|&c| key(c, 0, KEYEVENTF_KEYUP)))
        .collect())
}

// Windows private to Jan: the avatar and its chat balloon. They are
// excluded from capture by the desktop app, and synthetic input passes
// through them here, so what the agent sees is what its click hits.
static PRIVATE_WINDOWS: std::sync::OnceLock<std::sync::Mutex<Vec<isize>>> =
    std::sync::OnceLock::new();

pub(super) fn register_private_window(hwnd: isize) {
    if hwnd != 0 {
        PRIVATE_WINDOWS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .push(hwnd);
    }
}

fn private_at((x, y): (i32, i32)) -> bool {
    let Some(windows) = PRIVATE_WINDOWS.get() else {
        return false;
    };
    let hit = unsafe { WindowFromPoint(POINT { x, y }) };
    if hit.is_null() {
        return false;
    }
    let root = unsafe { GetAncestor(hit, GA_ROOT) } as isize;
    windows.lock().unwrap().contains(&root)
}

fn private_foreground() -> bool {
    let Some(windows) = PRIVATE_WINDOWS.get() else {
        return false;
    };
    let root = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) } as isize;
    windows.lock().unwrap().contains(&root)
}

// Synthetic input must pass through the avatar and chat balloon to
// whatever is behind them, exactly as the capture-excluded screenshot
// shows. Jan still sees and clicks them normally: the click-through
// style is set only for the duration of one synthetic input call and
// restored right after, even on error.
struct ClickThrough(Vec<(HWND, isize)>);

impl ClickThrough {
    fn enable() -> Self {
        let mut saved = vec![];
        if let Some(windows) = PRIVATE_WINDOWS.get() {
            for &raw in windows.lock().unwrap().iter() {
                let hwnd = raw as HWND;
                let old = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
                let through = old | WS_EX_LAYERED as isize | WS_EX_TRANSPARENT as isize;
                if unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, through) } != 0
                    || old == through
                {
                    saved.push((hwnd, old));
                }
            }
        }
        Self(saved)
    }
}

impl Drop for ClickThrough {
    fn drop(&mut self) {
        for (hwnd, old) in self.0.drain(..) {
            unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, old) };
        }
    }
}

// A real absolute move through the input queue, so hover and drag state
// update in the target app. SetCursorPos alone teleports the cursor and
// some apps never see the movement.
fn move_absolute((x, y): (i32, i32)) -> Result<()> {
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let mut event = mouse(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        0,
    );
    event.Anonymous.mi.dx = ((x - vx) as i64 * 65535 / (vw - 1).max(1) as i64) as i32;
    event.Anonymous.mi.dy = ((y - vy) as i64 * 65535 / (vh - 1).max(1) as i64) as i32;
    send(&[event])
}

fn position((x, y): (i32, i32)) -> Result<()> {
    move_absolute((x, y))?;
    let mut actual = POINT::default();
    ensure!(
        unsafe { SetCursorPos(x, y) != 0 && GetCursorPos(&mut actual) != 0 }
            && actual.x == x
            && actual.y == y,
        "Pointer did not reach the target"
    );
    Ok(())
}

pub(super) fn input(a: Action, f: &Frame, cancel: &std::sync::atomic::AtomicBool) -> Result<()> {
    let m = &f.monitor;
    let check = || -> Result<()> {
        ensure!(
            !cancel.load(std::sync::atomic::Ordering::Acquire)
                && unsafe { GetAsyncKeyState(VK_ESCAPE as i32) } >= 0,
            "Stopped by Escape"
        );
        ensure!(monitors()?.contains(m), "Display layout changed");
        Ok(())
    };
    check()?;
    // A new foreground window can cover the intended target. Animations within
    // the same window should not prevent clicks.
    ensure!(
        f.focus.0 != 0 && focus().0 == f.focus.0,
        "Foreground window changed"
    );
    // Typing must never land in Jan's chat balloon.
    if matches!(a, Action::Keypress { .. } | Action::Type { .. }) {
        ensure!(
            !private_foreground(),
            "The private chat window has focus; click the target window first"
        );
    }
    let touches_private = match &a {
        Action::Click { x, y, .. }
        | Action::DoubleClick { x, y }
        | Action::Move { x, y }
        | Action::Scroll { x, y, .. } => private_at(m.desktop(*x, *y)?),
        Action::Drag { path, .. } => path
            .iter()
            .any(|p| m.desktop(p.x, p.y).is_ok_and(private_at)),
        _ => false,
    };
    let _through = touches_private.then(ClickThrough::enable);
    let at = |x, y| position(m.desktop(x, y)?);
    let left = mouse(MOUSEEVENTF_LEFTDOWN, 0);
    let up = mouse(MOUSEEVENTF_LEFTUP, 0);
    match a {
        Action::Click { x, y, button } => {
            let (down, release) = match button.as_deref().unwrap_or("left") {
                "left" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                _ => bail!("Invalid mouse button"),
            };
            at(x, y)?;
            send(&[mouse(down, 0), mouse(release, 0)])
        }
        Action::DoubleClick { x, y } => {
            at(x, y)?;
            send(&[left, up, left, up])
        }
        Action::Move { x, y } => at(x, y),
        Action::Scroll {
            x,
            y,
            scroll_x,
            scroll_y,
        } => {
            let mut events = vec![];
            for (steps, flag, sign) in [
                (scroll_x, MOUSEEVENTF_HWHEEL, 1),
                (scroll_y, MOUSEEVENTF_WHEEL, -1),
            ] {
                if let Some(n) = steps.filter(|n| *n != 0) {
                    ensure!(n.unsigned_abs() <= 100, "Scroll limited to 100 steps");
                    events.push(mouse(flag, n * 120 * sign))
                }
            }
            ensure!(!events.is_empty(), "Provide scroll_x or scroll_y");
            at(x, y)?;
            send(&events)
        }
        Action::Drag { path, duration_ms } => {
            ensure!(
                (2..=256).contains(&path.len()),
                "Drag requires 2 to 256 points"
            );
            let points = path
                .iter()
                .map(|p| m.desktop(p.x, p.y))
                .collect::<Result<Vec<_>>>()?;
            position(points[0])?;
            send(&[left])?;
            // SendInput move events, interpolated by distance, so drawing
            // apps track the stroke. SetCursorPos alone drops segments.
            // duration_ms spreads the whole drag at a human pace for
            // text-box and window drags; drawing strokes stay fast.
            let segments: Vec<i32> = points
                .windows(2)
                .map(|pair| {
                    let dist = ((pair[1].0 - pair[0].0) as f64)
                        .hypot((pair[1].1 - pair[0].1) as f64);
                    ((dist / 4.0).ceil() as i32).clamp(1, 64)
                })
                .collect();
            let total_steps: i32 = segments.iter().sum();
            let sleep_ms = duration_ms
                .map(|d| (d / total_steps.max(1) as u64).max(1))
                .unwrap_or(2);
            // Release even when a display disconnects or the user interrupts a drag.
            let movement = points
                .windows(2)
                .zip(&segments)
                .try_for_each(|(pair, &steps)| -> Result<()> {
                let [(x, y), (end_x, end_y)] = [pair[0], pair[1]];
                for i in 1..=steps {
                    std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
                    ensure!(
                        !cancel.load(std::sync::atomic::Ordering::Acquire)
                            && unsafe { GetAsyncKeyState(VK_ESCAPE as i32) } >= 0,
                        "Stopped by Escape"
                    );
                    move_absolute((x + (end_x - x) * i / steps, y + (end_y - y) * i / steps))?;
                }
                Ok(())
            });
            let release = send(&[up]);
            movement.and(release)
        }
        Action::Keypress { .. } | Action::Type { .. } => {
            let events = match a {
                Action::Keypress { keys } => shortcut(keys)?,
                Action::Type { text } => {
                    ensure!(
                        !text.is_empty() && text.len() <= 4096,
                        "Type 1 to 4096 bytes per call"
                    );
                    text.encode_utf16()
                        .flat_map(|c| {
                            [
                                key(0, c, KEYEVENTF_UNICODE),
                                key(0, c, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
                            ]
                        })
                        .collect()
                }
                _ => unreachable!(),
            };
            let mut rect = RECT::default();
            ensure!(
                f.focus.0 != 0
                    && f.focus == focus()
                    && unsafe { GetWindowRect(f.focus.0 as HWND, &mut rect) } != 0
                    && rect.left < m.left + m.width
                    && rect.right > m.left
                    && rect.top < m.top + m.height
                    && rect.bottom > m.top,
                "Focused window changed or is on another monitor"
            );
            send(&events)
        }
        _ => unreachable!(),
    }
}

fn clipboard_string(units: &[u16]) -> Result<String> {
    let end = units
        .iter()
        .position(|&c| c == 0)
        .context("Clipboard text is too long or missing its terminator")?;
    Ok(String::from_utf16_lossy(&units[..end]))
}

fn clipboard_text() -> Result<Value> {
    use windows_sys::Win32::System::{DataExchange::*, Memory::*};
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        ensure!(
            OpenClipboard(null_mut()) != 0,
            "Windows clipboard is busy or unavailable"
        );
        let result = (|| {
            if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                return Ok(Value::Null);
            }
            let handle = GetClipboardData(CF_UNICODETEXT);
            ensure!(!handle.is_null(), "Cannot read clipboard text");
            // Windows owns the handle. Bound the scan and copy before unlocking it.
            let len = (GlobalSize(handle) / 2).min(65537);
            let data = GlobalLock(handle).cast::<u16>();
            ensure!(!data.is_null(), "Cannot lock clipboard text");
            let text = clipboard_string(std::slice::from_raw_parts(data, len));
            GlobalUnlock(handle);
            text.map(Value::String)
        })();
        CloseClipboard();
        result
    }
}

#[test]
fn clipboard_text_stops_at_terminator() {
    let units: Vec<_> = "Hello 🌍\r\nsecond\0unused".encode_utf16().collect();
    assert_eq!(clipboard_string(&units).unwrap(), "Hello 🌍\r\nsecond");
    assert_eq!(clipboard_string(&[0]).unwrap(), "");
    assert!(clipboard_string(&[65; 128]).is_err());
}

// Query the display layout only for fields that need monitor IDs.
pub(super) fn system_info(selected: &[&str]) -> Result<Value> {
    use windows_sys::{
        Wdk::System::SystemServices::RtlGetVersion,
        Win32::System::{SystemInformation::OSVERSIONINFOW, WindowsProgramming::GetComputerNameW},
    };
    let displays = if selected
        .iter()
        .any(|s| matches!(*s, "monitors" | "cursor" | "active_window"))
    {
        monitors()?
    } else {
        vec![]
    };
    let mut result = json!({});
    for &field in selected {
        result[field]=match field{
            "clipboard"=>clipboard_text()?,
            "hostname"=>{
                let mut buf=[0u16;256];
                let mut n=buf.len() as u32;
                ensure!(unsafe{GetComputerNameW(buf.as_mut_ptr(),&mut n)}!=0,"Cannot read hostname");
                json!(String::from_utf16_lossy(&buf[..n as usize]))
            }
            "os"=>{
                let mut v=OSVERSIONINFOW{dwOSVersionInfoSize:size_of::<OSVERSIONINFOW>() as u32,..Default::default()};
                ensure!(unsafe{RtlGetVersion(&mut v)}==0,"Cannot read Windows version");
                let version=if v.dwMajorVersion==10 && v.dwBuildNumber>=22000 {11}else{v.dwMajorVersion};
                json!(format!("Windows {version} (build {})",v.dwBuildNumber))
            }
            "monitors"=>Value::Array(displays.iter().map(|m|{
                let handle=unsafe{MonitorFromPoint(POINT{x:m.left,y:m.top},MONITOR_DEFAULTTONULL)};
                let (mut x,mut y)=(0,0);
                let hr=unsafe{GetDpiForMonitor(handle,MDT_EFFECTIVE_DPI,&mut x,&mut y)};
                let scaling=(hr==0).then(|| (x*100+48)/96);
                json!({"id":m.id,"primary":m.id==1,"width":m.width,"height":m.height,"scaling":scaling})
            }).collect()),
            "cursor"=>{
                let mut p=POINT::default();
                ensure!(unsafe{GetCursorPos(&mut p)}!=0,"Cannot read cursor");
                displays.iter().find_map(|m|{
                    let (x,y)=(p.x-m.left,p.y-m.top);
                    m.desktop(x,y).ok().map(|_|json!({"monitor":m.id,"x":x,"y":y}))
                }).unwrap_or(Value::Null)
            }
            "active_window"=>{
                let hwnd=unsafe{GetForegroundWindow()};
                let mut rect=RECT::default();
                if hwnd.is_null()||unsafe{GetWindowRect(hwnd,&mut rect)}==0{Value::Null}else{
                    let mut buf=[0u16;1024];
                    let n=unsafe{GetWindowTextW(hwnd,buf.as_mut_ptr(),buf.len() as i32)};
                    let id=largest_overlap(&displays,rect);
                    json!({"title":String::from_utf16_lossy(&buf[..n as usize]),"monitor":id})
                }
            }
            _=>unreachable!()
        };
    }
    Ok(json!({"content":[text(result.to_string())],"structuredContent":result}))
}

pub(super) fn largest_overlap(displays: &[Monitor], rect: RECT) -> Option<usize> {
    let mut best = None;
    let mut area = 0i64;
    for m in displays {
        let w = (rect.right.min(m.left + m.width) - rect.left.max(m.left)).max(0);
        let h = (rect.bottom.min(m.top + m.height) - rect.top.max(m.top)).max(0);
        let overlap = i64::from(w) * i64::from(h);
        if overlap > area {
            area = overlap;
            best = Some(m.id);
        }
    }
    best
}
