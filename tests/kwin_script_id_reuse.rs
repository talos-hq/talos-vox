//! KWin reuses script ids, so `/Scripting/Script<id>` can belong to another
//! client's script. Starting ours there ran theirs instead, and on Plasma 6.7
//! click-to-focus failed with `FileError: Could not open /dev/null`, aborting
//! dictation output.
//!
//! The fake KWin below follows KWin's own `scripting.cpp`: `loadScript`
//! numbers a script `scripts.size()`, unloading drops it from that list, and
//! registering a D-Bus object on a path that is already taken quietly fails.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use zbus::object_server::ObjectServer;

#[derive(Clone)]
struct LoadedScript {
    plugin: String,
    path: String,
    running: bool,
}

#[derive(Default)]
struct KwinState {
    scripts: Vec<LoadedScript>,
    /// Plugins whose script body actually ran, in order.
    ran: Vec<String>,
}

type Shared = Arc<Mutex<KwinState>>;

/// What `Script::run` does: read the file, refuse an empty or unreadable one.
fn run_script(state: &Shared, plugin: &str) -> zbus::fdo::Result<()> {
    let mut state = state.lock().unwrap();
    let Some(script) = state.scripts.iter_mut().find(|s| s.plugin == plugin) else {
        return Ok(());
    };
    if script.running {
        return Ok(());
    }
    let body = std::fs::read(&script.path).unwrap_or_default();
    if body.is_empty() {
        // KWin treats readAll()'s null QByteArray (also what /dev/null gives)
        // as a file it could not open.
        return Err(zbus::fdo::Error::Failed(format!(
            "Could not open {}",
            script.path
        )));
    }
    script.running = true;
    let plugin = script.plugin.clone();
    state.ran.push(plugin);
    Ok(())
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
            let id = state.scripts.len() as i32;
            state.scripts.push(LoadedScript {
                plugin: plugin.clone(),
                path,
                running: false,
            });
            id
        };
        // Like QDBusConnection::registerObject: a taken path keeps its owner.
        let _ = server
            .at(
                format!("/Scripting/Script{id}"),
                FakeScript {
                    state: self.state.clone(),
                    plugin,
                },
            )
            .await;
        id
    }

    #[zbus(name = "unloadScript")]
    async fn unload_script(&self, plugin: String) -> bool {
        let mut state = self.state.lock().unwrap();
        let before = state.scripts.len();
        state.scripts.retain(|s| s.plugin != plugin);
        state.scripts.len() != before
    }

    #[zbus(name = "start")]
    async fn start(&self) {
        let plugins: Vec<String> = {
            let state = self.state.lock().unwrap();
            state.scripts.iter().map(|s| s.plugin.clone()).collect()
        };
        for plugin in plugins {
            let _ = run_script(&self.state, &plugin);
        }
    }
}

struct FakeScript {
    state: Shared,
    plugin: String,
}

#[zbus::interface(name = "org.kde.kwin.Script")]
impl FakeScript {
    #[zbus(name = "run")]
    async fn run(&self) -> zbus::fdo::Result<()> {
        run_script(&self.state, &self.plugin)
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

#[tokio::test]
async fn our_script_runs_even_when_kwin_reuses_a_live_scripts_id() {
    let Some(bus) = private_bus() else {
        eprintln!("skipping: dbus-daemon is not available");
        return;
    };
    let state: Shared = Arc::default();
    let _kwin = zbus::connection::Builder::address(bus.address.as_str())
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

    let dir = tempfile::tempdir().unwrap();
    let other_a = dir.path().join("other-a.js");
    std::fs::write(&other_a, "// another desktop tool\n").unwrap();
    let ours = dir.path().join("voxtype-focus.js");
    std::fs::write(&ours, "workspace.activeWindow = w;\n").unwrap();

    // Another tool holds two scripts, the second loaded from /dev/null, then
    // unloads the first: KWin now holds one script, Script1.
    let scripting = zbus::Proxy::new(
        &client,
        "org.kde.KWin",
        "/Scripting",
        "org.kde.kwin.Scripting",
    )
    .await
    .unwrap();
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
    let result =
        voxtype::output::click::load_and_start_kwin_script(&client, &ours, "voxtype-focus").await;

    assert_eq!(
        result,
        Ok(voxtype::output::click::KwinStart::StartAll),
        "starting our script must not fail"
    );
    let ran = state.lock().unwrap().ran.clone();
    assert_eq!(
        ran,
        vec!["voxtype-focus".to_string()],
        "only our script runs"
    );
}

#[tokio::test]
async fn a_fresh_script_id_is_run_through_its_own_object() {
    let Some(bus) = private_bus() else {
        eprintln!("skipping: dbus-daemon is not available");
        return;
    };
    let state: Shared = Arc::default();
    let _kwin = zbus::connection::Builder::address(bus.address.as_str())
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
    let dir = tempfile::tempdir().unwrap();
    let ours = dir.path().join("voxtype-focus.js");
    std::fs::write(&ours, "workspace.activeWindow = w;\n").unwrap();

    let result =
        voxtype::output::click::load_and_start_kwin_script(&client, &ours, "voxtype-focus").await;

    assert_eq!(result, Ok(voxtype::output::click::KwinStart::Run));
    assert_eq!(state.lock().unwrap().ran, vec!["voxtype-focus".to_string()]);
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
/// throwaway scripts, then check ours still runs. Needs a Plasma session:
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
    let scripting = zbus::Proxy::new(
        &conn,
        "org.kde.KWin",
        "/Scripting",
        "org.kde.kwin.Scripting",
    )
    .await
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let filler = dir.path().join("filler.js");
    std::fs::write(&filler, "// filler\n").unwrap();
    let pid = std::process::id();
    let (a, b) = (
        format!("voxtype-test-a-{pid}"),
        format!("voxtype-test-b-{pid}"),
    );
    let id_a: i32 = scripting
        .call("loadScript", &(filler.to_str().unwrap(), a.as_str()))
        .await
        .unwrap();
    let id_b: i32 = scripting
        .call("loadScript", &(filler.to_str().unwrap(), b.as_str()))
        .await
        .unwrap();
    eprintln!("throwaway scripts got ids {id_a} and {id_b}");
    // Dropping `a` (and running nothing) leaves `b` holding the next id.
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
    let result = voxtype::output::click::load_and_start_kwin_script(&conn, &ours, &plugin).await;
    let pinged = tokio::time::timeout(std::time::Duration::from_secs(3), rx).await;

    for p in [b.as_str(), plugin.as_str()] {
        let _: Result<bool, _> = scripting.call("unloadScript", &(p,)).await;
    }
    eprintln!("load_and_start_kwin_script -> {result:?}");
    assert!(result.is_ok(), "{result:?}");
    assert!(matches!(pinged, Ok(Ok(()))), "our script never ran");
}
