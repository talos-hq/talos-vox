//! KWin reuses script ids, so `/Scripting/Script<id>` can belong to another
//! client's script. Starting ours there ran theirs instead, and on Plasma 6.7
//! click-to-focus failed with `FileError: Could not open /dev/null`, aborting
//! dictation output.
//!
//! The fake KWin below follows KWin's own `scripting.cpp`: `loadScript`
//! numbers a script `scripts.size()`, unloading drops it from that list,
//! registering a D-Bus object on a path that is already taken quietly fails,
//! and a script whose file reads back empty deletes itself when run. One
//! simplification: unloading takes effect at once, where KWin's
//! `deleteLater` lets the script hold its id and path a moment longer.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use voxtype::output::click::{load_and_start_kwin_script, LoadedKwinScript};
use zbus::object_server::ObjectServer;

#[derive(Clone)]
struct LoadedScript {
    plugin: String,
    path: String,
    running: bool,
    /// The D-Bus object path this script registered, if it got one.
    object: Option<String>,
}

#[derive(Default)]
struct KwinState {
    scripts: Vec<LoadedScript>,
    /// Plugins whose script body actually ran, in order.
    ran: Vec<String>,
}

type Shared = Arc<Mutex<KwinState>>;

/// Drop a script from KWin's list and, like Qt on destruction, unregister
/// the object path it owns (never one that belongs to another script).
async fn delete_script(state: &Shared, server: &ObjectServer, plugin: &str) -> bool {
    let removed = {
        let mut state = state.lock().unwrap();
        let index = state.scripts.iter().position(|s| s.plugin == plugin);
        index.map(|i| state.scripts.remove(i))
    };
    let Some(removed) = removed else {
        return false;
    };
    if let Some(object) = removed.object {
        let _ = server.remove::<FakeScript, _>(object.as_str()).await;
    }
    true
}

struct FakeScripting {
    state: Shared,
}

#[zbus::interface(name = "org.kde.kwin.Scripting")]
impl FakeScripting {
    #[zbus(name = "loadScript")]
    async fn load_script(
        &self,
        path: String,
        plugin: String,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> i32 {
        let id = {
            let mut state = self.state.lock().unwrap();
            if state.scripts.iter().any(|s| s.plugin == plugin) {
                return -1;
            }
            // scripting.cpp: `const int id = scripts.size();`
            let id = state.scripts.len() as i32;
            state.scripts.push(LoadedScript {
                plugin: plugin.clone(),
                path,
                running: false,
                object: None,
            });
            id
        };
        // Like QDBusConnection::registerObject: a taken path keeps its owner.
        let object = format!("/Scripting/Script{id}");
        let registered = server
            .at(
                object.as_str(),
                FakeScript {
                    state: self.state.clone(),
                    plugin: plugin.clone(),
                },
            )
            .await
            .unwrap_or(false);
        if registered {
            let mut state = self.state.lock().unwrap();
            if let Some(s) = state.scripts.iter_mut().find(|s| s.plugin == plugin) {
                s.object = Some(object);
            }
        }
        id
    }

    #[zbus(name = "unloadScript")]
    async fn unload_script(
        &self,
        plugin: String,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> bool {
        delete_script(&self.state, server, &plugin).await
    }
}

struct FakeScript {
    state: Shared,
    plugin: String,
}

#[zbus::interface(name = "org.kde.kwin.Script")]
impl FakeScript {
    /// `Script::run`: read the file; an empty or unreadable one (readAll()
    /// gives a null QByteArray for /dev/null too) deletes the script and
    /// replies FileError.
    #[zbus(name = "run")]
    async fn run(&self, #[zbus(object_server)] server: &ObjectServer) -> zbus::fdo::Result<()> {
        let path = {
            let mut state = self.state.lock().unwrap();
            let Some(script) = state.scripts.iter_mut().find(|s| s.plugin == self.plugin) else {
                return Ok(());
            };
            if script.running {
                return Ok(());
            }
            let path = script.path.clone();
            if !std::fs::read(&path).unwrap_or_default().is_empty() {
                script.running = true;
                state.ran.push(self.plugin.clone());
                return Ok(());
            }
            path
        };
        delete_script(&self.state, server, &self.plugin).await;
        Err(zbus::fdo::Error::Failed(format!("Could not open {path}")))
    }
}

/// A private session bus, killed on drop.
struct PrivateBus {
    child: Child,
    address: String,
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn private_bus() -> Option<PrivateBus> {
    let mut child = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut line = String::new();
    BufReader::new(child.stdout.take()?)
        .read_line(&mut line)
        .ok()?;
    Some(PrivateBus {
        child,
        address: line.trim().to_string(),
    })
}

/// A fake KWin on a private bus, plus a client connection to it.
async fn fake_kwin(bus: &PrivateBus) -> (Shared, zbus::Connection, zbus::Connection) {
    let state: Shared = Arc::default();
    let kwin = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.kde.KWin")
        .unwrap()
        .serve_at(
            "/Scripting",
            FakeScripting {
                state: state.clone(),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    (state, kwin, client)
}

async fn scripting(client: &zbus::Connection) -> zbus::Proxy<'static> {
    zbus::Proxy::new(
        client,
        "org.kde.KWin",
        "/Scripting",
        "org.kde.kwin.Scripting",
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn our_script_runs_even_when_kwin_reuses_a_live_scripts_id() {
    let Some(bus) = private_bus() else {
        eprintln!("skipping: dbus-daemon is not available");
        return;
    };
    let (state, _kwin, client) = fake_kwin(&bus).await;
    let scripting = scripting(&client).await;

    let dir = tempfile::tempdir().unwrap();
    let other_a = dir.path().join("other-a.js");
    std::fs::write(&other_a, "// another desktop tool\n").unwrap();
    let ours = dir.path().join("voxtype-focus.js");
    std::fs::write(&ours, "workspace.activeWindow = w;\n").unwrap();

    // Another tool holds two scripts, the second loaded from /dev/null, then
    // unloads the first: KWin now holds one script, Script1.
    let a: i32 = scripting
        .call("loadScript", &(other_a.to_str().unwrap(), "other-a"))
        .await
        .unwrap();
    let b: i32 = scripting
        .call("loadScript", &("/dev/null", "other-b"))
        .await
        .unwrap();
    assert_eq!((a, b), (0, 1));
    let unloaded: bool = scripting.call("unloadScript", &("other-a",)).await.unwrap();
    assert!(unloaded);

    // Ours is numbered 1 too, and /Scripting/Script1 is still other-b's.
    let loaded = load_and_start_kwin_script(&client, &ours, "voxtype-focus")
        .await
        .expect("starting our script must not fail");

    // The load that landed on Script1 stays as an unrun filler; ours is
    // loaded again and gets an id of its own.
    assert_eq!(loaded.plugin, "voxtype-focus-1");
    assert_eq!(loaded.fillers, vec!["voxtype-focus".to_string()]);
    {
        let state = state.lock().unwrap();
        assert_eq!(
            state.ran,
            vec!["voxtype-focus-1".to_string()],
            "only ours runs"
        );
        assert!(
            state.scripts.iter().any(|s| s.plugin == "other-b"),
            "the other client's script must survive"
        );
    }

    for plugin in loaded.plugins() {
        let unloaded: bool = scripting.call("unloadScript", &(plugin,)).await.unwrap();
        assert!(unloaded, "{plugin} was left loaded");
    }
    let state = state.lock().unwrap();
    let left: Vec<_> = state.scripts.iter().map(|s| s.plugin.as_str()).collect();
    assert_eq!(left, vec!["other-b"]);
}

#[tokio::test]
async fn a_fresh_script_id_is_run_with_no_fillers() {
    let Some(bus) = private_bus() else {
        eprintln!("skipping: dbus-daemon is not available");
        return;
    };
    let (state, _kwin, client) = fake_kwin(&bus).await;
    let dir = tempfile::tempdir().unwrap();
    let ours = dir.path().join("voxtype-focus.js");
    std::fs::write(&ours, "workspace.activeWindow = w;\n").unwrap();

    let result = load_and_start_kwin_script(&client, &ours, "voxtype-focus").await;

    assert_eq!(
        result,
        Ok(LoadedKwinScript {
            plugin: "voxtype-focus".to_string(),
            fillers: Vec::new(),
        })
    );
    assert_eq!(state.lock().unwrap().ran, vec!["voxtype-focus".to_string()]);
}

#[tokio::test]
async fn a_script_that_fails_to_run_leaves_nothing_loaded() {
    let Some(bus) = private_bus() else {
        eprintln!("skipping: dbus-daemon is not available");
        return;
    };
    let (state, _kwin, client) = fake_kwin(&bus).await;
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.js");
    std::fs::write(&empty, "").unwrap();

    let result = load_and_start_kwin_script(&client, &empty, "voxtype-focus").await;

    assert!(
        matches!(&result, Err(e) if e.contains("Could not open")),
        "{result:?}"
    );
    assert!(state.lock().unwrap().scripts.is_empty());
}

#[test]
fn script_nodes_are_read_from_introspection() {
    let xml = r#"<node><interface name="org.kde.kwin.Scripting"/>
        <node name="Script0"/><node name="Script12"/><node name="Scriptx"/><node name="Other"/></node>"#;
    assert_eq!(
        voxtype::output::click::kwin_script_nodes(xml),
        vec!["Script0".to_string(), "Script12".to_string()]
    );
}

struct Ping {
    tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

#[zbus::interface(name = "org.voxtype.TestPing")]
impl Ping {
    #[zbus(name = "ping")]
    fn ping(&self) {
        if let Some(tx) = self.tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }
}

/// Against the real compositor: make KWin reuse a live script's id with two
/// throwaway scripts, then check ours still runs and the other survives.
/// Needs a Plasma session:
/// `soldr cargo test --test kwin_script_id_reuse -- --ignored`.
#[tokio::test]
#[ignore = "needs a running KWin on the session bus"]
async fn live_kwin_runs_our_script_when_its_id_is_reused() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let conn = zbus::connection::Builder::session()
        .unwrap()
        .serve_at(
            "/org/voxtype/TestPing",
            Ping {
                tx: Mutex::new(Some(tx)),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let bus_name = conn.unique_name().unwrap().to_string();
    let scripting = scripting(&conn).await;

    let dir = tempfile::tempdir().unwrap();
    let filler = dir.path().join("filler.js");
    std::fs::write(&filler, "// filler\n").unwrap();
    let pid = std::process::id();
    let live_nodes = || async {
        let xml: String = zbus::fdo::IntrospectableProxy::builder(&conn)
            .destination("org.kde.KWin")
            .unwrap()
            .path("/Scripting")
            .unwrap()
            .build()
            .await
            .unwrap()
            .introspect()
            .await
            .unwrap();
        voxtype::output::click::kwin_script_nodes(&xml)
    };
    // Other clients' scripts may already hold the ids handed out next, so
    // load throwaway scripts until one, `b`, gets an id whose object it owns.
    let a = format!("voxtype-test-a-{pid}");
    let _: i32 = scripting
        .call("loadScript", &(filler.to_str().unwrap(), a.as_str()))
        .await
        .unwrap();
    let mut pads = Vec::new();
    let b = loop {
        let before = live_nodes().await;
        let name = format!("voxtype-test-b{}-{pid}", pads.len());
        let id: i32 = scripting
            .call("loadScript", &(filler.to_str().unwrap(), name.as_str()))
            .await
            .unwrap();
        if !before.contains(&format!("Script{id}")) {
            eprintln!("throwaway script {name} owns Script{id}");
            break name;
        }
        assert!(pads.len() < 32, "KWin never handed out a free id");
        pads.push(name);
    };
    // Dropping `a` (and running nothing) makes KWin hand out b's id next.
    let _: bool = scripting
        .call("unloadScript", &(a.as_str(),))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let ours = dir.path().join("ping.js");
    std::fs::write(
        &ours,
        format!(
            "callDBus(\"{bus_name}\", \"/org/voxtype/TestPing\", \"org.voxtype.TestPing\", \"ping\");\n"
        ),
    )
    .unwrap();
    let plugin = format!("voxtype-test-ours-{pid}");
    let result = load_and_start_kwin_script(&conn, &ours, &plugin).await;
    let pinged = tokio::time::timeout(std::time::Duration::from_secs(3), rx).await;
    let b_alive: bool = scripting
        .call("isScriptLoaded", &(b.as_str(),))
        .await
        .unwrap();

    eprintln!("load_and_start_kwin_script -> {result:?}");
    for p in pads.iter().chain([&b]) {
        let _: Result<bool, _> = scripting.call("unloadScript", &(p.as_str(),)).await;
    }
    if let Ok(loaded) = &result {
        for p in loaded.plugins() {
            let _: Result<bool, _> = scripting.call("unloadScript", &(p,)).await;
        }
    }
    let loaded = result.expect("starting our script must not fail");
    assert!(matches!(pinged, Ok(Ok(()))), "our script never ran");
    assert!(b_alive, "the other script must survive");
    // Other clients load and unload scripts too, so KWin may already have
    // moved past b's id; either way only our script may run.
    eprintln!("fillers needed: {}", loaded.fillers.len());
}
