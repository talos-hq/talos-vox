//! Sway: the focused node of `swaymsg -t get_tree`.

use serde::Deserialize;

use super::{non_empty_str, run, AppContext, FocusProbe};

pub(super) struct Sway;

impl FocusProbe for Sway {
    fn name(&self) -> &'static str {
        "sway"
    }

    fn snapshot(&self) -> Option<AppContext> {
        parse(&run("swaymsg", &["-t", "get_tree", "-r"])?)
    }
}

#[derive(Deserialize)]
struct SwayWindowProperties {
    class: Option<String>,
}

#[derive(Deserialize)]
struct SwayNode {
    #[serde(default)]
    focused: bool,
    app_id: Option<String>,
    name: Option<String>,
    window_properties: Option<SwayWindowProperties>,
    #[serde(default)]
    nodes: Vec<SwayNode>,
    #[serde(default)]
    floating_nodes: Vec<SwayNode>,
}

impl SwayNode {
    fn focused(&self) -> Option<&Self> {
        if self.focused {
            return Some(self);
        }
        self.nodes
            .iter()
            .chain(self.floating_nodes.iter())
            .find_map(Self::focused)
    }
}

/// Parse `swaymsg -t get_tree`: the focused leaf's `app_id` (Wayland) or
/// `window_properties.class` (Xwayland).
pub(super) fn parse(json: &str) -> Option<AppContext> {
    let tree: SwayNode = serde_json::from_str(json).ok()?;
    let node = tree.focused()?;
    let app_id = non_empty_str(node.app_id.clone())
        .or_else(|| non_empty_str(node.window_properties.as_ref()?.class.clone()))?;
    Some(AppContext {
        app_id,
        title: non_empty_str(node.name.clone()),
        source: "sway",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focused_wayland_and_xwayland_nodes() {
        let tree = r#"{"focused":false,"nodes":[{"focused":false,"nodes":[
            {"focused":false,"app_id":"foot","name":"shell","nodes":[]},
            {"focused":false,"nodes":[],"floating_nodes":[
                {"focused":true,"app_id":"org.gnome.Nautilus","name":"Files","nodes":[]}
            ]}
        ]}]}"#;
        let ctx = parse(tree).unwrap();
        assert_eq!(ctx.app_id, "org.gnome.Nautilus");
        assert_eq!(ctx.title.as_deref(), Some("Files"));
        assert_eq!(ctx.source, "sway");

        let xwayland = r#"{"focused":false,"nodes":[
            {"focused":true,"app_id":null,"name":"Slack","window_properties":{"class":"Slack"},"nodes":[]}
        ]}"#;
        assert_eq!(parse(xwayland).unwrap().app_id, "Slack");
    }

    #[test]
    fn nothing_focused() {
        assert_eq!(parse(r#"{"focused":false,"nodes":[]}"#), None);
        // A focused workspace (no app) is not an app.
        assert_eq!(
            parse(r#"{"focused":false,"nodes":[{"focused":true,"name":"1","nodes":[]}]}"#),
            None
        );
    }
}
