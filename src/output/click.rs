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
