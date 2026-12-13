//! Click-to-focus support: synthesize a left click at the current pointer
//! position before keystroke/paste output so dictated text lands in whatever
//! window and UI element the mouse is hovering over.

use crate::config::OutputDriver;
use crate::output::session::DisplaySession;

/// Mouse-click backends available on Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickBackend {
    /// `ydotool click 0xC0` via ydotoold (`/dev/uinput`). Works on Wayland and X11.
    Ydotool,
    /// `dotoolc` (when `dotoold` pipe is live) or `dotool` with `click left`.
    Dotool,
    /// `xdotool click 1`. Strictly gated to native X11 sessions.
    Xdotool,
}

impl ClickBackend {
    pub fn name(self) -> &'static str {
        match self {
            ClickBackend::Ydotool => "ydotool",
            ClickBackend::Dotool => "dotool",
            ClickBackend::Xdotool => "xdotool",
        }
    }
}

/// Resolve the ordered list of Linux click backends to try.
///
/// Defaults to `ydotool -> dotool`, adding `xdotool` only on native X11
/// sessions (never on Wayland/XWayland, where `xdotool` cannot focus native
/// Wayland surfaces). If `[output] driver_order` explicitly places `dotool`
/// before `ydotool`, that relative preference is honored.
pub fn resolve_linux_click_order(
    driver_order: Option<&[OutputDriver]>,
    session: DisplaySession,
) -> Vec<ClickBackend> {
    let dotool_before_ydotool = driver_order.is_some_and(|order| {
        let dotool_pos = order.iter().position(|d| *d == OutputDriver::Dotool);
        let ydotool_pos = order.iter().position(|d| *d == OutputDriver::Ydotool);
        match (dotool_pos, ydotool_pos) {
            (Some(d), Some(y)) => d < y,
            (Some(_), None) => true,
            _ => false,
        }
    });

    let mut order = if dotool_before_ydotool {
        vec![ClickBackend::Dotool, ClickBackend::Ydotool]
    } else {
        vec![ClickBackend::Ydotool, ClickBackend::Dotool]
    };

    if session == DisplaySession::X11 {
        order.push(ClickBackend::Xdotool);
    }

    order
}

/// Abstraction over synthesizing a left click at the current pointer position
/// so the output pipeline can be unit-tested without generating real input.
#[async_trait::async_trait]
pub trait ClickInvoker: Send + Sync {
    async fn left_click(&self, driver_order: Option<&[OutputDriver]>) -> Result<(), String>;

    /// Focus the window under the pointer without any pointer event, so the
    /// app keeps its own caret. Defaults to the host platform implementation.
    async fn activate_hovered(&self) -> Result<ActivateOutcome, String> {
        activate_window_under_pointer().await
    }
}

/// Result of activating the window under the pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivateOutcome {
    /// The hovered window is now active (or already was); names the backend.
    Activated(&'static str),
    /// This desktop offers no way to find or activate the hovered window.
    Unsupported(String),
}

/// Production click invoker backed by the host platform's input APIs/tools.
pub struct SystemClickInvoker;

#[async_trait::async_trait]
impl ClickInvoker for SystemClickInvoker {
    async fn left_click(&self, driver_order: Option<&[OutputDriver]>) -> Result<(), String> {
        left_click_at_cursor(driver_order).await
    }
}

/// Synthesize a left click at the current cursor position on the active OS.
pub async fn left_click_at_cursor(driver_order: Option<&[OutputDriver]>) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        click_linux(driver_order).await
    }
    #[cfg(target_os = "macos")]
    {
        let _ = driver_order;
        click_macos().await
    }
    #[cfg(windows)]
    {
        let _ = driver_order;
        click_windows().await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = driver_order;
        Err("click-to-focus is not supported on this platform".to_string())
    }
}

#[cfg(target_os = "linux")]
async fn click_linux(driver_order: Option<&[OutputDriver]>) -> Result<(), String> {
    let session = crate::output::session::detect();
    let backends = resolve_linux_click_order(driver_order, session);
    let mut errors = Vec::new();

    for backend in backends {
        let res = match backend {
            ClickBackend::Ydotool => click_ydotool().await,
            ClickBackend::Dotool => click_dotool().await,
            ClickBackend::Xdotool => click_xdotool().await,
        };
        match res {
            Ok(()) => {
                tracing::debug!("Click-to-focus sent via {}", backend.name());
                return Ok(());
            }
            Err(e) => {
                tracing::debug!(
                    "Click-to-focus via {} unavailable/failed: {}",
                    backend.name(),
                    e
                );
                errors.push(format!("{}: {}", backend.name(), e));
            }
        }
    }

    Err(format!(
        "no click backend succeeded ({})",
        errors.join("; ")
    ))
}

#[cfg(target_os = "linux")]
async fn click_ydotool() -> Result<(), String> {
    use std::process::Stdio;
    use tokio::process::Command;

    let Some(socket) = crate::output::find_ydotool_socket() else {
        return Err("ydotoold socket not found".to_string());
    };

    let output = Command::new("ydotool")
        .env("YDOTOOL_SOCKET", &socket)
        .args(["click", "0xC0"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("failed to spawn ydotool: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("ydotool exited with {}", output.status)
        } else {
            stderr
        })
    }
}

#[cfg(target_os = "linux")]
async fn click_dotool() -> Result<(), String> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    let pipe = crate::output::dotool::DotoolOutput::live_daemon_pipe_path();
    let (binary, mut cmd) = if let Some(ref pipe_path) = pipe {
        let mut c = Command::new("dotoolc");
        c.env("DOTOOL_PIPE", pipe_path);
        ("dotoolc", c)
    } else {
        ("dotool", Command::new("dotool"))
    };

    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn {binary}: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(b"click left\n")
            .await
            .map_err(|e| format!("failed to write to {binary}: {e}"))?;
        drop(stdin);
    }

    let output = child
        .wait_with_output()
        .await
        .map_err(|e| format!("{binary} wait failed: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("{binary} exited with {}", output.status)
        } else {
            stderr
        })
    }
}

#[cfg(target_os = "linux")]
async fn click_xdotool() -> Result<(), String> {
    use std::process::Stdio;
    use tokio::process::Command;

    let output = Command::new("xdotool")
        .args(["click", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("failed to spawn xdotool: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("xdotool exited with {}", output.status)
        } else {
            stderr
        })
    }
}

#[cfg(target_os = "macos")]
async fn click_macos() -> Result<(), String> {
    #[cfg(feature = "kernal-api")]
    {
        match kernal_api::desktop_input::click(kernal_api::desktop_input::MouseButton::Left).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                tracing::debug!("kernal-api click failed ({e:?}), falling back to native CGEvent");
            }
        }
    }

    tokio::task::spawn_blocking(click_macos_blocking)
        .await
        .map_err(|e| format!("macOS click task failed: {e}"))?
}

#[cfg(target_os = "macos")]
fn click_macos_blocking() -> Result<(), String> {
    use core_graphics::event::{CGEvent, CGEventTapLocation, CGEventType, CGMouseButton};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }
    if !unsafe { AXIsProcessTrusted() } {
        return Err(
            "Accessibility permission required (System Settings > Privacy & Security > Accessibility)"
                .to_string(),
        );
    }

    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| "failed to create CGEventSource".to_string())?;
    let current = CGEvent::new(source.clone())
        .map_err(|_| "failed to query current cursor location".to_string())?;
    let loc = current.location();

    let down = CGEvent::new_mouse_event(
        source.clone(),
        CGEventType::LeftMouseDown,
        loc,
        CGMouseButton::Left,
    )
    .map_err(|_| "failed to create LeftMouseDown event".to_string())?;
    let up = CGEvent::new_mouse_event(source, CGEventType::LeftMouseUp, loc, CGMouseButton::Left)
        .map_err(|_| "failed to create LeftMouseUp event".to_string())?;

    down.post(CGEventTapLocation::HID);
    up.post(CGEventTapLocation::HID);
    Ok(())
}

#[cfg(windows)]
async fn click_windows() -> Result<(), String> {
    #[cfg(feature = "kernal-api")]
    {
        match kernal_api::desktop_input::click(kernal_api::desktop_input::MouseButton::Left).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                tracing::debug!("kernal-api click failed ({e:?}), falling back to Win32 SendInput");
            }
        }
    }

    tokio::task::spawn_blocking(click_windows_blocking)
        .await
        .map_err(|e| format!("Windows click task failed: {e}"))?
}

#[cfg(windows)]
fn click_windows_blocking() -> Result<(), String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEINPUT,
    };

    let mouse_event = |flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inputs = [
        mouse_event(MOUSEEVENTF_LEFTDOWN),
        mouse_event(MOUSEEVENTF_LEFTUP),
    ];
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err("SendInput mouse click was blocked (UIPI: is the hovered app elevated?)".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_order_prefers_ydotool_before_dotool_on_wayland() {
        assert_eq!(
            resolve_linux_click_order(None, DisplaySession::Wayland),
            vec![ClickBackend::Ydotool, ClickBackend::Dotool]
        );
    }

    #[test]
    fn default_order_adds_xdotool_only_on_x11() {
        assert_eq!(
            resolve_linux_click_order(None, DisplaySession::X11),
            vec![
                ClickBackend::Ydotool,
                ClickBackend::Dotool,
                ClickBackend::Xdotool
            ]
        );
    }

    #[test]
    fn honors_dotool_ahead_of_ydotool_in_driver_order() {
        assert_eq!(
            resolve_linux_click_order(
                Some(&[
                    OutputDriver::Wtype,
                    OutputDriver::Dotool,
                    OutputDriver::Ydotool
                ]),
                DisplaySession::Wayland
            ),
            vec![ClickBackend::Dotool, ClickBackend::Ydotool]
        );
        assert_eq!(
            resolve_linux_click_order(
                Some(&[OutputDriver::Dotool, OutputDriver::Clipboard]),
                DisplaySession::X11
            ),
            vec![
                ClickBackend::Dotool,
                ClickBackend::Ydotool,
                ClickBackend::Xdotool
            ]
        );
    }

    #[test]
    fn keeps_ydotool_first_when_ydotool_precedes_dotool() {
        assert_eq!(
            resolve_linux_click_order(
                Some(&[OutputDriver::Ydotool, OutputDriver::Dotool]),
                DisplaySession::Wayland
            ),
            vec![ClickBackend::Ydotool, ClickBackend::Dotool]
        );
    }
}

// ---------------------------------------------------------------------------
// Activate-under-pointer (no click, caret untouched)
// ---------------------------------------------------------------------------

/// Activate the window under the pointer on the active OS without clicking.
pub async fn activate_window_under_pointer() -> Result<ActivateOutcome, String> {
    #[cfg(target_os = "linux")]
    {
        activate_linux().await
    }
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(activate_windows_blocking)
            .await
            .map_err(|e| format!("activation task failed: {e}"))?
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Ok(ActivateOutcome::Unsupported(
            "window activation is not implemented on this platform; set click_to_focus_method = \"click\"".to_string(),
        ))
    }
}

#[cfg(target_os = "linux")]
async fn activate_linux() -> Result<ActivateOutcome, String> {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        return activate_hyprland().await;
    }
    match activate_kwin().await {
        Ok(()) => return Ok(ActivateOutcome::Activated("kwin")),
        Err(KwinError::Absent(why)) => tracing::debug!("KWin activation unavailable: {why}"),
        Err(KwinError::Failed(why)) => return Err(format!("kwin: {why}")),
    }
    if crate::output::session::detect() == DisplaySession::X11 {
        return activate_xdotool().await;
    }
    Ok(ActivateOutcome::Unsupported(
        "compositor exposes no window-under-pointer activation (supported: KWin, Hyprland, X11)"
            .to_string(),
    ))
}

/// KWin script: activate the topmost window under the pointer, if any and not
/// already active. Runs inside the compositor, so no pointer event is sent.
pub const KWIN_ACTIVATE_SCRIPT: &str = r#"
var hits = workspace.windowAt(workspace.cursorPos, 1);
if (hits.length > 0) {
    var w = hits[0];
    if (workspace.activeWindow !== w && w.wantsInput !== false) {
        workspace.activeWindow = w;
    }
}
"#;

#[cfg(target_os = "linux")]
enum KwinError {
    /// KWin is not on the session bus (not a Plasma session).
    Absent(String),
    /// KWin is present but the script could not be run.
    Failed(String),
}

#[cfg(target_os = "linux")]
async fn activate_kwin() -> Result<(), KwinError> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);

    let conn = zbus::Connection::session()
        .await
        .map_err(|e| KwinError::Absent(format!("no session bus: {e}")))?;
    let dbus = zbus::fdo::DBusProxy::new(&conn)
        .await
        .map_err(|e| KwinError::Absent(e.to_string()))?;
    let name = zbus::names::BusName::try_from("org.kde.KWin")
        .map_err(|e| KwinError::Absent(e.to_string()))?;
    if !dbus.name_has_owner(name).await.unwrap_or(false) {
        return Err(KwinError::Absent(
            "org.kde.KWin not on the session bus".to_string(),
        ));
    }

    let plugin = format!(
        "voxtype-focus-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let path = dir.join(format!("{plugin}.js"));
    std::fs::write(&path, KWIN_ACTIVATE_SCRIPT)
        .map_err(|e| KwinError::Failed(format!("write {}: {e}", path.display())))?;

    let result = run_kwin_script(&conn, &path, &plugin).await;
    let _ = std::fs::remove_file(&path);
    result.map_err(KwinError::Failed)
}

#[cfg(target_os = "linux")]
async fn run_kwin_script(
    conn: &zbus::Connection,
    path: &std::path::Path,
    plugin: &str,
) -> Result<(), String> {
    let scripting = zbus::Proxy::new(conn, "org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting")
        .await
        .map_err(|e| e.to_string())?;
    let id: i32 = scripting
        .call("loadScript", &(path.to_string_lossy().as_ref(), plugin))
        .await
        .map_err(|e| format!("loadScript: {e}"))?;
    if id < 0 {
        return Err(format!("loadScript returned {id}"));
    }
    let script_path = format!("/Scripting/Script{id}");
    let run = async {
        let script = zbus::Proxy::new(
            conn,
            "org.kde.KWin",
            script_path.as_str(),
            "org.kde.kwin.Script",
        )
        .await
        .map_err(|e| e.to_string())?;
        script
            .call::<_, _, ()>("run", &())
            .await
            .map_err(|e| format!("run: {e}"))
    }
    .await;
    let _: Result<bool, _> = scripting.call("unloadScript", &(plugin,)).await;
    run
}

/// One mapped Hyprland client, as reported by `hyprctl clients -j`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct HyprClient {
    pub address: String,
    pub at: [i64; 2],
    pub size: [i64; 2],
    pub workspace: HyprWorkspaceRef,
    #[serde(default = "default_true_bool")]
    pub mapped: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub floating: bool,
    #[serde(rename = "focusHistoryID", default)]
    pub focus_history_id: i64,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct HyprWorkspaceRef {
    pub id: i64,
}

fn default_true_bool() -> bool {
    true
}

/// Pick the Hyprland client under `(x, y)` among those on `visible`
/// workspaces: floating windows sit above tiled ones, and within a layer the
/// most recently focused wins.
pub fn hyprland_window_at(
    clients: &[HyprClient],
    visible: &[i64],
    x: i64,
    y: i64,
) -> Option<String> {
    clients
        .iter()
        .filter(|c| c.mapped && !c.hidden && visible.contains(&c.workspace.id))
        .filter(|c| {
            x >= c.at[0] && x < c.at[0] + c.size[0] && y >= c.at[1] && y < c.at[1] + c.size[1]
        })
        .min_by_key(|c| (!c.floating, c.focus_history_id))
        .map(|c| c.address.clone())
}

#[cfg(target_os = "linux")]
async fn hyprctl_json(args: &[&str]) -> Result<serde_json::Value, String> {
    let out = tokio::process::Command::new("hyprctl")
        .arg("-j")
        .args(args)
        .output()
        .await
        .map_err(|e| format!("failed to spawn hyprctl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "hyprctl {} exited with {}",
            args.join(" "),
            out.status
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("hyprctl {}: {e}", args.join(" ")))
}

#[cfg(target_os = "linux")]
async fn activate_hyprland() -> Result<ActivateOutcome, String> {
    let pos = hyprctl_json(&["cursorpos"]).await?;
    let (x, y) = (
        pos["x"].as_f64().ok_or("cursorpos: missing x")? as i64,
        pos["y"].as_f64().ok_or("cursorpos: missing y")? as i64,
    );
    let monitors = hyprctl_json(&["monitors"]).await?;
    let mut visible = Vec::new();
    for m in monitors.as_array().into_iter().flatten() {
        for key in ["activeWorkspace", "specialWorkspace"] {
            if let Some(id) = m[key]["id"].as_i64() {
                if id != 0 {
                    visible.push(id);
                }
            }
        }
    }
    let clients: Vec<HyprClient> = serde_json::from_value(hyprctl_json(&["clients"]).await?)
        .map_err(|e| format!("hyprctl clients: {e}"))?;
    let Some(address) = hyprland_window_at(&clients, &visible, x, y) else {
        return Ok(ActivateOutcome::Activated(
            "hyprland (no window under pointer)",
        ));
    };
    let out = tokio::process::Command::new("hyprctl")
        .args(["dispatch", "focuswindow", &format!("address:{address}")])
        .output()
        .await
        .map_err(|e| format!("failed to spawn hyprctl: {e}"))?;
    if out.status.success() {
        Ok(ActivateOutcome::Activated("hyprland"))
    } else {
        Err(format!(
            "hyprctl dispatch focuswindow exited with {}",
            out.status
        ))
    }
}

/// Parse the `WINDOW=` line of `xdotool getmouselocation --shell`.
pub fn parse_xdotool_window(shell: &str) -> Option<u64> {
    shell
        .lines()
        .find_map(|l| l.strip_prefix("WINDOW="))
        .and_then(|v| v.trim().parse().ok())
        .filter(|id| *id != 0)
}

#[cfg(target_os = "linux")]
async fn activate_xdotool() -> Result<ActivateOutcome, String> {
    let out = tokio::process::Command::new("xdotool")
        .args(["getmouselocation", "--shell"])
        .output()
        .await
        .map_err(|e| format!("failed to spawn xdotool: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "xdotool getmouselocation exited with {}",
            out.status
        ));
    }
    let Some(window) = parse_xdotool_window(&String::from_utf8_lossy(&out.stdout)) else {
        return Ok(ActivateOutcome::Activated(
            "xdotool (no window under pointer)",
        ));
    };
    let out = tokio::process::Command::new("xdotool")
        .args(["windowactivate", "--sync", &window.to_string()])
        .output()
        .await
        .map_err(|e| format!("failed to spawn xdotool: {e}"))?;
    if out.status.success() {
        Ok(ActivateOutcome::Activated("xdotool"))
    } else {
        Err(format!("xdotool windowactivate exited with {}", out.status))
    }
}

#[cfg(windows)]
fn activate_windows_blocking() -> Result<ActivateOutcome, String> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetCursorPos, GetForegroundWindow, SetForegroundWindow, WindowFromPoint,
        GA_ROOT,
    };
    // SAFETY: plain Win32 calls with a stack POINT; handles are only compared
    // and passed back to the same API.
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut pt) == 0 {
            return Err("GetCursorPos failed".to_string());
        }
        let hit = WindowFromPoint(pt);
        if hit.is_null() {
            return Ok(ActivateOutcome::Activated(
                "win32 (no window under pointer)",
            ));
        }
        let root = GetAncestor(hit, GA_ROOT);
        let target = if root.is_null() { hit } else { root };
        if GetForegroundWindow() == target {
            return Ok(ActivateOutcome::Activated("win32"));
        }
        if SetForegroundWindow(target) == 0 {
            return Err("SetForegroundWindow was refused".to_string());
        }
    }
    Ok(ActivateOutcome::Activated("win32"))
}
