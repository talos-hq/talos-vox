//! Hyprland: `hyprctl activewindow -j`.

use serde::Deserialize;

use super::{non_empty_str, run, AppContext, FocusProbe};

pub(super) struct Hyprland;

impl FocusProbe for Hyprland {
    fn name(&self) -> &'static str {
        "hyprland"
    }

    fn snapshot(&self) -> Option<AppContext> {
        parse(&run("hyprctl", &["activewindow", "-j"])?)
    }
}

#[derive(Deserialize)]
struct HyprlandActiveWindow {
    class: Option<String>,
    #[serde(rename = "initialClass")]
    initial_class: Option<String>,
    title: Option<String>,
}

/// Parse `hyprctl activewindow -j`. An empty workspace answers `{}`.
pub(super) fn parse(json: &str) -> Option<AppContext> {
    let window: HyprlandActiveWindow = serde_json::from_str(json).ok()?;
    let app_id = non_empty_str(window.class).or_else(|| non_empty_str(window.initial_class))?;
    Some(AppContext {
        app_id,
        title: non_empty_str(window.title),
        source: "hyprland",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_window() {
        let json = r#"{"address":"0x5","class":"firefox","title":"Inbox - Mail","initialClass":"firefox","pid":42}"#;
        assert_eq!(
            parse(json),
            Some(AppContext {
                app_id: "firefox".into(),
                title: Some("Inbox - Mail".into()),
                source: "hyprland"
            })
        );
    }

    #[test]
    fn empty_workspace_and_garbage() {
        assert_eq!(parse("{}"), None);
        assert_eq!(parse("Invalid"), None);
        // class blank (some XWayland windows) falls back to initialClass
        let json = r#"{"class":"","initialClass":"steam","title":""}"#;
        let ctx = parse(json).unwrap();
        assert_eq!(ctx.app_id, "steam");
        assert_eq!(ctx.title, None);
    }
}
