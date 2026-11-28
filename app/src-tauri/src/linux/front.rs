//! Which process owns the window in front. Wayland has no common way to ask, so each desktop gets
//! its own source, chosen once at start from the session's environment:
//! Steam Deck Game Mode (gamescope's focus atoms), Hyprland, Sway and niri (their own IPC), KDE (a
//! KWin script that reports each activation over DBus), GNOME (a shell extension Reeflect installs,
//! since GNOME shows the focused window only to its own extensions), other wlroots desktops (river,
//! Wayfire, labwc: `wlr-foreign-toplevel`, which names an app id, not a process), and any X11
//! desktop (`_NET_ACTIVE_WINDOW`).
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU32, Ordering};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection as Wayland, Dispatch, Proxy, QueueHandle, backend::ObjectId, event_created_child};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1};

pub enum Source {
    Gamescope(X11),
    Hyprland,
    Sway,
    Niri,
    Kwin(Kwin),
    Gnome(zbus::blocking::Connection),
    Wlr(Arc<Mutex<Option<String>>>),
    X11(X11),
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

impl Source {
    /// The source for this session, or None when no supported desktop answers.
    pub fn detect(data_dir: &Path) -> Option<Source> {
        let desktop = env("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
        if desktop.contains("gamescope") {
            return X11::connect(Some(":0")).map(Source::Gamescope);
        }
        if env("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
            return Some(Source::Hyprland);
        }
        if env("SWAYSOCK").is_some() {
            return Some(Source::Sway);
        }
        if env("NIRI_SOCKET").is_some() {
            return Some(Source::Niri);
        }
        if desktop.contains("kde") && env("WAYLAND_DISPLAY").is_some() {
            match Kwin::start(data_dir) {
                Ok(k) => return Some(Source::Kwin(k)),
                Err(e) => eprintln!("front: KWin script: {e}"),
            }
        }
        if desktop.contains("gnome") && env("WAYLAND_DISPLAY").is_some() {
            match gnome_start() {
                Ok(conn) => return Some(Source::Gnome(conn)),
                Err(e) => eprintln!("front: GNOME extension: {e}"),
            }
        }
        if env("WAYLAND_DISPLAY").is_none() {
            return X11::connect(None).map(Source::X11);
        }
        match wlr_start() {
            Ok(active) => return Some(Source::Wlr(active)),
            Err(e) => eprintln!("front: wlr-foreign-toplevel: {e}"),
        }
        eprintln!("front: no source for desktop {desktop:?}");
        None
    }

    pub fn is_gamescope(&self) -> bool {
        matches!(self, Source::Gamescope(_))
    }

    /// The process that owns the window in front, or None (no window, or the desktop would not say).
    pub fn pid(&self) -> Option<u32> {
        let pid = match self {
            Source::Gamescope(x) => x.gamescope_pid(),
            Source::Hyprland => json_cmd("hyprctl", &["activewindow", "-j"]).and_then(|v| v.get("pid")?.as_u64()).map(|p| p as u32),
            Source::Sway => json_cmd("swaymsg", &["-t", "get_tree", "-r"]).and_then(|v| sway_focused(&v)),
            Source::Niri => json_cmd("niri", &["msg", "--json", "focused-window"]).and_then(|v| v.get("pid")?.as_u64()).map(|p| p as u32),
            Source::Kwin(k) => Some(k.pid.load(Ordering::Relaxed)),
            Source::Gnome(conn) => zbus::blocking::Proxy::new(conn, "org.gnome.Shell", "/app/reeflect/Focus", "app.reeflect.Focus").and_then(|p| p.call::<_, _, i32>("Pid", &())).ok().map(|p| p.max(0) as u32),
            Source::Wlr(active) => active.lock().ok().and_then(|a| a.clone()).and_then(|id| pid_of_app_id(&id)),
            Source::X11(x) => x.ewmh_pid(),
        };
        pid.filter(|p| *p > 0)
    }
}

fn json_cmd(program: &str, args: &[&str]) -> Option<Value> {
    let out = std::process::Command::new(program).args(args).output().ok()?;
    serde_json::from_slice(&out.stdout).ok()
}

/// Sway's tree: the one node with `focused: true` among nodes and floating nodes.
fn sway_focused(node: &Value) -> Option<u32> {
    if node.get("focused").and_then(Value::as_bool) == Some(true) {
        return node.get("pid").and_then(Value::as_u64).map(|p| p as u32);
    }
    ["nodes", "floating_nodes"].iter().filter_map(|k| node.get(*k)?.as_array()).flatten().find_map(sway_focused)
}

pub struct X11 {
    conn: RustConnection,
    root: Window,
}

impl X11 {
    fn connect(display: Option<&str>) -> Option<X11> {
        match x11rb::connect(display) {
            Ok((conn, screen)) => {
                let root = conn.setup().roots[screen].root;
                Some(X11 { conn, root })
            }
            Err(e) => {
                eprintln!("front: X11 {display:?}: {e}");
                None
            }
        }
    }

    fn atom(&self, name: &str) -> Option<u32> {
        Some(self.conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom)
    }

    fn cardinals(&self, window: Window, name: &str) -> Vec<u32> {
        let Some(atom) = self.atom(name) else { return Vec::new() };
        let reply = self.conn.get_property(false, window, atom, AtomEnum::ANY, 0, 4096).ok().and_then(|c| c.reply().ok());
        reply.and_then(|r| r.value32().map(|v| v.collect())).unwrap_or_default()
    }

    /// Gamescope lists every focusable window as (window, Steam app id, pid) and names the focused one.
    fn gamescope_pid(&self) -> Option<u32> {
        let focused = *self.cardinals(self.root, "GAMESCOPE_FOCUSED_WINDOW").first()?;
        gamescope_pid_of(&self.cardinals(self.root, "GAMESCOPE_FOCUSABLE_WINDOWS"), focused)
    }

    fn ewmh_pid(&self) -> Option<u32> {
        let window = *self.cardinals(self.root, "_NET_ACTIVE_WINDOW").first()?;
        self.cardinals(window, "_NET_WM_PID").first().copied()
    }
}

fn gamescope_pid_of(focusable: &[u32], focused: u32) -> Option<u32> {
    focusable.chunks_exact(3).find(|w| w[0] == focused).map(|w| w[2])
}

/// KWin runs a small script that reports the pid of each window it activates over DBus, to this
/// object. Plasma 6 names the signal `windowActivated`, Plasma 5 `clientActivated`.
pub struct Kwin {
    pid: Arc<AtomicU32>,
    _conn: zbus::blocking::Connection,
}

struct Focus(Arc<AtomicU32>);

#[zbus::interface(name = "app.reeflect.Tracker")]
impl Focus {
    /// KWin's script engine passes a JavaScript number, which DBus carries as a signed integer.
    fn active(&self, pid: i32) {
        self.0.store(pid.max(0) as u32, Ordering::Relaxed);
    }
}

const KWIN_SCRIPT: &str = r#"function report(w) { callDBus("app.reeflect.Tracker", "/Tracker", "app.reeflect.Tracker", "Active", w ? w.pid : 0); }
(workspace.windowActivated || workspace.clientActivated).connect(report);
report(workspace.activeWindow || workspace.activeClient);
"#;

impl Kwin {
    fn start(data_dir: &Path) -> Result<Kwin, Box<dyn std::error::Error>> {
        let pid = Arc::new(AtomicU32::new(0));
        let conn = zbus::blocking::connection::Builder::session()?.name("app.reeflect.Tracker")?.serve_at("/Tracker", Focus(pid.clone()))?.build()?;
        let file = data_dir.join("kwin-focus.js");
        std::fs::write(&file, KWIN_SCRIPT)?;
        let scripting = zbus::blocking::Proxy::new(&conn, "org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting")?;
        let _: bool = scripting.call("unloadScript", &("reeflect",))?;
        let id: i32 = scripting.call("loadScript", &(file.to_string_lossy().as_ref(), "reeflect"))?;
        let ran = [format!("/Scripting/Script{id}"), format!("/{id}")].iter().any(|path| {
            zbus::blocking::Proxy::new(&conn, "org.kde.KWin", path.as_str(), "org.kde.kwin.Script").and_then(|p| p.call::<_, _, ()>("run", &())).is_ok()
        });
        if !ran {
            return Err(format!("script {id} did not run").into());
        }
        Ok(Kwin { pid, _conn: conn })
    }
}

const GNOME_UUID: &str = "reeflect-focus@reeflect.app";

/// Installs the extension into the user's GNOME Shell and turns it on. GNOME on Wayland finds a new
/// extension only at the next login, so the first session after install has no source yet.
fn gnome_start() -> Result<zbus::blocking::Connection, Box<dyn std::error::Error>> {
    let home = std::env::var("HOME")?;
    let dir = Path::new(&home).join(".local/share/gnome-shell/extensions").join(GNOME_UUID);
    std::fs::create_dir_all(&dir)?;
    let files = [
        ("metadata.json", include_str!("../../../linux/gnome-extension/metadata.json")),
        ("extension.js", include_str!("../../../linux/gnome-extension/extension.js")),
    ];
    for (name, text) in files {
        if std::fs::read_to_string(dir.join(name)).ok().as_deref() != Some(text) {
            std::fs::write(dir.join(name), text)?;
        }
    }
    let _ = std::process::Command::new("gnome-extensions").args(["enable", GNOME_UUID]).status();
    Ok(zbus::blocking::Connection::session()?)
}

/// The window list of a wlroots desktop: each toplevel's app id and whether it is the active one.
#[derive(Default)]
struct Wlr {
    windows: HashMap<ObjectId, (Option<String>, bool)>,
    active: Arc<Mutex<Option<String>>>,
}

/// `zwlr_foreign_toplevel_handle_v1.state` value for the active window.
const ACTIVATED: u32 = 2;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Wlr {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Wayland, _: &QueueHandle<Self>) {}
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Wlr {
    fn event(_: &mut Self, _: &ZwlrForeignToplevelManagerV1, _: zwlr_foreign_toplevel_manager_v1::Event, _: &(), _: &Wayland, _: &QueueHandle<Self>) {}
    event_created_child!(Wlr, ZwlrForeignToplevelManagerV1, [zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ())]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for Wlr {
    fn event(state: &mut Self, handle: &ZwlrForeignToplevelHandleV1, event: zwlr_foreign_toplevel_handle_v1::Event, _: &(), _: &Wayland, _: &QueueHandle<Self>) {
        let entry = state.windows.entry(handle.id()).or_default();
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => entry.0 = Some(app_id),
            zwlr_foreign_toplevel_handle_v1::Event::State { state: bytes } => {
                entry.1 = bytes.chunks_exact(4).any(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) == ACTIVATED);
            }
            zwlr_foreign_toplevel_handle_v1::Event::Done => {
                if entry.1 {
                    if let Ok(mut a) = state.active.lock() {
                        *a = entry.0.clone();
                    }
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                if let Some((app_id, true)) = state.windows.remove(&handle.id()) {
                    if let Ok(mut a) = state.active.lock() {
                        if *a == app_id {
                            *a = None;
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn wlr_start() -> Result<Arc<Mutex<Option<String>>>, Box<dyn std::error::Error>> {
    let conn = Wayland::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Wlr>(&conn)?;
    let qh = queue.handle();
    let manager: ZwlrForeignToplevelManagerV1 = globals.bind(&qh, 1..=3, ())?;
    let mut state = Wlr::default();
    let active = state.active.clone();
    std::thread::spawn(move || {
        let _manager = manager;
        while queue.blocking_dispatch(&mut state).is_ok() {}
        eprintln!("front: wlr-foreign-toplevel: connection closed");
    });
    Ok(active)
}

/// The process behind an app id. A Steam game under XWayland (`steam_app_<id>`) is the Wine process
/// of that game, found by its `SteamAppId` and its `.exe` name, skipping Wine's own system programs.
/// Any other app id names its program (`org.kde.konsole` → `konsole`): the first process whose
/// executable has that name. Both rules are a best guess, invented here.
fn pid_of_app_id(app_id: &str) -> Option<u32> {
    let pids: Vec<u32> = std::fs::read_dir("/proc").ok()?.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
    if let Some(game) = app_id.strip_prefix("steam_app_") {
        let wanted = format!("SteamAppId={game}");
        return pids.into_iter().find(|pid| {
            let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let argv0 = String::from_utf8_lossy(cmdline.split(|b| *b == 0).next().unwrap_or_default()).to_lowercase();
            environ.split(|b| *b == 0).any(|v| v == wanted.as_bytes()) && argv0.ends_with(".exe") && !argv0.contains("\\windows\\")
        });
    }
    let name = app_id.rsplit('.').next()?.to_lowercase();
    pids.into_iter().find(|pid| {
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        exe.and_then(|e| e.file_name().map(|n| n.to_string_lossy().to_lowercase())).as_deref() == Some(name.as_str())
    })
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_focused_gamescope_window_names_its_process() {
        let focusable = [31457333, 769, 22581, 37748737, 3825390, 24042];
        assert_eq!(gamescope_pid_of(&focusable, 37748737), Some(24042));
        assert_eq!(gamescope_pid_of(&focusable, 31457333), Some(22581));
        assert_eq!(gamescope_pid_of(&focusable, 5), None);
    }

    #[test]
    fn sway_finds_the_focused_window_in_floating_nodes_too() {
        let tree = serde_json::json!({ "nodes": [{ "nodes": [{ "pid": 1, "focused": false }], "floating_nodes": [{ "pid": 7, "focused": true }] }] });
        assert_eq!(sway_focused(&tree), Some(7));
    }
}
