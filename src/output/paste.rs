//! Paste-based text output
//!
//! Uses wl-copy to copy text to clipboard, then simulates a paste keystroke.
//! This works around non-US keyboard layout issues by avoiding direct typing.
//!
//! Requires:
//! - wl-copy installed (for clipboard access)
//! - wtype OR eitype OR ydotool installed (for keystroke simulation)
//!   - wtype: Wayland-native, no daemon needed (preferred)
//!   - eitype: EI protocol, works on GNOME/KDE/Sway with libei
//!   - ydotool: Works on X11/Wayland/TTY, requires ydotoold daemon

use super::session::{detect, DisplaySession};
use super::TextOutput;
use crate::config::OutputDriver;
use crate::env::{CommandEnvExt, EnvKey};
use crate::error::OutputError;
use crate::output::find_ydotool_socket;
use crate::output::xclip::copy_to_x11_clipboard;
use std::future::Future;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Effective delay in milliseconds between copying to clipboard and sending
/// the paste keystroke. Uses `pre_type_delay_ms` when explicitly set, falling
/// back to 100 ms when zero for conservative clipboard-settle reliability.
pub fn effective_pre_paste_delay_ms(pre_type_delay_ms: u32) -> u32 {
    if pre_type_delay_ms > 0 {
        pre_type_delay_ms
    } else {
        100
    }
}

/// Effective inter-key delay in milliseconds passed via `-d` to `ydotool key`
/// for a single paste chord (e.g. Shift+Insert). When `type_delay_ms` is 0,
/// omitting `-d` makes `ydotool 1.0.4` fall back to its built-in 12 ms delay
/// (~50 ms across 4 events); passing `-d 1` keeps key ordering intact in ~6 ms.
pub fn effective_ydotool_paste_delay_ms(type_delay_ms: u32) -> u32 {
    if type_delay_ms > 0 {
        type_delay_ms
    } else {
        1
    }
}

/// Keystroke-capable drivers, in the order tried when the configured
/// `driver_order` doesn't name any of them. dotool/clipboard/xclip have no
/// keystroke-simulation path, so they never appear here.
const DEFAULT_KEYSTROKE_DRIVER_ORDER: [OutputDriver; 3] = [
    OutputDriver::Wtype,
    OutputDriver::Eitype,
    OutputDriver::Ydotool,
];

/// Filter a configured `[output] driver_order` down to keystroke-capable
/// drivers, preserving relative order. Falls back to
/// `DEFAULT_KEYSTROKE_DRIVER_ORDER` when the configured order is absent or
/// names none of wtype/eitype/ydotool (e.g. `["dotool", "clipboard"]`),
/// since paste mode's keystroke step has nothing to run in that case.
fn resolve_keystroke_driver_order(configured: Option<&[OutputDriver]>) -> Vec<OutputDriver> {
    let filtered: Vec<OutputDriver> = configured
        .map(|order| {
            order
                .iter()
                .copied()
                .filter(|d| DEFAULT_KEYSTROKE_DRIVER_ORDER.contains(d))
                .collect()
        })
        .unwrap_or_default();

    if filtered.is_empty() {
        DEFAULT_KEYSTROKE_DRIVER_ORDER.to_vec()
    } else {
        filtered
    }
}

/// Parsed paste keystroke (modifiers + key)
#[derive(Debug, Clone)]
struct ParsedKeystroke {
    /// Modifier keys (e.g., ["ctrl"], ["shift"], ["ctrl", "shift"])
    modifiers: Vec<String>,
    /// The main key (e.g., "v", "insert")
    key: String,
}

impl ParsedKeystroke {
    /// Parse a keystroke string like "ctrl+v" or "shift+insert"
    fn parse(s: &str) -> Result<Self, String> {
        let parts: Vec<&str> = s.split('+').map(|p| p.trim()).collect();

        if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
            return Err("Invalid keystroke format".to_string());
        }

        if parts.len() == 1 {
            // Just a key, no modifiers
            return Ok(Self {
                modifiers: vec![],
                key: parts[0].to_lowercase(),
            });
        }

        // Last part is the key, rest are modifiers
        let key = parts.last().unwrap().to_lowercase();
        let modifiers: Vec<String> = parts[..parts.len() - 1]
            .iter()
            .map(|s| s.to_lowercase())
            .collect();

        Ok(Self { modifiers, key })
    }

    /// Convert to wtype arguments
    /// e.g., "ctrl+v" -> ["-M", "ctrl", "-k", "v", "-m", "ctrl"]
    fn to_wtype_args(&self) -> Vec<String> {
        let mut args = Vec::new();

        // Press modifiers
        for modifier in &self.modifiers {
            args.push("-M".to_string());
            args.push(modifier.clone());
        }

        // Tap the key
        args.push("-k".to_string());
        args.push(self.key.clone());

        // Release modifiers (reverse order)
        for modifier in self.modifiers.iter().rev() {
            args.push("-m".to_string());
            args.push(modifier.clone());
        }

        args
    }

    /// Convert to eitype arguments
    /// e.g., "ctrl+v" -> ["-M", "ctrl", "-k", "v"]
    fn to_eitype_args(&self) -> Vec<String> {
        let mut args = Vec::new();

        // Press modifiers
        for modifier in &self.modifiers {
            args.push("-M".to_string());
            args.push(modifier.clone());
        }

        // Tap the key
        args.push("-k".to_string());
        args.push(self.key.clone());

        args
    }

    /// Convert to ydotool key arguments using evdev codes
    /// e.g., "ctrl+v" -> ["29:1", "47:1", "47:0", "29:0"]
    fn to_ydotool_args(&self) -> Result<Vec<String>, String> {
        let mut args = Vec::new();

        // Get evdev codes for modifiers
        let modifier_codes: Vec<u16> = self
            .modifiers
            .iter()
            .map(|m| key_name_to_evdev(m))
            .collect::<Result<Vec<_>, _>>()?;

        // Get evdev code for main key
        let key_code = key_name_to_evdev(&self.key)?;

        // Press modifiers
        for code in &modifier_codes {
            args.push(format!("{}:1", code));
        }

        // Press and release the key
        args.push(format!("{}:1", key_code));
        args.push(format!("{}:0", key_code));

        // Release modifiers (reverse order)
        for code in modifier_codes.iter().rev() {
            args.push(format!("{}:0", code));
        }

        Ok(args)
    }
}

/// Convert a key name to its evdev code
fn key_name_to_evdev(name: &str) -> Result<u16, String> {
    match name.to_lowercase().as_str() {
        // Modifiers
        "ctrl" | "control" | "leftctrl" => Ok(29), // KEY_LEFTCTRL
        "rightctrl" => Ok(97),                     // KEY_RIGHTCTRL
        "shift" | "leftshift" => Ok(42),           // KEY_LEFTSHIFT
        "rightshift" => Ok(54),                    // KEY_RIGHTSHIFT
        "alt" | "leftalt" => Ok(56),               // KEY_LEFTALT
        "rightalt" | "altgr" => Ok(100),           // KEY_RIGHTALT
        "super" | "meta" | "leftmeta" | "win" => Ok(125), // KEY_LEFTMETA

        // Common keys
        "v" => Ok(47),                // KEY_V
        "insert" | "ins" => Ok(110),  // KEY_INSERT
        "enter" | "return" => Ok(28), // KEY_ENTER

        // Letters (for completeness)
        "a" => Ok(30),
        "b" => Ok(48),
        "c" => Ok(46),
        "d" => Ok(32),
        "e" => Ok(18),
        "f" => Ok(33),
        "g" => Ok(34),
        "h" => Ok(35),
        "i" => Ok(23),
        "j" => Ok(36),
        "k" => Ok(37),
        "l" => Ok(38),
        "m" => Ok(50),
        "n" => Ok(49),
        "o" => Ok(24),
        "p" => Ok(25),
        "q" => Ok(16),
        "r" => Ok(19),
        "s" => Ok(31),
        "t" => Ok(20),
        "u" => Ok(22),
        "w" => Ok(17),
        "x" => Ok(45),
        "y" => Ok(21),
        "z" => Ok(44),

        other => Err(format!("Unknown key: {}", other)),
    }
}

/// Clipboard content with MIME type for restoration
#[derive(Clone)]
pub struct ClipboardContent {
    pub data: Vec<u8>,
    pub mime_type: String,
}

impl std::fmt::Debug for ClipboardContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardContent")
            .field("mime_type", &self.mime_type)
            .field("data", &format!("[{} bytes]", self.data.len()))
            .finish()
    }
}

struct PendingClipboardRestore {
    generation: u64,
    original: ClipboardContent,
    handle: tokio::task::JoinHandle<()>,
}

struct ClipboardRestoreState {
    next_generation: u64,
    pending: Option<PendingClipboardRestore>,
}

/// Coordinates non-blocking, generation-tracked clipboard restoration across
/// consecutive paste operations.
///
/// When a paste finishes, restoration runs on a background task after
/// `restore_clipboard_delay_ms` so `PasteOutput::output` returns immediately
/// after the paste keystroke. If a second paste starts before the timer fires,
/// the pending task is cancelled and the true original clipboard is reused
/// without re-reading the temporary pasted transcript from the clipboard.
pub struct ClipboardRestoreCoordinator {
    state: Mutex<ClipboardRestoreState>,
}

impl ClipboardRestoreCoordinator {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(ClipboardRestoreState {
                next_generation: 0,
                pending: None,
            }),
        }
    }

    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<ClipboardRestoreCoordinator>> = OnceLock::new();
        GLOBAL
            .get_or_init(|| Arc::new(ClipboardRestoreCoordinator::new()))
            .clone()
    }

    /// Reuse an in-flight saved original clipboard (cancelling its restore
    /// timer), or fall back to reading the current clipboard via `read_fn`.
    pub async fn take_pending_or_read<F, Fut>(
        &self,
        read_fn: F,
    ) -> Result<Option<ClipboardContent>, OutputError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Option<ClipboardContent>, OutputError>>,
    {
        if let Some(pending) = self.state.lock().unwrap().pending.take() {
            pending.handle.abort();
            tracing::debug!("Reusing pending original clipboard from cancelled restore");
            return Ok(Some(pending.original));
        }
        read_fn().await
    }

    /// Cancel any pending background restore without restoring (for example
    /// when a focus failure rescues the transcript to the clipboard).
    pub fn cancel_pending(&self) {
        if let Some(pending) = self.state.lock().unwrap().pending.take() {
            pending.handle.abort();
        }
    }

    /// Schedule a non-blocking clipboard restoration after `delay`.
    pub fn schedule_restore<F, Fut>(
        self: &Arc<Self>,
        content: ClipboardContent,
        delay: Duration,
        restore_fn: F,
    ) where
        F: FnOnce(ClipboardContent) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut guard = self.state.lock().unwrap();
        if let Some(prev) = guard.pending.take() {
            prev.handle.abort();
        }
        guard.next_generation = guard.next_generation.wrapping_add(1);
        let generation = guard.next_generation;
        let coord = Arc::clone(self);
        let content_for_task = content.clone();

        let handle = tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let active = {
                let mut state = coord.state.lock().unwrap();
                if state
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.generation == generation)
                {
                    state.pending = None;
                    true
                } else {
                    false
                }
            };
            if active {
                restore_fn(content_for_task).await;
            }
        });

        guard.pending = Some(PendingClipboardRestore {
            generation,
            original: content,
            handle,
        });
    }
}

impl Default for ClipboardRestoreCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

struct PreparedPaste {
    text_to_paste: String,
    original_clipboard: Option<ClipboardContent>,
    copied_at: Option<Instant>,
}

/// Paste-based text output (clipboard + paste keystroke)
pub struct PasteOutput {
    /// Whether to send Enter key after output
    auto_submit: bool,
    /// Text to append after transcription (before auto_submit)
    append_text: Option<String>,
    /// Parsed paste keystroke
    keystroke: ParsedKeystroke,
    /// Delay between key events in milliseconds
    type_delay_ms: u32,
    /// Delay before pasting (after clipboard copy) in milliseconds
    pre_type_delay_ms: u32,
    /// Whether to restore clipboard content after paste
    restore_clipboard: bool,
    /// Delay after paste before restoring clipboard (milliseconds)
    restore_clipboard_delay_ms: u32,
    /// Order in which keystroke-capable drivers (wtype/eitype/ydotool) are
    /// tried for the paste keystroke and the auto-submit Enter. Derived from
    /// `[output] driver_order`; see [`resolve_keystroke_driver_order`].
    driver_order: Vec<OutputDriver>,
    /// Clipboard state pre-saved/pre-copied concurrently with focus recall.
    prepared: tokio::sync::Mutex<Option<PreparedPaste>>,
    /// Shared coordinator for non-blocking background clipboard restoration.
    restore_coordinator: Arc<ClipboardRestoreCoordinator>,
}

impl PasteOutput {
    /// Create a new paste output
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        auto_submit: bool,
        append_text: Option<String>,
        paste_keys: Option<String>,
        driver_order: Option<Vec<OutputDriver>>,
        type_delay_ms: u32,
        pre_type_delay_ms: u32,
        restore_clipboard: bool,
        restore_clipboard_delay_ms: u32,
    ) -> Self {
        let keystroke_str = paste_keys.as_deref().unwrap_or("ctrl+v");
        let keystroke = ParsedKeystroke::parse(keystroke_str).unwrap_or_else(|e| {
            tracing::warn!(
                "Invalid paste_keys '{}': {}, using ctrl+v",
                keystroke_str,
                e
            );
            ParsedKeystroke::parse("ctrl+v").unwrap()
        });

        tracing::debug!("Paste keystroke configured: {:?}", keystroke);

        let driver_order = resolve_keystroke_driver_order(driver_order.as_deref());
        tracing::debug!("Paste keystroke driver order: {:?}", driver_order);

        Self {
            auto_submit,
            append_text,
            keystroke,
            type_delay_ms,
            pre_type_delay_ms,
            restore_clipboard,
            restore_clipboard_delay_ms,
            driver_order,
            prepared: tokio::sync::Mutex::new(None),
            restore_coordinator: ClipboardRestoreCoordinator::global(),
        }
    }

    /// Format the exact string copied to clipboard (including optional append_text).
    fn format_text_to_paste(&self, text: &str) -> String {
        if let Some(ref append) = self.append_text {
            format!("{}{}", text, append)
        } else {
            text.to_string()
        }
    }

    /// Restore clipboard content using wl-copy (Wayland) or xclip (X11 fallback).
    async fn restore_clipboard_content_static(
        content: &ClipboardContent,
    ) -> Result<(), OutputError> {
        if EnvKey::WaylandDisplay.is_set() {
            match Self::restore_clipboard_wl_copy_static(content).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::debug!("wl-copy restore failed, trying xclip: {}", e);
                }
            }
        }
        Self::restore_clipboard_xclip_static(content).await
    }

    async fn restore_clipboard_wl_copy_static(
        content: &ClipboardContent,
    ) -> Result<(), OutputError> {
        let mut child = Command::new("wl-copy")
            .arg("--type")
            .arg(&content.mime_type)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    OutputError::WlCopyNotFound
                } else {
                    OutputError::InjectionFailed(e.to_string())
                }
            })?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(&content.data)
                .await
                .map_err(|e| OutputError::InjectionFailed(e.to_string()))?;
            drop(stdin);
        }

        let status = child
            .wait()
            .await
            .map_err(|e| OutputError::InjectionFailed(e.to_string()))?;

        if !status.success() {
            return Err(OutputError::InjectionFailed(
                "wl-copy exited with error during restore".to_string(),
            ));
        }

        Ok(())
    }

    async fn restore_clipboard_xclip_static(content: &ClipboardContent) -> Result<(), OutputError> {
        let mut child = Command::new("xclip")
            .args(["-selection", "clipboard"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    OutputError::XclipNotFound
                } else {
                    OutputError::InjectionFailed(e.to_string())
                }
            })?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(&content.data)
                .await
                .map_err(|e| OutputError::InjectionFailed(e.to_string()))?;
            drop(stdin);
        }

        let status = child
            .wait()
            .await
            .map_err(|e| OutputError::InjectionFailed(e.to_string()))?;

        if !status.success() {
            return Err(OutputError::InjectionFailed(
                "xclip exited with error during restore".to_string(),
            ));
        }

        Ok(())
    }

    /// Copy text to clipboard, dispatching by session type.
    ///
    /// Wayland sessions use `wl-copy`; X11 sessions use `xclip` (preferred)
    /// or `xsel` (fallback). Without this dispatch, X11 users see voxtype
    /// silently no-op on the clipboard (GitHub #346).
    async fn copy_to_clipboard(&self, text: &str) -> Result<(), OutputError> {
        if detect() == DisplaySession::X11 {
            return copy_to_x11_clipboard(text.as_bytes()).await;
        }

        // Spawn wl-copy with stdin pipe
        let mut child = Command::new("wl-copy")
            .arg("--type")
            .arg(super::clipboard::WL_COPY_TEXT_MIME)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    OutputError::WlCopyNotFound
                } else {
                    OutputError::InjectionFailed(e.to_string())
                }
            })?;

        // Write text to stdin
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .await
                .map_err(|e| OutputError::InjectionFailed(e.to_string()))?;

            // Close stdin to signal EOF
            drop(stdin);
        }

        // Wait for completion
        let status = child
            .wait()
            .await
            .map_err(|e| OutputError::InjectionFailed(e.to_string()))?;

        if !status.success() {
            return Err(OutputError::InjectionFailed(
                "wl-copy exited with error".to_string(),
            ));
        }

        Ok(())
    }

    /// Read current clipboard content using wl-paste (Wayland) or xclip (X11 fallback)
    async fn read_clipboard(&self) -> Result<Option<ClipboardContent>, OutputError> {
        // Try wl-paste first (Wayland)
        if EnvKey::WaylandDisplay.is_set() {
            match self.read_clipboard_wl_paste().await {
                Ok(content) => return Ok(content),
                Err(e) => {
                    tracing::debug!("wl-paste failed, trying xclip: {}", e);
                }
            }
        }

        // Fallback to xclip (X11)
        self.read_clipboard_xclip().await
    }

    /// Read clipboard using wl-paste
    async fn read_clipboard_wl_paste(&self) -> Result<Option<ClipboardContent>, OutputError> {
        // First, check if clipboard is empty by listing types
        let types_output = Command::new("wl-paste")
            .arg("--list-types")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    OutputError::WlPasteNotFound
                } else {
                    OutputError::InjectionFailed(e.to_string())
                }
            })?;

        if !types_output.status.success() {
            // Clipboard might be empty or error occurred
            let stderr = String::from_utf8_lossy(&types_output.stderr);
            tracing::debug!("wl-paste --list-types failed: {}", stderr);
            return Ok(None);
        }

        let types_str = String::from_utf8_lossy(&types_output.stdout);
        let mime_type = types_str
            .lines()
            .next()
            .unwrap_or("text/plain")
            .trim()
            .to_string();

        if mime_type.is_empty() {
            return Ok(None);
        }

        // Read the actual content
        let content_output = Command::new("wl-paste")
            .arg("--type")
            .arg(&mime_type)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| OutputError::InjectionFailed(e.to_string()))?;

        if !content_output.status.success() {
            let stderr = String::from_utf8_lossy(&content_output.stderr);
            tracing::debug!("wl-paste failed to read content: {}", stderr);
            return Ok(None);
        }

        const MAX_CLIPBOARD_SIZE: usize = 100 * 1024 * 1024; // 100 MB
        if content_output.stdout.len() > MAX_CLIPBOARD_SIZE {
            tracing::warn!(
                "Clipboard content too large ({} bytes), skipping restoration",
                content_output.stdout.len()
            );
            return Ok(None);
        }

        Ok(Some(ClipboardContent {
            data: content_output.stdout,
            mime_type,
        }))
    }

    /// Read clipboard using xclip (X11 fallback)
    async fn read_clipboard_xclip(&self) -> Result<Option<ClipboardContent>, OutputError> {
        // Check if DISPLAY is set (X11 environment)
        if !EnvKey::Display.is_set() {
            return Ok(None);
        }

        let output = Command::new("xclip")
            .args(["-selection", "clipboard", "-o"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    OutputError::XclipNotFound
                } else {
                    OutputError::InjectionFailed(e.to_string())
                }
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::debug!("xclip failed: {}", stderr);
            return Ok(None);
        }

        const MAX_CLIPBOARD_SIZE: usize = 100 * 1024 * 1024; // 100 MB
        if output.stdout.len() > MAX_CLIPBOARD_SIZE {
            tracing::warn!(
                "Clipboard content too large ({} bytes), skipping restoration",
                output.stdout.len()
            );
            return Ok(None);
        }

        // xclip doesn't provide MIME type, assume text/plain or infer from content
        let mime_type = if output.stdout.is_empty() {
            return Ok(None);
        } else {
            // Try to detect if it's text or binary
            match std::str::from_utf8(&output.stdout) {
                Ok(_) => "text/plain".to_string(),
                Err(_) => "application/octet-stream".to_string(),
            }
        };

        Ok(Some(ClipboardContent {
            data: output.stdout,
            mime_type,
        }))
    }

    /// Restore clipboard content using wl-copy or xclip
    #[allow(dead_code)]
    async fn restore_clipboard_content(
        &self,
        content: &ClipboardContent,
    ) -> Result<(), OutputError> {
        Self::restore_clipboard_content_static(content).await
    }

    /// Check if wtype is available
    /// Fast in-process PATH lookup so every paste does not fork `which`
    /// subprocesses between window recall and keystroke injection.
    fn binary_in_path(name: &str) -> bool {
        let Some(paths) = EnvKey::Path.get_os() else {
            return false;
        };
        std::env::split_paths(&paths).any(|dir| dir.join(name).is_file())
    }

    async fn is_wtype_available(&self) -> bool {
        Self::binary_in_path("wtype") && EnvKey::WaylandDisplay.is_set()
    }

    /// Check if eitype is available
    async fn is_eitype_available(&self) -> bool {
        Self::binary_in_path("eitype")
    }

    /// Check if ydotool is available (installed and daemon socket reachable)
    async fn is_ydotool_available(&self) -> bool {
        if !Self::binary_in_path("ydotool") {
            return false;
        }
        find_ydotool_socket().is_some()
    }

    /// Simulate paste keystroke using wtype
    async fn simulate_paste_wtype(&self) -> Result<(), OutputError> {
        let args = self.keystroke.to_wtype_args();
        tracing::debug!("Running: wtype {}", args.join(" "));

        let output = Command::new("wtype")
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    OutputError::WtypeNotFound
                } else {
                    OutputError::CtrlVFailed(e.to_string())
                }
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(OutputError::CtrlVFailed(format!(
                "wtype failed: {}",
                stderr
            )));
        }

        Ok(())
    }

    /// Simulate paste keystroke using eitype
    async fn simulate_paste_eitype(&self) -> Result<(), OutputError> {
        let args = self.keystroke.to_eitype_args();
        tracing::debug!("Running: eitype {}", args.join(" "));

        let output = Command::new("eitype")
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    OutputError::EitypeNotFound
                } else {
                    OutputError::CtrlVFailed(e.to_string())
                }
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(OutputError::CtrlVFailed(format!(
                "eitype failed: {}",
                stderr
            )));
        }

        Ok(())
    }

    /// Simulate paste keystroke using ydotool
    async fn simulate_paste_ydotool(&self) -> Result<(), OutputError> {
        let args = self.keystroke.to_ydotool_args().map_err(|e| {
            OutputError::CtrlVFailed(format!("Cannot convert keystroke for ydotool: {}", e))
        })?;

        let key_delay_ms = effective_ydotool_paste_delay_ms(self.type_delay_ms);
        tracing::debug!(
            "Running: ydotool key -d {} {}",
            key_delay_ms,
            args.join(" ")
        );

        let mut cmd = Command::new("ydotool");
        if let Some(socket) = find_ydotool_socket() {
            cmd.env_key(EnvKey::YdotoolSocket, socket);
        }
        cmd.arg("key").arg("-d").arg(key_delay_ms.to_string());

        let output = cmd
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    OutputError::YdotoolNotFound
                } else {
                    OutputError::CtrlVFailed(e.to_string())
                }
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);

            // Check for common errors
            if stderr.contains("socket") || stderr.contains("connect") || stderr.contains("daemon")
            {
                return Err(OutputError::YdotoolNotRunning);
            }

            return Err(OutputError::CtrlVFailed(stderr.to_string()));
        }

        Ok(())
    }

    /// Simulate paste keystroke, trying each driver in `self.driver_order`
    /// (derived from `[output] driver_order`, defaulting to
    /// wtype -> eitype -> ydotool) until one succeeds.
    async fn simulate_paste_keystroke(&self) -> Result<(), OutputError> {
        let mut tried = Vec::new();

        for driver in &self.driver_order {
            let (available, name) = match driver {
                OutputDriver::Wtype => (self.is_wtype_available().await, "wtype"),
                OutputDriver::Eitype => (self.is_eitype_available().await, "eitype"),
                OutputDriver::Ydotool => (self.is_ydotool_available().await, "ydotool"),
                // driver_order is pre-filtered to the three keystroke-capable
                // drivers above; nothing else can reach this loop.
                _ => continue,
            };

            if !available {
                continue;
            }
            tried.push(name);

            let result = match driver {
                OutputDriver::Wtype => self.simulate_paste_wtype().await,
                OutputDriver::Eitype => self.simulate_paste_eitype().await,
                OutputDriver::Ydotool => self.simulate_paste_ydotool().await,
                _ => unreachable!(),
            };

            match result {
                Ok(()) => {
                    tracing::debug!("Paste keystroke sent via {}", name);
                    return Ok(());
                }
                Err(e) => {
                    tracing::debug!("{} paste failed: {}", name, e);
                }
            }
        }

        Err(OutputError::CtrlVFailed(format!(
            "No keystroke tool available (tried {})",
            if tried.is_empty() {
                "none".to_string()
            } else {
                tried.join(", ")
            }
        )))
    }

    /// Send Enter key after paste, trying the same driver order as the paste
    /// keystroke itself.
    async fn send_enter(&self) -> Result<(), OutputError> {
        for driver in &self.driver_order {
            let available = match driver {
                OutputDriver::Wtype => self.is_wtype_available().await,
                OutputDriver::Eitype => self.is_eitype_available().await,
                OutputDriver::Ydotool => self.is_ydotool_available().await,
                _ => continue,
            };
            if !available {
                continue;
            }

            let output = match driver {
                OutputDriver::Wtype => {
                    Command::new("wtype")
                        .args(["-k", "Return"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::piped())
                        .output()
                        .await
                }
                OutputDriver::Eitype => {
                    Command::new("eitype")
                        .args(["-k", "return"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::piped())
                        .output()
                        .await
                }
                OutputDriver::Ydotool => {
                    let mut cmd = Command::new("ydotool");
                    if let Some(socket) = find_ydotool_socket() {
                        cmd.env_key(EnvKey::YdotoolSocket, socket);
                    }
                    cmd.args(["key", "28:1", "28:0"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::piped())
                        .output()
                        .await
                }
                _ => continue,
            };

            if let Ok(out) = output {
                if out.status.success() {
                    return Ok(());
                }
            }
        }

        // Best effort - don't fail the whole operation for Enter
        tracing::warn!("Failed to send Enter key");
        Ok(())
    }
}

#[async_trait::async_trait]
impl TextOutput for PasteOutput {
    async fn prepare_before_focus(&self, text: &str, allow_pre_copy: bool) {
        if text.is_empty() {
            return;
        }
        let text_to_paste = self.format_text_to_paste(text);
        let original_clipboard = if self.restore_clipboard {
            match self
                .restore_coordinator
                .take_pending_or_read(|| self.read_clipboard())
                .await
            {
                Ok(content) => content,
                Err(e) => {
                    tracing::warn!("Failed to read clipboard during pre-focus prepare: {}", e);
                    None
                }
            }
        } else {
            None
        };

        let copied_at = if allow_pre_copy {
            match self.copy_to_clipboard(&text_to_paste).await {
                Ok(()) => Some(Instant::now()),
                Err(e) => {
                    tracing::debug!("Pre-focus clipboard copy failed (will retry in output): {e}");
                    None
                }
            }
        } else {
            None
        };

        *self.prepared.lock().await = Some(PreparedPaste {
            text_to_paste,
            original_clipboard,
            copied_at,
        });
    }

    async fn cancel_prepared(&self) {
        *self.prepared.lock().await = None;
        self.restore_coordinator.cancel_pending();
    }

    async fn output(&self, text: &str) -> Result<(), OutputError> {
        if text.is_empty() {
            return Ok(());
        }

        // Prepare text with optional append
        let text_to_paste = self.format_text_to_paste(text);

        // Reuse clipboard state prepared concurrently with focus recall if it
        // matches this exact payload.
        let prepared = self
            .prepared
            .lock()
            .await
            .take()
            .filter(|p| p.text_to_paste == text_to_paste);

        let (original_clipboard, copied_at) = match prepared {
            Some(p) => (p.original_clipboard, p.copied_at),
            None => {
                let orig = if self.restore_clipboard {
                    match self
                        .restore_coordinator
                        .take_pending_or_read(|| self.read_clipboard())
                        .await
                    {
                        Ok(content) => {
                            if content.is_some() {
                                tracing::debug!("Saved clipboard content for restoration");
                            } else {
                                tracing::debug!("Clipboard was empty, nothing to restore");
                            }
                            content
                        }
                        Err(e) => {
                            tracing::warn!("Failed to read clipboard for restoration: {}", e);
                            None
                        }
                    }
                } else {
                    None
                };
                (orig, None)
            }
        };

        // Step 1: Copy to clipboard (unless already copied during focus recall)
        let copied_at = match copied_at {
            Some(ts) => ts,
            None => {
                self.copy_to_clipboard(&text_to_paste).await?;
                Instant::now()
            }
        };

        // Pre-paste delay to ensure clipboard is set before pasting, deducting
        // any settle time already elapsed while focus recall finished.
        let target_delay =
            Duration::from_millis(effective_pre_paste_delay_ms(self.pre_type_delay_ms) as u64);
        let remaining = target_delay.saturating_sub(copied_at.elapsed());
        if !remaining.is_zero() {
            tokio::time::sleep(remaining).await;
        }

        // Step 2: Simulate paste keystroke
        self.simulate_paste_keystroke().await?;

        // Send Enter key if configured
        if self.auto_submit {
            self.send_enter().await?;
        }

        // Schedule non-blocking clipboard restoration in the background so
        // callers return immediately after the paste keystroke lands.
        if let Some(content) = original_clipboard {
            let delay = Duration::from_millis(self.restore_clipboard_delay_ms as u64);
            self.restore_coordinator
                .schedule_restore(content, delay, |saved| async move {
                    match Self::restore_clipboard_content_static(&saved).await {
                        Ok(()) => {
                            tracing::debug!("Restored original clipboard content");
                        }
                        Err(e) => {
                            tracing::warn!("Failed to restore clipboard content: {}", e);
                        }
                    }
                });
        }

        tracing::info!(
            "Text pasted via clipboard + {} ({} chars)",
            self.keystroke.modifiers.join("+")
                + if !self.keystroke.modifiers.is_empty() {
                    "+"
                } else {
                    ""
                }
                + &self.keystroke.key,
            text.len()
        );
        Ok(())
    }

    async fn is_available(&self) -> bool {
        // Probe the appropriate clipboard tool for the active session.
        // Wayland needs wl-copy; X11 needs xclip or xsel.
        let session = detect();
        let clipboard_available = match session {
            DisplaySession::Wayland => Self::binary_in_path("wl-copy"),
            DisplaySession::X11 => Self::binary_in_path("xclip") || Self::binary_in_path("xsel"),
        };

        if !clipboard_available {
            tracing::debug!(
                "paste mode unavailable: no clipboard tool for {:?} session",
                session
            );
            return false;
        }

        // Check if any configured keystroke driver is available
        let mut any_keystroke = false;
        for driver in &self.driver_order {
            let ok = match driver {
                OutputDriver::Wtype => self.is_wtype_available().await,
                OutputDriver::Eitype => self.is_eitype_available().await,
                OutputDriver::Ydotool => self.is_ydotool_available().await,
                _ => false,
            };
            if ok {
                any_keystroke = true;
                break;
            }
        }

        if !any_keystroke {
            tracing::debug!(
                "paste mode unavailable: no keystroke tool available \
                (wtype needs WAYLAND_DISPLAY, eitype needs libei, ydotool needs daemon running)"
            );
            return false;
        }

        true
    }

    fn name(&self) -> &'static str {
        "paste (clipboard + keystroke)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_stores_restore_clipboard_fields() {
        let output = PasteOutput::new(false, None, None, None, 10, 100, true, 300);
        assert!(output.restore_clipboard);
        assert_eq!(output.restore_clipboard_delay_ms, 300);
    }

    #[test]
    fn test_new_defaults_restore_clipboard_disabled() {
        let output = PasteOutput::new(false, None, None, None, 10, 100, false, 200);
        assert!(!output.restore_clipboard);
        assert_eq!(output.restore_clipboard_delay_ms, 200);
    }

    #[test]
    fn test_driver_order_defaults_to_wtype_eitype_ydotool() {
        let output = PasteOutput::new(false, None, None, None, 10, 100, false, 200);
        assert_eq!(
            output.driver_order,
            vec![
                OutputDriver::Wtype,
                OutputDriver::Eitype,
                OutputDriver::Ydotool
            ]
        );
    }

    #[test]
    fn test_driver_order_honours_config_override() {
        // #750: ydotool sends real evdev keycodes and survives XWayland/RDP
        // keycode remapping that breaks wtype; a user who puts it first in
        // driver_order must have paste mode actually try it first.
        let output = PasteOutput::new(
            false,
            None,
            None,
            Some(vec![OutputDriver::Ydotool, OutputDriver::Wtype]),
            10,
            100,
            false,
            200,
        );
        assert_eq!(
            output.driver_order,
            vec![OutputDriver::Ydotool, OutputDriver::Wtype]
        );
    }

    #[test]
    fn test_driver_order_falls_back_when_config_has_no_keystroke_driver() {
        // A driver_order of e.g. ["dotool", "clipboard"] (valid for type
        // mode) names nothing paste mode can use for the keystroke step, so
        // it must fall back to the default rather than trying nothing.
        let output = PasteOutput::new(
            false,
            None,
            None,
            Some(vec![OutputDriver::Dotool, OutputDriver::Clipboard]),
            10,
            100,
            false,
            200,
        );
        assert_eq!(
            output.driver_order,
            vec![
                OutputDriver::Wtype,
                OutputDriver::Eitype,
                OutputDriver::Ydotool
            ]
        );
    }

    #[test]
    fn test_clipboard_content_debug_redacts_data() {
        let content = ClipboardContent {
            data: vec![1, 2, 3, 4, 5],
            mime_type: "text/plain".to_string(),
        };
        let debug_str = format!("{:?}", content);
        assert!(debug_str.contains("[5 bytes]"));
        assert!(debug_str.contains("text/plain"));
        assert!(!debug_str.contains("[1, 2, 3"));
    }
}
