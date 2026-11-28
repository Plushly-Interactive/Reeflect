//! The Linux face of the tracker, the twin of `win.rs`: every few seconds the program in front, the
//! last input and the programs playing sound, folded by `tracker.rs` into the open stay. A blocked
//! program in front brings Reeflect forward on the blocked page; Game Mode on the Steam Deck shows
//! no blocked page. Nothing is decided here.
mod audio;
mod front;
mod input;
mod program;

use crate::desktop::{CoreRows, GAP_MS, HOLD_MS, POLL, blocked, idle_ms, now_ms, remember_name, start_sync};
use crate::tracker::{self, Front, State};
use std::collections::HashMap;
use std::path::PathBuf;
use tauri::{AppHandle, Emitter, Manager};
use zbus::zvariant::OwnedObjectPath;

/// The screen lock, as logind knows it: the user's graphical session's `LockedHint`, which KDE and
/// GNOME set. Asked through `user/self`, since a user service belongs to no session of its own.
struct Lock(Option<zbus::blocking::Connection>);

impl Lock {
    fn locked(&self) -> bool {
        let Some(conn) = &self.0 else { return false };
        let ask = || -> zbus::Result<bool> {
            let user = zbus::blocking::Proxy::new(conn, "org.freedesktop.login1", "/org/freedesktop/login1/user/self", "org.freedesktop.login1.User")?;
            let (_, session): (String, OwnedObjectPath) = user.get_property("Display")?;
            zbus::blocking::Proxy::new(conn, "org.freedesktop.login1", session, "org.freedesktop.login1.Session")?.get_property("LockedHint")
        };
        ask().unwrap_or(false)
    }
}

/// A blocked program in front: Reeflect comes forward, maximized, on the blocked page. Wayland lets
/// no program minimize another, so the blocked one stays behind it.
fn shield(app: &AppHandle, exe: &str) {
    let Some(route) = blocked(app, exe) else { return };
    if let Ok(mut pending) = crate::PENDING_ROUTE.lock() {
        *pending = Some(route);
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.maximize();
        let _ = w.set_focus();
    }
    let _ = app.emit("shield", ());
}

pub fn leave<R: tauri::Runtime>(app: &AppHandle<R>) {
    if let Some(w) = app.get_webview_window("main") {
        crate::hide_to_tray(&w);
    }
}

pub fn start(app: AppHandle, dir: PathBuf) {
    start_sync(app.clone());
    let path = dir.join("tracker.json");
    let state: State = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let seed = match state.open.as_ref() {
        Some(o) if o.idle => o.from,
        _ => state.since.unwrap_or(0),
    };
    input::start(seed);
    std::thread::spawn(move || {
        let mut state = state;
        let source = front::Source::detect(&dir);
        let gamescope = source.as_ref().is_some_and(front::Source::is_gamescope);
        let lock = Lock(zbus::blocking::Connection::system().inspect_err(|e| eprintln!("lock: {e}")).ok());
        let own = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase())).unwrap_or_default();
        let mut labels: HashMap<String, Option<String>> = HashMap::new();
        let mut named = |pid: u32| -> Option<Front> {
            let f = program::front(pid)?;
            let label = labels.entry(f.exe.clone()).or_insert_with(|| {
                if let Some(l) = f.label.as_ref().filter(|_| f.exe != own) {
                    remember_name(&app, &f.exe, l);
                }
                f.label.clone()
            });
            Some(Front { exe: f.exe, label: label.clone() })
        };
        loop {
            let now = now_ms();
            let front = source.as_ref().and_then(front::Source::pid).and_then(&mut named);
            if let Some(f) = front.as_ref().filter(|f| !gamescope && f.exe != own) {
                shield(&app, &f.exe);
            }
            let mut heard: Vec<Front> = Vec::new();
            for f in audio::sounding().into_iter().filter_map(&mut named) {
                if !heard.iter().any(|h| h.exe == f.exe) {
                    heard.push(f);
                }
            }
            if let Err(e) = tracker::audio(&mut state, &heard, now, HOLD_MS, GAP_MS, &CoreRows(&app), &own) {
                eprintln!("audio: {e}");
            }
            let events = tracker::desktop_events(&state, front, lock.locked(), input::last_input(now), idle_ms(&app), now, GAP_MS);
            if let Err(e) = tracker::tick(&mut state, &events, now, &CoreRows(&app), &own) {
                eprintln!("tracker: {e}");
            }
            if let Ok(bytes) = serde_json::to_vec(&state) {
                let _ = crate::write_atomic(&path, &bytes);
            }
            std::thread::sleep(POLL);
        }
    });
}
