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
/// or activating/recalling windows so the output pipeline can be unit-tested
/// without generating real input.
#[async_trait::async_trait]
pub trait ClickInvoker: Send + Sync {
    async fn left_click(&self, driver_order: Option<&[OutputDriver]>) -> Result<(), String>;

    /// Focus the window under the pointer without any pointer event, so the
    /// app keeps its own caret. Defaults to the host platform implementation.
    async fn activate_hovered(&self) -> Result<ActivateOutcome, String> {
        activate_window_under_pointer().await
    }

    /// Capture a durable handle for the hovered window and activate it
    /// immediately (at selector/recording finish) so late transcripts can
    /// recall the exact same target without re-reading the mouse position.
    async fn capture_and_activate_hovered(&self) -> Result<CaptureOutcome, String> {
        capture_and_activate_window_under_pointer().await
    }

    /// Recall a previously captured window before inserting a (possibly late)
    /// transcript.
    async fn recall_target(&self, target: &FocusTarget) -> Result<RecallOutcome, String> {
        recall_captured_target(target).await
    }

    /// Wait (bounded by `timeout`) for the compositor to confirm that `target`
    /// is now the active window before running `focus_capture_command`.
    async fn confirm_target_active(
        &self,
        target: &FocusTarget,
        timeout: std::time::Duration,
    ) -> Result<ActivationConfirmOutcome, String> {
        confirm_captured_target_active(target, timeout).await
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

/// Durable handle to a window captured when selection finished, so a late
/// transcript can recall that exact window even after the pointer moves or
/// focus switches elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowHandle {
    /// KDE Plasma / KWin `Window.internalId` UUID string.
    Kwin { internal_id: String },
    /// Hyprland client address (e.g. `0x55...`).
    Hyprland { address: String },
    /// X11 window ID (`xdotool`).
    X11 { window_id: u64 },
    /// Win32 root `HWND` represented as a raw pointer integer.
    Windows { hwnd: usize },
}

/// Captured target window (plus optional sub-target such as a Kitty split pane
/// ID) locked when selection finishes.
#[derive(Debug, Clone, PartialEq)]
pub struct FocusTarget {
    pub handle: WindowHandle,
    /// Backend name for diagnostics (`kwin`, `hyprland`, `xdotool`, `win32`).
    pub backend: &'static str,
    /// Window PID if reported by the compositor.
    pub pid: Option<u32>,
    /// Compositor window class / app_id if reported (e.g. `kitty`).
    pub resource_class: Option<String>,
    /// Window title / caption if reported.
    pub title: Option<String>,
    /// Pointer position inside the window's client rectangle as `[0.0, 1.0]` fractions.
    pub rel_x: Option<f64>,
    pub rel_y: Option<f64>,
    /// True if the window was already active when captured (no focus settle needed).
    pub already_active: bool,
    /// Opaque sub-target ID returned by `focus_capture_command` (e.g. Kitty pane ID).
    pub subtarget: Option<String>,
}

impl FocusTarget {
    /// Stable string form of the underlying window handle for env vars / logs.
    pub fn id_string(&self) -> String {
        match &self.handle {
            WindowHandle::Kwin { internal_id } => internal_id.clone(),
            WindowHandle::Hyprland { address } => address.clone(),
            WindowHandle::X11 { window_id } => window_id.to_string(),
            WindowHandle::Windows { hwnd } => format!("0x{hwnd:x}"),
        }
    }
}

/// Result of capturing and immediately activating the hovered window.
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureOutcome {
    /// Captured a recallable handle and activated the window (if not already active).
    Captured(FocusTarget),
    /// No input-accepting window was under the pointer.
    NoWindow(&'static str),
    /// This desktop has no window-under-pointer capture/activation API.
    Unsupported(String),
}

/// Result of recalling a previously captured [`FocusTarget`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecallOutcome {
    /// Target window was activated (may have switched desktop / unminimized).
    Activated(&'static str),
    /// Target window was already active; no settle delay needed.
    AlreadyActive(&'static str),
    /// Target window was closed or no longer accepts input; abort keystroke output.
    TargetGone(String),
    /// This platform cannot recall the captured handle.
    Unsupported(String),
}

/// Result of waiting for a newly activated [`FocusTarget`] to become the
/// compositor's active window before running `focus_capture_command`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationConfirmOutcome {
    /// Compositor reported `active_id` (same format as
    /// [`FocusTarget::id_string`]) as the active window.
    Confirmed {
        backend: &'static str,
        active_id: String,
    },
    /// Activation was not confirmed within the bound (compositor remained on a
    /// different window or timed out).
    NotConfirmed(String),
    /// This backend / invoker cannot verify active-window settlement; callers
    /// fall back to `settle_delay`.
    Unsupported,
}

/// Focus state captured when selection finishes, carried alongside a pending
/// transcription or streaming session until insertion.
#[derive(Debug, Clone, PartialEq)]
pub enum CapturedFocus {
    /// A recallable target window (and optional subtarget) was captured.
    Target(FocusTarget),
    /// Focus capture failed — output must fail safe (abort keystrokes + rescue clipboard).
    Failed(String),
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

    let result = load_and_start_kwin_script(&conn, &path, &plugin).await;
    if let Ok(loaded) = &result {
        unload_kwin_script(&conn, loaded).await;
    }
    let _ = std::fs::remove_file(&path);
    result.map(|_| ()).map_err(KwinError::Failed)
}

#[cfg(target_os = "linux")]
async fn kwin_scripting(conn: &zbus::Connection) -> Result<zbus::Proxy<'static>, String> {
    zbus::Proxy::new(conn, "org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting")
        .await
        .map_err(|e| e.to_string())
}

/// A script [`load_and_start_kwin_script`] left loaded in KWin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedKwinScript {
    /// Plugin name our script is loaded under.
    pub plugin: String,
    /// Never-run placeholder loads that took ids KWin was reusing.
    pub fillers: Vec<String>,
}

impl LoadedKwinScript {
    /// Every plugin name to unload once the script is done.
    pub fn plugins(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.plugin.as_str()).chain(self.fillers.iter().map(String::as_str))
    }
}

/// The `/Scripting/Script<N>` object names in KWin's `/Scripting`
/// introspection XML.
pub fn kwin_script_nodes(introspection_xml: &str) -> Vec<String> {
    introspection_xml
        .split("<node name=\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .filter(|name| {
            name.strip_prefix("Script")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(str::to_string)
        .collect()
}

/// Most placeholder loads to spend getting past ids KWin is reusing.
const MAX_KWIN_FILLERS: usize = 16;

/// Load the script at `path` into KWin and run it, returning what to unload
/// (`unloadScript` on every [`LoadedKwinScript::plugins`]) once done.
///
/// KWin numbers a new script by how many scripts it holds
/// (`scripting.cpp`: `id = scripts.size()`), so once a script unloads while a
/// later one is still loaded, the next id is that later script's. KWin then
/// quietly fails to register ours at `/Scripting/Script<id>`, and calling
/// `run` there starts the other client's script instead (on Plasma 6.7 one
/// desktop helper's is loaded from `/dev/null`, so the call failed with
/// `FileError: Could not open /dev/null`). So the ids already in use are read
/// first, and a load that lands on one is kept as a never-run filler while
/// ours is loaded again, until it gets an id of its own.
///
/// Two narrow races remain, since KWin's script objects carry no plugin
/// name to check: a client loading between our snapshot and our load can
/// take the id we then treat as free, and a global `/Scripting.start()`
/// while ours is loaded would also run the fillers (a repeat activation,
/// or a bridge reply for an already-retired token, which is ignored).
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub async fn load_and_start_kwin_script(
    conn: &zbus::Connection,
    path: &std::path::Path,
    plugin: &str,
) -> Result<LoadedKwinScript, String> {
    let taken = match kwin_taken_script_nodes(conn).await {
        Ok(taken) => taken,
        Err(e) => {
            tracing::debug!("Could not list KWin scripts ({e}); assuming no id reuse");
            Vec::new()
        }
    };
    let scripting = kwin_scripting(conn).await?;
    let path_arg = path.to_string_lossy();
    let mut loaded = LoadedKwinScript {
        plugin: plugin.to_string(),
        fillers: Vec::new(),
    };
    let node = loop {
        let id: i32 = match scripting
            .call("loadScript", &(path_arg.as_ref(), loaded.plugin.as_str()))
            .await
        {
            Ok(id) => id,
            Err(e) => {
                unload_kwin_fillers(&scripting, &loaded.fillers).await;
                return Err(format!("loadScript: {e}"));
            }
        };
        if id < 0 {
            unload_kwin_fillers(&scripting, &loaded.fillers).await;
            return Err(format!("loadScript returned {id}"));
        }
        let node = format!("Script{id}");
        if !taken.contains(&node) {
            break node;
        }
        if loaded.fillers.len() >= MAX_KWIN_FILLERS {
            loaded.fillers.push(loaded.plugin.clone());
            unload_kwin_fillers(&scripting, &loaded.fillers).await;
            return Err(format!(
                "KWin kept reusing live script ids (last {id}); not running another client's script"
            ));
        }
        tracing::debug!("KWin reused live script id {id}; loading again");
        let filler = std::mem::replace(
            &mut loaded.plugin,
            format!("{plugin}-{}", loaded.fillers.len() + 1),
        );
        loaded.fillers.push(filler);
    };

    let script_path = format!("/Scripting/{node}");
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
    match run {
        Ok(()) => Ok(loaded),
        Err(e) => {
            for p in loaded.plugins() {
                let _: Result<bool, _> = scripting.call("unloadScript", &(p,)).await;
            }
            Err(e)
        }
    }
}

#[cfg(target_os = "linux")]
async fn kwin_taken_script_nodes(conn: &zbus::Connection) -> Result<Vec<String>, String> {
    let introspect = zbus::fdo::IntrospectableProxy::builder(conn)
        .destination("org.kde.KWin")
        .map_err(|e| e.to_string())?
        .path("/Scripting")
        .map_err(|e| e.to_string())?
        .build()
        .await
        .map_err(|e| e.to_string())?;
    let xml = introspect.introspect().await.map_err(|e| e.to_string())?;
    Ok(kwin_script_nodes(&xml))
}

#[cfg(target_os = "linux")]
async fn unload_kwin_fillers(scripting: &zbus::Proxy<'_>, fillers: &[String]) {
    for p in fillers {
        let _: Result<bool, _> = scripting.call("unloadScript", &(p.as_str(),)).await;
    }
}

/// Unload everything [`load_and_start_kwin_script`] left loaded.
#[cfg(target_os = "linux")]
async fn unload_kwin_script(conn: &zbus::Connection, loaded: &LoadedKwinScript) {
    if let Ok(scripting) = kwin_scripting(conn).await {
        for p in loaded.plugins() {
            let _: Result<bool, _> = scripting.call("unloadScript", &(p,)).await;
        }
    }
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
    match capture_windows_blocking()? {
        CaptureOutcome::Captured(_) => Ok(ActivateOutcome::Activated("win32")),
        CaptureOutcome::NoWindow(_) => Ok(ActivateOutcome::Activated(
            "win32 (no window under pointer)",
        )),
        CaptureOutcome::Unsupported(why) => Ok(ActivateOutcome::Unsupported(why)),
    }
}

// ---------------------------------------------------------------------------
// Immediate target capture (at selector finish) & durable window recall
// ---------------------------------------------------------------------------

/// KWin script: find the topmost window under the pointer, activate it without
/// clicking, and report its durable `internalId`, `pid`, `resourceClass`,
/// `caption`, and fractional pointer coordinates back over D-Bus.
pub const KWIN_CAPTURE_AND_ACTIVATE_SCRIPT: &str = r#"
var out = { status: "none" };
try {
    var pos = workspace.cursorPos;
    var hits = workspace.windowAt(pos, 1);
    if (hits.length > 0) {
        var w = hits[0];
        if (w && w.wantsInput !== false) {
            var already = (workspace.activeWindow === w && !w.minimized);
            if (!already) {
                if (w.minimized) w.minimized = false;
                workspace.activeWindow = w;
            }
            var r = w.clientGeometry;
            var relX = (r && r.width > 0) ? (pos.x - r.x) / r.width : 0.5;
            var relY = (r && r.height > 0) ? (pos.y - r.y) / r.height : 0.5;
            out = {
                status: "ok",
                id: String(w.internalId),
                pid: w.pid || 0,
                cls: String(w.resourceClass || ""),
                title: String(w.caption || ""),
                rel_x: relX,
                rel_y: relY,
                already_active: already
            };
        }
    }
} catch (e) {
    out = { status: "error", error: String(e) };
}
callDBus("@BUS@", "/org/voxtype/FocusBridge", "org.voxtype.FocusBridge", "Report", "@TOKEN@", JSON.stringify(out));
"#;

/// KWin script: locate a previously captured window by `internalId` in
/// `workspace.windowList()` and recall focus to it (unminimizing if needed)
/// without any pointer event. Reports `already_active`, `activated`, or `gone`.
pub const KWIN_RECALL_SCRIPT: &str = r#"
var out = { status: "gone" };
try {
    var targetId = @TARGET_ID_JSON@;
    var list = workspace.windowList();
    var found = null;
    for (var i = 0; i < list.length; i++) {
        if (String(list[i].internalId) === targetId) {
            found = list[i];
            break;
        }
    }
    if (found && found.wantsInput !== false) {
        if (workspace.activeWindow === found && !found.minimized) {
            out = { status: "already_active" };
        } else {
            if (found.minimized) found.minimized = false;
            workspace.activeWindow = found;
            out = { status: "activated" };
        }
    }
} catch (e) {
    out = { status: "error", error: String(e) };
}
callDBus("@BUS@", "/org/voxtype/FocusBridge", "org.voxtype.FocusBridge", "Report", "@TOKEN@", JSON.stringify(out));
"#;

#[derive(serde::Deserialize)]
struct KwinCapturePayload {
    status: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    cls: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    rel_x: Option<f64>,
    #[serde(default)]
    rel_y: Option<f64>,
    #[serde(default)]
    already_active: bool,
    #[serde(default)]
    error: String,
}

#[derive(serde::Deserialize)]
struct KwinRecallPayload {
    status: String,
    #[serde(default)]
    error: String,
}

/// Parse the JSON payload returned by [`KWIN_CAPTURE_AND_ACTIVATE_SCRIPT`].
pub fn parse_kwin_capture_payload(payload: &str) -> Result<CaptureOutcome, String> {
    let parsed: KwinCapturePayload =
        serde_json::from_str(payload).map_err(|e| format!("invalid KWin capture JSON: {e}"))?;
    match parsed.status.as_str() {
        "ok" if !parsed.id.is_empty() => Ok(CaptureOutcome::Captured(FocusTarget {
            handle: WindowHandle::Kwin {
                internal_id: parsed.id,
            },
            backend: "kwin",
            pid: (parsed.pid > 0).then_some(parsed.pid),
            resource_class: (!parsed.cls.is_empty()).then_some(parsed.cls),
            title: (!parsed.title.is_empty()).then_some(parsed.title),
            rel_x: parsed.rel_x,
            rel_y: parsed.rel_y,
            already_active: parsed.already_active,
            subtarget: None,
        })),
        "none" => Ok(CaptureOutcome::NoWindow("kwin")),
        "error" => Err(format!("KWin capture script error: {}", parsed.error)),
        other => Err(format!("unexpected KWin capture status '{other}'")),
    }
}

/// Parse the JSON payload returned by [`KWIN_RECALL_SCRIPT`].
pub fn parse_kwin_recall_payload(payload: &str) -> Result<RecallOutcome, String> {
    let parsed: KwinRecallPayload =
        serde_json::from_str(payload).map_err(|e| format!("invalid KWin recall JSON: {e}"))?;
    match parsed.status.as_str() {
        "already_active" => Ok(RecallOutcome::AlreadyActive("kwin")),
        "activated" => Ok(RecallOutcome::Activated("kwin")),
        "gone" => Ok(RecallOutcome::TargetGone(
            "captured KWin window is no longer present".to_string(),
        )),
        "error" => Err(format!("KWin recall script error: {}", parsed.error)),
        other => Err(format!("unexpected KWin recall status '{other}'")),
    }
}

/// KWin script: confirm that the window identified by `@TARGET_ID_JSON@` is
/// currently active (`workspace.activeWindow`), waiting on KWin's
/// `windowActivated` signal (with KWin 5 `clientActivated` / `activeClient`
/// fallback) if activation has not yet settled. The Rust caller enforces the
/// bounded timeout and unloads this script on completion or expiry.
pub const KWIN_CONFIRM_ACTIVATION_SCRIPT: &str = r#"
try {
    var targetId = @TARGET_ID_JSON@;
    var reported = false;
    var connectedSignal = null;
    var connectedHandler = null;
    function finish(status, activeId, error) {
        if (reported) return;
        reported = true;
        if (connectedSignal && connectedHandler && connectedSignal.disconnect) {
            try {
                connectedSignal.disconnect(connectedHandler);
            } catch (_ignore) {}
        }
        var payload = { status: status };
        if (activeId !== undefined && activeId !== null) {
            payload.active_id = String(activeId);
        }
        if (error !== undefined && error !== null) {
            payload.error = String(error);
        }
        callDBus("@BUS@", "/org/voxtype/FocusBridge", "org.voxtype.FocusBridge", "Report", "@TOKEN@", JSON.stringify(payload));
    }
    var cur = workspace.activeWindow || workspace.activeClient;
    if (cur && String(cur.internalId) === targetId && !cur.minimized) {
        finish("confirmed", cur.internalId);
    } else {
        var onActivated = function(w) {
            try {
                if (w && String(w.internalId) === targetId && !w.minimized) {
                    finish("confirmed", w.internalId);
                }
            } catch (e) {
                finish("error", null, e);
            }
        };
        if (workspace.windowActivated && workspace.windowActivated.connect) {
            connectedSignal = workspace.windowActivated;
            connectedHandler = onActivated;
            connectedSignal.connect(onActivated);
        } else if (workspace.clientActivated && workspace.clientActivated.connect) {
            connectedSignal = workspace.clientActivated;
            connectedHandler = onActivated;
            connectedSignal.connect(onActivated);
        } else {
            finish("mismatch", cur ? cur.internalId : "");
        }
    }
} catch (e) {
    callDBus("@BUS@", "/org/voxtype/FocusBridge", "org.voxtype.FocusBridge", "Report", "@TOKEN@", JSON.stringify({ status: "error", error: String(e) }));
}
"#;

#[derive(serde::Deserialize)]
struct KwinConfirmPayload {
    status: String,
    #[serde(default)]
    active_id: String,
    #[serde(default)]
    error: String,
}

/// Parse the JSON payload returned by [`KWIN_CONFIRM_ACTIVATION_SCRIPT`].
pub fn parse_kwin_confirm_payload(payload: &str) -> Result<ActivationConfirmOutcome, String> {
    let parsed: KwinConfirmPayload =
        serde_json::from_str(payload).map_err(|e| format!("invalid KWin confirm JSON: {e}"))?;
    match parsed.status.as_str() {
        "confirmed" if !parsed.active_id.is_empty() => Ok(ActivationConfirmOutcome::Confirmed {
            backend: "kwin",
            active_id: parsed.active_id,
        }),
        "mismatch" => Ok(ActivationConfirmOutcome::NotConfirmed(
            if parsed.active_id.is_empty() {
                "KWin reported no active window".to_string()
            } else {
                format!("KWin active window remained {}", parsed.active_id)
            },
        )),
        "error" => Err(format!("KWin confirm script error: {}", parsed.error)),
        other => Err(format!("unexpected KWin confirm status '{other}'")),
    }
}

/// Capture a durable handle for the window under the pointer and activate it
/// immediately without clicking.
pub async fn capture_and_activate_window_under_pointer() -> Result<CaptureOutcome, String> {
    #[cfg(target_os = "linux")]
    {
        capture_linux().await
    }
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(capture_windows_blocking)
            .await
            .map_err(|e| format!("capture task failed: {e}"))?
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Ok(CaptureOutcome::Unsupported(
            "window capture/activation is not implemented on this platform; set click_to_focus_method = \"click\"".to_string(),
        ))
    }
}

/// Recall a previously captured window without clicking.
pub async fn recall_captured_target(target: &FocusTarget) -> Result<RecallOutcome, String> {
    #[cfg(target_os = "linux")]
    {
        recall_linux(target).await
    }
    #[cfg(windows)]
    {
        let handle = target.handle.clone();
        tokio::task::spawn_blocking(move || recall_windows_blocking(&handle))
            .await
            .map_err(|e| format!("recall task failed: {e}"))?
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = target;
        Ok(RecallOutcome::Unsupported(
            "window recall is not implemented on this platform".to_string(),
        ))
    }
}

/// Wait (bounded by `timeout`) for the compositor to confirm that `target` is
/// currently the active window before running `focus_capture_command`.
pub async fn confirm_captured_target_active(
    target: &FocusTarget,
    timeout: std::time::Duration,
) -> Result<ActivationConfirmOutcome, String> {
    #[cfg(target_os = "linux")]
    {
        confirm_linux(target, timeout).await
    }
    #[cfg(windows)]
    {
        let handle = target.handle.clone();
        tokio::task::spawn_blocking(move || confirm_windows_blocking(&handle, timeout))
            .await
            .map_err(|e| format!("activation confirm task failed: {e}"))?
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (target, timeout);
        Ok(ActivationConfirmOutcome::Unsupported)
    }
}

/// Run the configured `focus_capture_command` with target metadata in the
/// environment and return its trimmed stdout as an opaque sub-target ID.
pub async fn run_focus_capture_hook(
    command: &str,
    target: &FocusTarget,
) -> Result<Option<String>, String> {
    tracing::debug!("Running focus_capture hook: {}", command);
    let mut cmd = shell_command(command);
    apply_target_env(&mut cmd, target);
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| "focus_capture hook timed out after 4s".to_string())?
    .map_err(|e| format!("focus_capture hook failed to execute: {e}"))?;

    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if stdout.is_empty() {
            Ok(None)
        } else {
            Ok(Some(stdout))
        }
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("focus_capture hook exited with {}", output.status)
        } else {
            format!("focus_capture hook failed: {stderr}")
        })
    }
}

/// Run the configured `focus_recall_command` with target + sub-target metadata
/// in the environment. A non-zero exit indicates the sub-target is gone or
/// unreachable.
pub async fn run_focus_recall_hook(command: &str, target: &FocusTarget) -> Result<(), String> {
    tracing::debug!("Running focus_recall hook: {}", command);
    let mut cmd = shell_command(command);
    apply_target_env(&mut cmd, target);
    if let Some(sub) = target.subtarget.as_deref() {
        cmd.env("VOXTYPE_SUBTARGET", sub);
    }
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| "focus_recall hook timed out after 4s".to_string())?
    .map_err(|e| format!("focus_recall hook failed to execute: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("focus_recall hook exited with {}", output.status)
        } else {
            format!("focus_recall hook failed: {stderr}")
        })
    }
}

fn shell_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.args(["/C", command]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", command]);
        cmd
    }
}

fn apply_target_env(cmd: &mut tokio::process::Command, target: &FocusTarget) {
    cmd.env("VOXTYPE_TARGET_ID", target.id_string());
    cmd.env(
        "VOXTYPE_TARGET_PID",
        target.pid.map(|p| p.to_string()).unwrap_or_default(),
    );
    cmd.env(
        "VOXTYPE_TARGET_CLASS",
        target.resource_class.as_deref().unwrap_or(""),
    );
    cmd.env(
        "VOXTYPE_TARGET_TITLE",
        target.title.as_deref().unwrap_or(""),
    );
    cmd.env(
        "VOXTYPE_TARGET_REL_X",
        target.rel_x.map(|v| format!("{v}")).unwrap_or_default(),
    );
    cmd.env(
        "VOXTYPE_TARGET_REL_Y",
        target.rel_y.map(|v| format!("{v}")).unwrap_or_default(),
    );
}

/// Minimum bounded timeout for confirming compositor activation before
/// running `focus_capture_command` (#58). Covers heavy compositor lag
/// (e.g., 43-83 ms kwin_wayland spikes) while failing closed quickly if
/// activation never settles.
const ACTIVATION_CONFIRM_MIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// Minimum reply window granted to `rx` after `load_and_start_kwin_script`
/// succeeds, so a slow D-Bus setup under load does not collapse the reply wait
/// to zero before KWin's already-queued `callDBus` response arrives.
#[cfg(target_os = "linux")]
const KWIN_MIN_REPLY_WINDOW: std::time::Duration = std::time::Duration::from_millis(50);

/// Extra grace added to the outer timeout wrapping `confirm_target_active` so
/// well-behaved backends (such as KWin, including `KWIN_MIN_REPLY_WINDOW`)
/// finish their own bounded wait and unload cleanly before the outer safety
/// net triggers.
const ACTIVATION_CONFIRM_OUTER_GRACE: std::time::Duration = std::time::Duration::from_millis(100);

fn activation_confirm_timeout(settle_delay: std::time::Duration) -> std::time::Duration {
    settle_delay
        .saturating_mul(4)
        .max(ACTIVATION_CONFIRM_MIN_TIMEOUT)
}

/// Immediately select and capture the hovered target window (and optional
/// sub-target via `focus_capture_command`) when the selector/recording
/// finishes.
///
/// For `FocusMethod::Click`, returns `None` so the existing click-at-output
/// behavior (guarded by `ModifierGuard`) is preserved unchanged.
pub async fn capture_focus_for_output(
    clicker: &dyn ClickInvoker,
    focus_method: crate::config::FocusMethod,
    settle_delay: std::time::Duration,
    focus_capture_command: Option<&str>,
) -> Option<CapturedFocus> {
    if focus_method != crate::config::FocusMethod::Activate {
        return None;
    }

    match clicker.capture_and_activate_hovered().await {
        Ok(CaptureOutcome::Captured(mut target)) => {
            let expected_id = target.id_string();
            tracing::debug!(
                backend = target.backend,
                id = %expected_id,
                already_active = target.already_active,
                "Captured and activated hovered input target"
            );
            if let Some(cmd) = focus_capture_command {
                let should_run_hook = if target.already_active {
                    true
                } else {
                    let confirm_timeout = activation_confirm_timeout(settle_delay);
                    let outer_timeout =
                        confirm_timeout.saturating_add(ACTIVATION_CONFIRM_OUTER_GRACE);
                    match tokio::time::timeout(
                        outer_timeout,
                        clicker.confirm_target_active(&target, confirm_timeout),
                    )
                    .await
                    {
                        Ok(Ok(ActivationConfirmOutcome::Confirmed { backend, active_id })) => {
                            if active_id == expected_id {
                                tracing::debug!(
                                    backend,
                                    id = %expected_id,
                                    "Confirmed compositor activation before focus_capture hook"
                                );
                                if !settle_delay.is_zero() {
                                    tokio::time::sleep(settle_delay).await;
                                }
                                true
                            } else {
                                tracing::warn!(
                                    backend,
                                    expected = %expected_id,
                                    actual = %active_id,
                                    "Compositor active window did not match captured target; skipping focus_capture hook"
                                );
                                false
                            }
                        }
                        Ok(Ok(ActivationConfirmOutcome::Unsupported)) => {
                            tracing::debug!(
                                backend = target.backend,
                                id = %expected_id,
                                "Activation confirmation unsupported; falling back to settle_delay"
                            );
                            if !settle_delay.is_zero() {
                                tokio::time::sleep(settle_delay).await;
                            }
                            true
                        }
                        Ok(Ok(ActivationConfirmOutcome::NotConfirmed(why))) => {
                            tracing::warn!(
                                backend = target.backend,
                                id = %expected_id,
                                reason = %why,
                                "Compositor activation not confirmed; skipping focus_capture hook"
                            );
                            false
                        }
                        Ok(Err(e)) => {
                            tracing::warn!(
                                backend = target.backend,
                                id = %expected_id,
                                error = %e,
                                "Failed to confirm compositor activation; skipping focus_capture hook"
                            );
                            false
                        }
                        Err(_) => {
                            tracing::warn!(
                                backend = target.backend,
                                id = %expected_id,
                                timeout_ms = confirm_timeout.as_millis(),
                                "Timed out confirming compositor activation; skipping focus_capture hook"
                            );
                            false
                        }
                    }
                };
                if should_run_hook {
                    match run_focus_capture_hook(cmd, &target).await {
                        Ok(sub) => {
                            tracing::debug!(subtarget = ?sub, "focus_capture hook succeeded");
                            target.subtarget = sub;
                        }
                        Err(e) => {
                            tracing::warn!("{e}");
                        }
                    }
                }
            } else if !target.already_active && !settle_delay.is_zero() {
                tokio::time::sleep(settle_delay).await;
            }
            Some(CapturedFocus::Target(target))
        }
        Ok(CaptureOutcome::NoWindow(backend)) => {
            tracing::debug!("No hovered window to capture via {backend}");
            None
        }
        Ok(CaptureOutcome::Unsupported(why)) => {
            tracing::debug!("Focus capture unsupported ({why}); leaving focus unchanged");
            None
        }
        Err(reason) => {
            tracing::warn!("Immediate focus capture failed: {reason}");
            Some(CapturedFocus::Failed(reason))
        }
    }
}

#[cfg(target_os = "linux")]
mod kwin_bridge {
    use super::{
        parse_kwin_capture_payload, parse_kwin_confirm_payload, parse_kwin_recall_payload,
        ActivationConfirmOutcome, CaptureOutcome, KwinError, RecallOutcome,
        KWIN_CAPTURE_AND_ACTIVATE_SCRIPT, KWIN_CONFIRM_ACTIVATION_SCRIPT, KWIN_RECALL_SCRIPT,
    };
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::{oneshot, OnceCell};

    type PendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<String>>>>;

    struct BridgeIface {
        pending: PendingMap,
    }

    #[zbus::interface(name = "org.voxtype.FocusBridge")]
    impl BridgeIface {
        fn report(&self, token: &str, payload: &str) {
            if let Some(tx) = self.pending.lock().unwrap().remove(token) {
                let _ = tx.send(payload.to_string());
            }
        }
    }

    struct KwinBridge {
        conn: zbus::Connection,
        bus_name: String,
        pending: PendingMap,
    }

    static BRIDGE: OnceCell<KwinBridge> = OnceCell::const_new();
    static SEQ: AtomicU32 = AtomicU32::new(0);

    async fn get_bridge() -> Result<&'static KwinBridge, KwinError> {
        BRIDGE
            .get_or_try_init(|| async {
                let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
                let iface = BridgeIface {
                    pending: Arc::clone(&pending),
                };
                let conn = zbus::connection::Builder::session()
                    .map_err(|e| KwinError::Absent(format!("no session bus: {e}")))?
                    .serve_at("/org/voxtype/FocusBridge", iface)
                    .map_err(|e| KwinError::Failed(format!("serve_at FocusBridge: {e}")))?
                    .build()
                    .await
                    .map_err(|e| KwinError::Absent(format!("session bus connect: {e}")))?;
                // Verify org.kde.KWin once on bridge startup rather than
                // paying an extra D-Bus round-trip on every capture/recall.
                ensure_kwin_owned(&conn).await?;
                let bus_name = conn
                    .unique_name()
                    .ok_or_else(|| KwinError::Failed("session bus has no unique name".to_string()))?
                    .to_string();
                Ok(KwinBridge {
                    conn,
                    bus_name,
                    pending,
                })
            })
            .await
    }

    async fn ensure_kwin_owned(conn: &zbus::Connection) -> Result<(), KwinError> {
        let dbus = zbus::fdo::DBusProxy::new(conn)
            .await
            .map_err(|e| KwinError::Absent(e.to_string()))?;
        let name = zbus::names::BusName::try_from("org.kde.KWin")
            .map_err(|e| KwinError::Absent(e.to_string()))?;
        if !dbus.name_has_owner(name).await.unwrap_or(false) {
            return Err(KwinError::Absent(
                "org.kde.KWin not on the session bus".to_string(),
            ));
        }
        Ok(())
    }

    async fn run_script_for_reply(script_template: &str) -> Result<String, KwinError> {
        run_script_for_reply_with_timeout(script_template, Duration::from_secs(3))
            .await?
            .ok_or_else(|| {
                KwinError::Failed("timed out waiting for KWin focus callback".to_string())
            })
    }

    async fn run_script_for_reply_with_timeout(
        script_template: &str,
        timeout: Duration,
    ) -> Result<Option<String>, KwinError> {
        let script_template = script_template.to_string();
        // Run the full KWin script lifecycle in a spawned task so that even if
        // an outer `tokio::time::timeout` drops this future mid-flight, the
        // spawned task still completes its cleanup (removing `token` from
        // `bridge.pending`, unloading the KWin script + fillers, and deleting
        // the temporary `.js` file) without leaking script slots in KWin.
        tokio::spawn(async move {
            run_script_for_reply_with_timeout_inner(&script_template, timeout).await
        })
        .await
        .map_err(|e| KwinError::Failed(format!("KWin script task failed: {e}")))?
    }

    async fn run_script_for_reply_with_timeout_inner(
        script_template: &str,
        timeout: Duration,
    ) -> Result<Option<String>, KwinError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let bridge = get_bridge().await?;

        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let token = format!("t-{}-{seq}", std::process::id());
        let plugin = format!("voxtype-focus-bridge-{}-{seq}", std::process::id());
        let script_body = script_template
            .replace("@BUS@", &bridge.bus_name)
            .replace("@TOKEN@", &token);

        let (tx, rx) = oneshot::channel();
        bridge.pending.lock().unwrap().insert(token.clone(), tx);

        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let path = dir.join(format!("{plugin}.js"));
        if let Err(e) = std::fs::write(&path, script_body) {
            bridge.pending.lock().unwrap().remove(&token);
            return Err(KwinError::Failed(format!("write {}: {e}", path.display())));
        }

        // Keep the KWin script loaded until the `callDBus` callback arrives:
        // calling `unloadScript` before awaiting `rx` tears down the JS engine
        // while `callDBus` is still queued under CPU load, dropping the reply.
        let scripting = zbus::Proxy::new(
            &bridge.conn,
            "org.kde.KWin",
            "/Scripting",
            "org.kde.kwin.Scripting",
        )
        .await
        .map_err(|e| {
            bridge.pending.lock().unwrap().remove(&token);
            let _ = std::fs::remove_file(&path);
            KwinError::Failed(e.to_string())
        })?;

        let mut loaded = None;
        let result = async {
            loaded = Some(
                super::load_and_start_kwin_script(&bridge.conn, &path, &plugin)
                    .await
                    .map_err(KwinError::Failed)?,
            );

            let remaining = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .max(super::KWIN_MIN_REPLY_WINDOW);
            match tokio::time::timeout(remaining, rx).await {
                Ok(Ok(payload)) => Ok(Some(payload)),
                Ok(Err(_)) => Err(KwinError::Failed(
                    "KWin focus callback channel closed".to_string(),
                )),
                Err(_) => Ok(None),
            }
        }
        .await;

        bridge.pending.lock().unwrap().remove(&token);
        // Detach script unload and temp-file cleanup so capture/recall return
        // the millisecond KWin's callDBus reply lands (and any timed-out
        // confirmation listener is unloaded promptly).
        // A failed load or run already unloaded everything it loaded.
        tokio::spawn(async move {
            if let Some(loaded) = loaded {
                for p in loaded.plugins() {
                    let _: Result<bool, _> = scripting.call("unloadScript", &(p,)).await;
                }
            }
            let _ = std::fs::remove_file(&path);
        });
        result
    }

    pub async fn capture_and_activate_kwin() -> Result<CaptureOutcome, KwinError> {
        let payload = run_script_for_reply(KWIN_CAPTURE_AND_ACTIVATE_SCRIPT).await?;
        parse_kwin_capture_payload(&payload).map_err(KwinError::Failed)
    }

    pub async fn recall_kwin(internal_id: &str) -> Result<RecallOutcome, KwinError> {
        let id_json = serde_json::to_string(internal_id)
            .map_err(|e| KwinError::Failed(format!("encode target id: {e}")))?;
        let script = KWIN_RECALL_SCRIPT.replace("@TARGET_ID_JSON@", &id_json);
        let payload = run_script_for_reply(&script).await?;
        parse_kwin_recall_payload(&payload).map_err(KwinError::Failed)
    }

    pub async fn confirm_kwin_active(
        internal_id: &str,
        timeout: Duration,
    ) -> Result<ActivationConfirmOutcome, KwinError> {
        let id_json = serde_json::to_string(internal_id)
            .map_err(|e| KwinError::Failed(format!("encode target id: {e}")))?;
        let script = KWIN_CONFIRM_ACTIVATION_SCRIPT.replace("@TARGET_ID_JSON@", &id_json);
        match run_script_for_reply_with_timeout(&script, timeout).await? {
            Some(payload) => parse_kwin_confirm_payload(&payload).map_err(KwinError::Failed),
            None => Ok(ActivationConfirmOutcome::NotConfirmed(format!(
                "KWin did not confirm activation of {internal_id} within {}ms",
                timeout.as_millis()
            ))),
        }
    }
}

#[cfg(target_os = "linux")]
async fn capture_linux() -> Result<CaptureOutcome, String> {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        return capture_hyprland().await;
    }
    match kwin_bridge::capture_and_activate_kwin().await {
        Ok(outcome) => return Ok(outcome),
        Err(KwinError::Absent(why)) => tracing::debug!("KWin focus capture unavailable: {why}"),
        Err(KwinError::Failed(why)) => return Err(format!("kwin: {why}")),
    }
    if crate::output::session::detect() == DisplaySession::X11 {
        return capture_xdotool().await;
    }
    Ok(CaptureOutcome::Unsupported(
        "compositor exposes no window-under-pointer capture (supported: KWin, Hyprland, X11)"
            .to_string(),
    ))
}

#[cfg(target_os = "linux")]
async fn recall_linux(target: &FocusTarget) -> Result<RecallOutcome, String> {
    match &target.handle {
        WindowHandle::Kwin { internal_id } => match kwin_bridge::recall_kwin(internal_id).await {
            Ok(outcome) => Ok(outcome),
            Err(KwinError::Absent(why)) => Ok(RecallOutcome::Unsupported(why)),
            Err(KwinError::Failed(why)) => Err(format!("kwin: {why}")),
        },
        WindowHandle::Hyprland { address } => recall_hyprland(address).await,
        WindowHandle::X11 { window_id } => recall_xdotool(*window_id).await,
        WindowHandle::Windows { .. } => Ok(RecallOutcome::Unsupported(
            "cannot recall Windows handle on Linux".to_string(),
        )),
    }
}

#[cfg(target_os = "linux")]
async fn confirm_linux(
    target: &FocusTarget,
    timeout: std::time::Duration,
) -> Result<ActivationConfirmOutcome, String> {
    match &target.handle {
        WindowHandle::Kwin { internal_id } => {
            match kwin_bridge::confirm_kwin_active(internal_id, timeout).await {
                Ok(outcome) => Ok(outcome),
                Err(KwinError::Absent(_)) => Ok(ActivationConfirmOutcome::Unsupported),
                Err(KwinError::Failed(why)) => Err(format!("kwin: {why}")),
            }
        }
        WindowHandle::Hyprland { address } => confirm_hyprland_active(address, timeout).await,
        WindowHandle::X11 { window_id } => confirm_xdotool_active(*window_id, timeout).await,
        WindowHandle::Windows { .. } => Ok(ActivationConfirmOutcome::Unsupported),
    }
}

#[cfg(target_os = "linux")]
async fn confirm_hyprland_active(
    address: &str,
    timeout: std::time::Duration,
) -> Result<ActivationConfirmOutcome, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let poll = std::time::Duration::from_millis(15);
    loop {
        let active_addr = hyprctl_json(&["activewindow"])
            .await
            .ok()
            .and_then(|v| v["address"].as_str().map(str::to_string));
        if active_addr.as_deref() == Some(address) {
            return Ok(ActivationConfirmOutcome::Confirmed {
                backend: "hyprland",
                active_id: address.to_string(),
            });
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(ActivationConfirmOutcome::NotConfirmed(match active_addr {
                Some(other) => format!("Hyprland active window remained {other}"),
                None => "Hyprland reported no active window".to_string(),
            }));
        }
        tokio::time::sleep(poll.min(deadline - now)).await;
    }
}

#[cfg(target_os = "linux")]
async fn confirm_xdotool_active(
    window_id: u64,
    timeout: std::time::Duration,
) -> Result<ActivationConfirmOutcome, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let poll = std::time::Duration::from_millis(15);
    loop {
        let active_id = tokio::process::Command::new("xdotool")
            .args(["getactivewindow"])
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<u64>()
                    .ok()
            });
        if active_id == Some(window_id) {
            return Ok(ActivationConfirmOutcome::Confirmed {
                backend: "xdotool",
                active_id: window_id.to_string(),
            });
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(ActivationConfirmOutcome::NotConfirmed(match active_id {
                Some(other) => format!("X11 active window remained {other}"),
                None => "X11 reported no active window".to_string(),
            }));
        }
        tokio::time::sleep(poll.min(deadline - now)).await;
    }
}

#[cfg(target_os = "linux")]
async fn capture_hyprland() -> Result<CaptureOutcome, String> {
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
        return Ok(CaptureOutcome::NoWindow("hyprland"));
    };
    let active_addr = hyprctl_json(&["activewindow"])
        .await
        .ok()
        .and_then(|v| v["address"].as_str().map(str::to_string));
    let already_active = active_addr.as_deref() == Some(address.as_str());
    if !already_active {
        let out = tokio::process::Command::new("hyprctl")
            .args(["dispatch", "focuswindow", &format!("address:{address}")])
            .output()
            .await
            .map_err(|e| format!("failed to spawn hyprctl: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "hyprctl dispatch focuswindow exited with {}",
                out.status
            ));
        }
    }
    let client = clients.iter().find(|c| c.address == address);
    let (rel_x, rel_y) = client
        .map(|c| {
            let rx = if c.size[0] > 0 {
                (x - c.at[0]) as f64 / c.size[0] as f64
            } else {
                0.5
            };
            let ry = if c.size[1] > 0 {
                (y - c.at[1]) as f64 / c.size[1] as f64
            } else {
                0.5
            };
            (Some(rx), Some(ry))
        })
        .unwrap_or((None, None));
    Ok(CaptureOutcome::Captured(FocusTarget {
        handle: WindowHandle::Hyprland { address },
        backend: "hyprland",
        pid: None,
        resource_class: None,
        title: None,
        rel_x,
        rel_y,
        already_active,
        subtarget: None,
    }))
}

#[cfg(target_os = "linux")]
async fn recall_hyprland(address: &str) -> Result<RecallOutcome, String> {
    let clients: Vec<HyprClient> = serde_json::from_value(hyprctl_json(&["clients"]).await?)
        .map_err(|e| format!("hyprctl clients: {e}"))?;
    if !clients.iter().any(|c| c.address == address && c.mapped) {
        return Ok(RecallOutcome::TargetGone(format!(
            "Hyprland window {address} is no longer mapped"
        )));
    }
    let active_addr = hyprctl_json(&["activewindow"])
        .await
        .ok()
        .and_then(|v| v["address"].as_str().map(str::to_string));
    if active_addr.as_deref() == Some(address) {
        return Ok(RecallOutcome::AlreadyActive("hyprland"));
    }
    let out = tokio::process::Command::new("hyprctl")
        .args(["dispatch", "focuswindow", &format!("address:{address}")])
        .output()
        .await
        .map_err(|e| format!("failed to spawn hyprctl: {e}"))?;
    if out.status.success() {
        Ok(RecallOutcome::Activated("hyprland"))
    } else {
        Err(format!(
            "hyprctl dispatch focuswindow exited with {}",
            out.status
        ))
    }
}

#[cfg(target_os = "linux")]
async fn capture_xdotool() -> Result<CaptureOutcome, String> {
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
    let Some(window_id) = parse_xdotool_window(&String::from_utf8_lossy(&out.stdout)) else {
        return Ok(CaptureOutcome::NoWindow("xdotool"));
    };
    let active_id = tokio::process::Command::new("xdotool")
        .args(["getactivewindow"])
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        });
    let already_active = active_id == Some(window_id);
    if !already_active {
        let out = tokio::process::Command::new("xdotool")
            .args(["windowactivate", "--sync", &window_id.to_string()])
            .output()
            .await
            .map_err(|e| format!("failed to spawn xdotool: {e}"))?;
        if !out.status.success() {
            return Err(format!("xdotool windowactivate exited with {}", out.status));
        }
    }
    Ok(CaptureOutcome::Captured(FocusTarget {
        handle: WindowHandle::X11 { window_id },
        backend: "xdotool",
        pid: None,
        resource_class: None,
        title: None,
        rel_x: None,
        rel_y: None,
        already_active,
        subtarget: None,
    }))
}

#[cfg(target_os = "linux")]
async fn recall_xdotool(window_id: u64) -> Result<RecallOutcome, String> {
    let active_id = tokio::process::Command::new("xdotool")
        .args(["getactivewindow"])
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        });
    if active_id == Some(window_id) {
        return Ok(RecallOutcome::AlreadyActive("xdotool"));
    }
    let out = tokio::process::Command::new("xdotool")
        .args(["windowactivate", "--sync", &window_id.to_string()])
        .output()
        .await
        .map_err(|e| format!("failed to spawn xdotool: {e}"))?;
    if out.status.success() {
        Ok(RecallOutcome::Activated("xdotool"))
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("BadWindow") || stderr.contains("no such window") {
            Ok(RecallOutcome::TargetGone(format!(
                "X11 window {window_id} no longer exists"
            )))
        } else {
            Err(format!("xdotool windowactivate exited with {}", out.status))
        }
    }
}

#[cfg(windows)]
fn capture_windows_blocking() -> Result<CaptureOutcome, String> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId,
        SetForegroundWindow, WindowFromPoint, GA_ROOT,
    };
    // SAFETY: plain Win32 calls with stack POINT/pid; handles are only compared
    // and passed back to the same API.
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut pt) == 0 {
            return Err("GetCursorPos failed".to_string());
        }
        let hit = WindowFromPoint(pt);
        if hit.is_null() {
            return Ok(CaptureOutcome::NoWindow("win32"));
        }
        let root = GetAncestor(hit, GA_ROOT);
        let target = if root.is_null() { hit } else { root };
        let already_active = GetForegroundWindow() == target;
        if !already_active && SetForegroundWindow(target) == 0 {
            return Err("SetForegroundWindow was refused".to_string());
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(target, &mut pid);
        Ok(CaptureOutcome::Captured(FocusTarget {
            handle: WindowHandle::Windows {
                hwnd: target as usize,
            },
            backend: "win32",
            pid: (pid > 0).then_some(pid),
            resource_class: None,
            title: None,
            rel_x: None,
            rel_y: None,
            already_active,
            subtarget: None,
        }))
    }
}

#[cfg(windows)]
fn recall_windows_blocking(handle: &WindowHandle) -> Result<RecallOutcome, String> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, IsWindow, SetForegroundWindow,
    };
    let WindowHandle::Windows { hwnd } = handle else {
        return Ok(RecallOutcome::Unsupported(
            "cannot recall non-Windows handle on Windows".to_string(),
        ));
    };
    let target = *hwnd as HWND;
    // SAFETY: `IsWindow` validates the captured handle before any activation call.
    unsafe {
        if IsWindow(target) == 0 {
            return Ok(RecallOutcome::TargetGone(format!(
                "Win32 window 0x{hwnd:x} was closed"
            )));
        }
        if GetForegroundWindow() == target {
            return Ok(RecallOutcome::AlreadyActive("win32"));
        }
        if SetForegroundWindow(target) == 0 {
            return Err("SetForegroundWindow was refused".to_string());
        }
    }
    Ok(RecallOutcome::Activated("win32"))
}

#[cfg(windows)]
fn confirm_windows_blocking(
    handle: &WindowHandle,
    timeout: std::time::Duration,
) -> Result<ActivationConfirmOutcome, String> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    let WindowHandle::Windows { hwnd } = handle else {
        return Ok(ActivationConfirmOutcome::Unsupported);
    };
    let target = *hwnd as HWND;
    let deadline = std::time::Instant::now() + timeout;
    let poll = std::time::Duration::from_millis(15);
    loop {
        // SAFETY: read-only query of the current foreground HWND.
        let active = unsafe { GetForegroundWindow() };
        if active == target {
            return Ok(ActivationConfirmOutcome::Confirmed {
                backend: "win32",
                active_id: format!("0x{hwnd:x}"),
            });
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(ActivationConfirmOutcome::NotConfirmed(format!(
                "Win32 foreground window remained 0x{:x}",
                active as usize
            )));
        }
        std::thread::sleep(poll.min(deadline - now));
    }
}
