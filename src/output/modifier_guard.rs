//! Detects whether any modifier key is currently held, to avoid wtype/dotool/
//! ydotool/eitype synthesizing keystrokes that the compositor interprets as
//! keybindings (e.g. user is still pressing Super+Ctrl when transcription
//! completes).
//!
//! Uses `EVIOCGKEY` (via `evdev::Device::get_key_state`) to take a passive
//! snapshot of currently-pressed keys without consuming events. Works on any
//! Wayland compositor or X11 because it bypasses the display server.
//!
//! Degrades gracefully when `/dev/input` is not readable (user not in the
//! `input` group, no keyboard devices present, or all devices return permission
//! errors): the guard becomes `Disabled` and `wait_for_release` returns
//! immediately so output proceeds as before.
//!
//! Re-enumerated on every output call so hotplug (Bluetooth keyboards plugged
//! in mid-session) is handled implicitly without needing inotify watchers in
//! the output path.

use evdev::{AttributeSet, Device, KeyCode as Key};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// Modifier keys whose presence we treat as "do not type yet". All of these
/// are routinely combined with letter keys to form compositor or application
/// keybindings.
const MODIFIER_KEYS: &[Key] = &[
    Key::KEY_LEFTCTRL,
    Key::KEY_RIGHTCTRL,
    Key::KEY_LEFTALT,
    Key::KEY_RIGHTALT,
    Key::KEY_LEFTSHIFT,
    Key::KEY_RIGHTSHIFT,
    Key::KEY_LEFTMETA,
    Key::KEY_RIGHTMETA,
];

/// Decide whether the cached `/dev/input` keyboard set needs to be rescanned.
///
/// Reusing open evdev descriptors avoids opening dozens of `/dev/input/event*`
/// devices on every dictation while still picking up USB/Bluetooth hotplug
/// immediately whenever `/dev/input`'s mtime advances or an ioctl fails.
pub fn should_rescan_devices(
    populated: bool,
    cached_mtime: Option<SystemTime>,
    current_mtime: Option<SystemTime>,
    had_error: bool,
) -> bool {
    if !populated || had_error {
        return true;
    }
    match (cached_mtime, current_mtime) {
        (Some(a), Some(b)) => a != b,
        _ => true,
    }
}

struct CachedKeyboards {
    mtime: Option<SystemTime>,
    devices: Vec<Device>,
}

static CACHED_KEYBOARDS: Mutex<Option<CachedKeyboards>> = Mutex::new(None);

fn dev_input_mtime() -> Option<SystemTime> {
    std::fs::metadata("/dev/input")
        .ok()
        .and_then(|m| m.modified().ok())
}

fn scan_keyboard_devices() -> Vec<Device> {
    let entries = match std::fs::read_dir("/dev/input") {
        Ok(e) => e,
        Err(e) => {
            tracing::debug!(
                error = %e,
                "modifier_guard: /dev/input not readable, disabling \
                 (likely missing 'input' group membership)"
            );
            return Vec::new();
        }
    };

    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let path: PathBuf = entry.path();
        let is_event_device = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.starts_with("event"))
            .unwrap_or(false);
        if !is_event_device {
            continue;
        }

        // Per-device permission errors are common (e.g. some event nodes
        // are owned by other groups); skip silently.
        let Ok(device) = Device::open(&path) else {
            continue;
        };

        let is_keyboard = device
            .supported_keys()
            .map(|keys| {
                keys.contains(Key::KEY_A)
                    && keys.contains(Key::KEY_Z)
                    && keys.contains(Key::KEY_ENTER)
            })
            .unwrap_or(false);
        if is_keyboard {
            devices.push(device);
        }
    }
    devices
}

/// Snapshot-based modifier-state checker.
pub enum ModifierGuard {
    /// At least one keyboard event device is readable; modifier checks are live.
    Active { devices: Vec<Device> },
    /// Process-wide cached keyboard pool refreshed only on `/dev/input` mtime
    /// changes (hotplug) or ioctl errors.
    Cached,
    /// No readable keyboard devices (typically: user not in the `input` group).
    /// All checks short-circuit to "no modifier held" so output proceeds.
    Disabled,
}

impl Default for ModifierGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl ModifierGuard {
    /// Probe `/dev/input/event*` and open every device that looks like a
    /// keyboard. Permission errors are silently downgraded to `Disabled` so
    /// that users without `input` group membership get the same behavior they
    /// had before this feature existed.
    pub fn new() -> Self {
        let devices = scan_keyboard_devices();
        if devices.is_empty() {
            tracing::debug!("modifier_guard: no readable keyboard devices, disabling");
            Self::Disabled
        } else {
            tracing::debug!(
                count = devices.len(),
                "modifier_guard: tracking keyboard device(s)"
            );
            Self::Active { devices }
        }
    }

    /// Return a modifier guard backed by the process-wide cached keyboard
    /// descriptors, avoiding a full `/dev/input` scan on every dictation when
    /// no input devices were added or removed.
    pub fn cached() -> Self {
        let current_mtime = dev_input_mtime();
        let mut cache = CACHED_KEYBOARDS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let needs_scan = should_rescan_devices(
            cache.is_some(),
            cache.as_ref().and_then(|c| c.mtime),
            current_mtime,
            false,
        );
        if needs_scan {
            let devices = scan_keyboard_devices();
            tracing::debug!(
                count = devices.len(),
                "modifier_guard: refreshed cached keyboard device(s)"
            );
            *cache = Some(CachedKeyboards {
                mtime: current_mtime,
                devices,
            });
        }
        if cache.as_ref().is_some_and(|c| !c.devices.is_empty()) {
            Self::Cached
        } else {
            Self::Disabled
        }
    }

    /// Returns `true` if any modifier key is currently held on any tracked
    /// keyboard. Always returns `false` when `Disabled`.
    pub fn any_modifier_held(&mut self) -> bool {
        match self {
            Self::Disabled => false,
            Self::Active { devices } => {
                for device in devices.iter_mut() {
                    let state: AttributeSet<Key> = match device.get_key_state() {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    if MODIFIER_KEYS.iter().any(|k| state.contains(*k)) {
                        return true;
                    }
                }
                false
            }
            Self::Cached => {
                let mut cache = CACHED_KEYBOARDS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut had_error = false;
                if let Some(entry) = cache.as_mut() {
                    for device in entry.devices.iter_mut() {
                        match device.get_key_state() {
                            Ok(state) => {
                                if MODIFIER_KEYS.iter().any(|k| state.contains(*k)) {
                                    return true;
                                }
                            }
                            Err(_) => {
                                had_error = true;
                            }
                        }
                    }
                }
                if had_error {
                    let current_mtime = dev_input_mtime();
                    let devices = scan_keyboard_devices();
                    let mut held = false;
                    for device in &devices {
                        if let Ok(state) = device.get_key_state() {
                            if MODIFIER_KEYS.iter().any(|k| state.contains(*k)) {
                                held = true;
                                break;
                            }
                        }
                    }
                    *cache = Some(CachedKeyboards {
                        mtime: current_mtime,
                        devices,
                    });
                    return held;
                }
                false
            }
        }
    }

    /// Block until no modifier is held, or until `timeout` elapses. Returns
    /// `Ok(())` on clear release (or immediately when `Disabled`), and
    /// `Err(Timeout)` if modifiers were still held when the timeout expired.
    pub async fn wait_for_release(&mut self, timeout: Duration) -> Result<(), Timeout> {
        if matches!(self, Self::Disabled) {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        let poll = Duration::from_millis(15);
        while self.any_modifier_held() {
            if Instant::now() >= deadline {
                return Err(Timeout);
            }
            tokio::time::sleep(poll).await;
        }
        Ok(())
    }
}

/// Returned when `wait_for_release` gives up because modifiers were still held
/// past the configured timeout.
#[derive(Debug, Clone, Copy)]
pub struct Timeout;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_guard_returns_immediately() {
        let mut guard = ModifierGuard::Disabled;
        let start = Instant::now();
        let res = guard.wait_for_release(Duration::from_secs(60)).await;
        assert!(res.is_ok());
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "Disabled guard should not actually wait"
        );
    }

    #[tokio::test]
    async fn disabled_guard_reports_no_modifier_held() {
        let mut guard = ModifierGuard::Disabled;
        assert!(!guard.any_modifier_held());
    }

    #[test]
    fn new_does_not_panic_without_permission() {
        // Whether or not /dev/input is readable in the test environment, this
        // must produce a usable guard rather than panicking. The test runner
        // is typically not in the 'input' group, so we expect Disabled.
        let _ = ModifierGuard::new();
    }
}
