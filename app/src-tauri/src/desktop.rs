//! What the Windows and Linux trackers share: the core's commands, the row writer, the prefs they
//! read, the sync loop and the verdict check. Nothing here touches the operating system.
use crate::AppState;
use crate::tracker::{self, Rows, Web};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager};

pub const POLL: Duration = Duration::from_secs(5);
const SYNC_EVERY: Duration = Duration::from_secs(60);
/// Three missed polls: the machine slept, or the app was not running.
pub const GAP_MS: i64 = 15_000;
const DEFAULT_IDLE_THRESHOLD_SEC: i64 = 300;
/// Silence this long ends a program's `audio` row: three polls, invented.
pub const HOLD_MS: i64 = 15_000;

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub fn call(app: &AppHandle, cmd: &str, args: Value) -> Result<Value, String> {
    let state = app.state::<AppState>();
    let reply = state.core.call(cmd, &args.to_string())?;
    let reply: Value = serde_json::from_str(&reply).map_err(|e| e.to_string())?;
    match reply.get("error") {
        Some(e) => Err(e.as_str().unwrap_or("error").to_string()),
        None => Ok(reply.get("ok").cloned().unwrap_or(Value::Null)),
    }
}

pub struct CoreRows<'a>(pub &'a AppHandle);

impl Rows for CoreRows<'_> {
    fn append(&self, kind: &str, package: &str, label: Option<&str>, _web: Option<&Web>, from: i64, to: i64) -> Result<u64, String> {
        let row = json!({ "domain": package, "label": label, "kind": kind, "from": from, "to": to });
        let ids = call(self.0, "rows.append", json!({ "rows": [row] }))?;
        ids.get(0).and_then(Value::as_u64).ok_or_else(|| "rows.append: no id".to_string())
    }
    fn touch(&self, local_id: u64, to: i64) -> Result<(), String> {
        call(self.0, "rows.touch", json!({ "localId": local_id, "to": to })).map(|_| ())
    }
}

pub fn pref(app: &AppHandle, key: &str) -> Option<Value> {
    app.state::<AppState>().prefs.lock().ok().and_then(|p| p.data.get(key).cloned())
}

fn week_start(app: &AppHandle) -> String {
    pref(app, "weekStart").and_then(|w| w.as_str().map(|w| w.chars().take(3).collect())).unwrap_or_else(|| "mon".into())
}

/// One sync run a minute, on its own thread, as the Android service does: without it the app synced
/// only when a page asked. A device with no account answers an error at once; it is only logged.
pub fn start_sync(app: AppHandle) {
    std::thread::spawn(move || loop {
        if let Err(e) = call(&app, "sync.run", json!({ "time": { "weekStart": week_start(&app) } })) {
            eprintln!("sync: {e}");
        }
        std::thread::sleep(SYNC_EVERY);
    });
}

/// Does an over-limit desktop rule cover `exe` right now? The route to the blocked page.
pub fn blocked(app: &AppHandle, exe: &str) -> Option<String> {
    let rules = pref(app, "rules").filter(|r| r.as_array().is_some_and(|r| !r.is_empty()))?;
    let verdict = call(app, "verdict", json!({ "rules": rules, "time": { "weekStart": week_start(app) } })).ok()?;
    let covers = |m: &Value| call(app, "matchesRule", json!({ "matcher": m, "source": "desktop", "domain": exe, "path": "" })).ok() == Some(Value::Bool(true));
    tracker::blocking_rule(&verdict, &rules, exe, "desktop", covers).map(|(rule, label)| tracker::blocked_route(&rule, exe, &label) + &tracker::stats_query(&verdict, &rule))
}

/// The pages name a program from `_syncAppLabels`, which sync fills with the names other devices
/// captured. This device's own names go there too, so the pages know them with or without sync.
pub fn remember_name(app: &AppHandle, exe: &str, label: &str) {
    let state = app.state::<AppState>();
    let Ok(mut prefs) = state.prefs.lock() else { return };
    let names = prefs.data.entry("_syncAppLabels").or_insert_with(|| json!({}));
    if names.get(exe).and_then(Value::as_str) == Some(label) {
        return;
    }
    if let Some(map) = names.as_object_mut() {
        map.insert(exe.to_string(), Value::from(label));
    }
    let _ = prefs.save();
}

pub fn idle_ms(app: &AppHandle) -> i64 {
    let prefs = app.state::<AppState>().prefs.lock().ok().and_then(|p| p.data.get("idleThresholdSec").and_then(Value::as_i64));
    prefs.unwrap_or(DEFAULT_IDLE_THRESHOLD_SEC) * 1000
}
