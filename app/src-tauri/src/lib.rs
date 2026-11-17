//! The app's backend: loads the prebuilt core library, opens its process-wide session in the app's
//! data directory, and exposes it to the pages as `core_call`. Prefs are one JSON file beside it.
//! The tracker plugin is Kotlin on Android (TrackerPlugin.kt); on Windows a poll loop (win.rs). No logic.
#[cfg(target_os = "android")]
mod android;
#[cfg(windows)]
mod dpapi;
#[cfg(windows)]
mod controller;
#[cfg(target_os = "android")]
mod keystore;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
mod tracker;
#[cfg(windows)]
mod win;

use libloading::{Library, Symbol};
use serde_json::{Map, Value, json};
use std::ffi::{CStr, CString, c_char};
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::plugin::{Builder as PluginBuilder, PluginHandle, TauriPlugin};
use tauri::{AppHandle, Emitter, Manager, Runtime, State};

type OpenFn = unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_char;
type WrapFn = unsafe extern "C" fn(*const u8, usize, *mut u8, usize) -> isize;
type OpenKeysFn = unsafe extern "C" fn(*const c_char, *const c_char, Option<WrapFn>, Option<WrapFn>) -> *mut c_char;
type CallFn = unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_char;
type FreeFn = unsafe extern "C" fn(*mut c_char);

pub const SYNC_BASE_URL_DEFAULT: &str = "https://sync.coralclock.com";

// The library's shared session: on Android the services (android.rs) reach the same one.
pub struct Core {
    lib: Library,
}

/// Where the core library loads from: by name on Android (the APK's jniLibs); on desktop the app's
/// own resources, where the installer puts it (`tauri.windows.conf.json`), else the repo's
/// `native/` folder that a dev build points at.
fn library_path(resources: Option<PathBuf>) -> PathBuf {
    if cfg!(target_os = "android") {
        return PathBuf::from("libreeflect_core_ffi.so");
    }
    let file = if cfg!(windows) {
        "reeflect_core_ffi.dll"
    } else if cfg!(target_os = "macos") {
        "libreeflect_core_ffi.dylib"
    } else {
        "libreeflect_core_ffi.so"
    };
    match resources.map(|dir| dir.join(file)).filter(|p| p.exists()) {
        Some(bundled) => bundled,
        None => PathBuf::from(env!("REEFLECT_NATIVE_DIR")).join(file),
    }
}

fn take_string(lib: &Library, p: *mut c_char) -> String {
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    if let Ok(free) = unsafe { lib.get::<FreeFn>(b"reeflect_free\0") } {
        unsafe { free(p) };
    }
    s
}

/// The key at rest: wrapped by the OS keystore on Android and by DPAPI on Windows; the core's plain
/// file elsewhere.
#[cfg(target_os = "android")]
fn keys() -> Option<(WrapFn, WrapFn)> {
    Some((keystore::wrap, keystore::unwrap))
}

#[cfg(windows)]
fn keys() -> Option<(WrapFn, WrapFn)> {
    Some((dpapi::wrap, dpapi::unwrap))
}

#[cfg(not(any(target_os = "android", windows)))]
fn keys() -> Option<(WrapFn, WrapFn)> {
    None
}

impl Core {
    pub fn open(path: PathBuf, data_dir: &str, config: &str) -> Result<Core, String> {
        let lib = unsafe { Library::new(&path) }.map_err(|e| format!("core library {}: {e}", path.display()))?;
        let dir = CString::new(data_dir).map_err(|e| e.to_string())?;
        let cfg = CString::new(config).map_err(|e| e.to_string())?;
        let err = unsafe {
            match keys() {
                Some((wrap, unwrap)) => {
                    let open: Symbol<OpenKeysFn> = lib.get(b"reeflect_open_shared_keys\0").map_err(|e| e.to_string())?;
                    open(dir.as_ptr(), cfg.as_ptr(), Some(wrap), Some(unwrap))
                }
                None => {
                    let open: Symbol<OpenFn> = lib.get(b"reeflect_open_shared\0").map_err(|e| e.to_string())?;
                    open(dir.as_ptr(), cfg.as_ptr())
                }
            }
        };
        if !err.is_null() {
            return Err(take_string(&lib, err));
        }
        Ok(Core { lib })
    }

    pub fn call(&self, cmd: &str, args: &str) -> Result<String, String> {
        let cmd = CString::new(cmd).map_err(|e| e.to_string())?;
        let args = CString::new(args).map_err(|e| e.to_string())?;
        let out = unsafe {
            let call: Symbol<CallFn> = self.lib.get(b"reeflect_call_shared\0").map_err(|e| e.to_string())?;
            call(cmd.as_ptr(), args.as_ptr())
        };
        Ok(take_string(&self.lib, out))
    }
}

pub struct Prefs {
    path: PathBuf,
    pub data: Map<String, Value>,
}

impl Prefs {
    pub fn load(path: PathBuf) -> Result<Prefs, String> {
        let data = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("prefs.json: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(format!("prefs.json: {e}")),
        };
        Ok(Prefs { path, data })
    }

    fn save(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(&self.data).map_err(|e| e.to_string())?;
        std::fs::write(&self.path, bytes).map_err(|e| format!("prefs.json: {e}"))
    }
}

// No lock around the core: the library locks per session itself, and a sync waiting on the server
// holds only the network session, so tracking and verdicts never wait on it.
struct AppState {
    core: Core,
    prefs: Mutex<Prefs>,
}

/// One command of the core, JSON in, `{"ok": ...}` or `{"error": "..."}` out. The reply goes as raw
/// bytes: returned as a string, Tauri escapes it into a second layer of JSON and the page parses
/// it twice, which is slow on a 24 MB `dashboard.shapes` reply.
#[tauri::command]
fn core_call(state: State<AppState>, cmd: String, args: String) -> Result<tauri::ipc::Response, String> {
    let reply = state.core.call(&cmd, &args)?;
    Ok(tauri::ipc::Response::new(reply.into_bytes()))
}

fn key_list(keys: &Value) -> Result<Vec<String>, String> {
    match keys {
        Value::String(k) => Ok(vec![k.clone()]),
        Value::Array(ks) => ks.iter().map(|k| k.as_str().map(str::to_string).ok_or_else(|| "keys: strings only".to_string())).collect(),
        Value::Object(o) => Ok(o.keys().cloned().collect()),
        Value::Null => Ok(Vec::new()),
        _ => Err("keys: a string, an array, an object of defaults, or null".into()),
    }
}

/// Same contract as `chrome.storage.local.get`: a key, a list, an object of defaults, or null for everything.
#[tauri::command]
fn prefs_get(state: State<AppState>, keys: Value) -> Result<Value, String> {
    let prefs = state.prefs.lock().map_err(|e| e.to_string())?;
    if keys.is_null() {
        return Ok(Value::Object(prefs.data.clone()));
    }
    let mut out = match &keys {
        Value::Object(defaults) => defaults.clone(),
        _ => Map::new(),
    };
    for k in key_list(&keys)? {
        if let Some(v) = prefs.data.get(&k) {
            out.insert(k, v.clone());
        }
    }
    Ok(Value::Object(out))
}

#[tauri::command]
fn prefs_set(app: AppHandle, state: State<AppState>, items: Map<String, Value>) -> Result<(), String> {
    let mut prefs = state.prefs.lock().map_err(|e| e.to_string())?;
    let mut changes = Map::new();
    for (k, v) in items {
        let mut change = Map::new();
        if let Some(old) = prefs.data.insert(k.clone(), v.clone()) {
            change.insert("oldValue".into(), old);
        }
        change.insert("newValue".into(), v);
        changes.insert(k, Value::Object(change));
    }
    prefs.save()?;
    app.emit("prefs-changed", Value::Object(changes)).map_err(|e| e.to_string())
}

#[tauri::command]
fn prefs_remove(app: AppHandle, state: State<AppState>, keys: Value) -> Result<(), String> {
    let mut prefs = state.prefs.lock().map_err(|e| e.to_string())?;
    let mut changes = Map::new();
    for k in key_list(&keys)? {
        if let Some(old) = prefs.data.remove(&k) {
            changes.insert(k, json!({ "oldValue": old }));
        }
    }
    prefs.save()?;
    app.emit("prefs-changed", Value::Object(changes)).map_err(|e| e.to_string())
}

/// The version in `tauri.conf.json`, which reads the extension's `manifest.json`: one number for both.
#[tauri::command]
fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

// ---------- the tracker: what the pages may ask of it ----------
// Every command that calls Kotlin is async. A sync plugin command runs under Tauri's plugin lock,
// and `run_mobile_plugin` then waits for the UI thread, while a page load on the UI thread waits
// for that same lock: a deadlock, seen on the emulator when `apps` met a navigation.

#[cfg_attr(not(mobile), allow(dead_code))]
struct Tracker<R: Runtime>(PluginHandle<R>);

/// The page the shield asked for, taken by the next page that asks. The activity sets it from the
/// launch intent (`Native.setRoute`), so a launch Android refused leaves nothing behind.
/// A static, not a plugin call: a plugin call waits for the UI thread while holding Tauri's plugin
/// lock, and a navigation on the UI thread takes that same lock (a deadlock seen on the emulator).
pub(crate) static PENDING_ROUTE: Mutex<Option<String>> = Mutex::new(None);

#[cfg(mobile)]
fn tracker_call<R: Runtime>(app: &AppHandle<R>, command: &str, args: Value) -> Result<Value, String> {
    match app.try_state::<Tracker<R>>() {
        Some(t) => t.0.run_mobile_plugin::<Value>(command, args).map_err(|e| e.to_string()),
        None => Err("tracker: not on this platform".into()),
    }
}

#[cfg(not(mobile))]
fn tracker_call<R: Runtime>(_app: &AppHandle<R>, _command: &str, _args: Value) -> Result<Value, String> {
    Err("tracker: not on this platform".into())
}

#[tauri::command]
async fn status<R: Runtime>(app: AppHandle<R>) -> Result<Value, String> {
    tracker_call(&app, "status", Value::Null)
}

#[tauri::command]
async fn open_settings<R: Runtime>(app: AppHandle<R>) -> Result<Value, String> {
    tracker_call(&app, "openSettings", Value::Null)
}

#[tauri::command]
fn pending_route() -> Result<Value, String> {
    Ok(json!({ "url": PENDING_ROUTE.lock().ok().and_then(|mut route| route.take()) }))
}

#[tauri::command]
async fn open_accessibility_settings<R: Runtime>(app: AppHandle<R>) -> Result<Value, String> {
    tracker_call(&app, "openAccessibilitySettings", Value::Null)
}

#[tauri::command]
async fn open_autostart_settings<R: Runtime>(app: AppHandle<R>) -> Result<Value, String> {
    tracker_call(&app, "openAutostartSettings", Value::Null)
}

#[tauri::command]
async fn open_media_settings<R: Runtime>(app: AppHandle<R>) -> Result<Value, String> {
    tracker_call(&app, "openMediaSettings", Value::Null)
}

#[tauri::command]
async fn request_notifications<R: Runtime>(app: AppHandle<R>) -> Result<Value, String> {
    tracker_call(&app, "requestNotifications", Value::Null)
}

#[tauri::command]
async fn apps<R: Runtime>(app: AppHandle<R>) -> Result<Value, String> {
    tracker_call(&app, "apps", Value::Null).map(|v| v.get("apps").cloned().unwrap_or(Value::Array(Vec::new())))
}

/// A web link opens in the default browser, never in the app's webview. Only a web address leaves:
/// the system handler would open any scheme an app claims.
#[tauri::command]
async fn open_url<R: Runtime>(app: AppHandle<R>, url: String) -> Result<Value, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(format!("open_url: not a web address: {url}"));
    }
    #[cfg(mobile)]
    return tracker_call(&app, "openUrl", json!({ "url": url }));
    #[cfg(not(mobile))]
    {
        let _ = app;
        #[cfg(target_os = "windows")]
        let mut cmd = std::process::Command::new("rundll32.exe");
        #[cfg(target_os = "windows")]
        cmd.arg("url.dll,FileProtocolHandler");
        #[cfg(target_os = "macos")]
        let mut cmd = std::process::Command::new("open");
        #[cfg(all(unix, not(target_os = "macos")))]
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(&url).spawn().map(|_| Value::Null).map_err(|e| format!("open_url: {e}"))
    }
}

#[tauri::command]
async fn leave<R: Runtime>(app: AppHandle<R>) -> Result<Value, String> {
    #[cfg(windows)]
    {
        win::leave(&app);
        Ok(Value::Null)
    }
    #[cfg(not(windows))]
    tracker_call(&app, "leave", Value::Null)
}

#[tauri::command]
async fn launch_app<R: Runtime>(app: AppHandle<R>, pkg: String) -> Result<Value, String> {
    tracker_call(&app, "launchApp", json!({ "pkg": pkg }))
}

fn tracker<R: Runtime>() -> TauriPlugin<R> {
    PluginBuilder::new("tracker")
        .setup(|app, api| {
            #[cfg(target_os = "android")]
            app.manage(Tracker(api.register_android_plugin("app.reeflect", "TrackerPlugin")?));
            #[cfg(not(target_os = "android"))]
            let _ = (app, api);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![status, open_settings, open_accessibility_settings, open_autostart_settings, open_media_settings, request_notifications, pending_route, apps, launch_app, open_url, leave])
        .build()
}

/// The window goes to the tray. A blocked page gives way to the dashboard for the next time
/// Reeflect opens, as on Android: hiding a window fires no `visibilitychange` in the page.
#[cfg(desktop)]
pub(crate) fn hide_to_tray<R: Runtime>(w: &tauri::WebviewWindow<R>) {
    if let Ok(url) = w.url() {
        if url.path().ends_with("/blocked/blocked.html") {
            if let Ok(dashboard) = url.join("/src/pages/dashboard/dashboard.html") {
                let _ = w.navigate(dashboard);
            }
        }
    }
    let _ = w.hide();
}

/// The flag start-at-login passes, so Reeflect starts in the tray, not in a window.
#[cfg(desktop)]
const HIDDEN: &str = "--hidden";

/// Desktop: Reeflect always runs. Closing the window hides it to the tray, where a click brings it
/// back; release builds register to start at login (a debug build never writes its path there).
#[cfg(desktop)]
fn stay_running(app: &tauri::App) -> tauri::Result<()> {
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    use tauri_plugin_autostart::ManagerExt;
    app.handle().plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec![HIDDEN])))?;
    if !cfg!(debug_assertions) {
        let _ = app.autolaunch().enable();
    }
    use tauri::menu::{Menu, MenuItem};
    fn show_main<R: Runtime>(app: &AppHandle<R>) {
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.unminimize();
            let _ = w.show();
            let _ = w.set_focus();
        }
    }
    // Right click: the only way to quit, since closing the window only hides it.
    let open = MenuItem::with_id(app, "open", "Open Reeflect", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Reeflect", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;
    let mut tray = TrayIconBuilder::new()
        .tooltip("Reeflect")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_main(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    if std::env::args().any(|a| a == HIDDEN) {
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.hide();
        }
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tracker())
        .on_window_event(|_window, _event| {
            #[cfg(desktop)]
            if let tauri::WindowEvent::CloseRequested { api, .. } = _event {
                api.prevent_close();
                if let Some(w) = _window.get_webview_window(_window.label()) {
                    hide_to_tray(&w);
                }
            }
        })
        .setup(|app| {
            #[cfg(desktop)]
            stay_running(app)?;
            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            let prefs = Prefs::load(dir.join("prefs.json"))?;
            let base_url = prefs.data.get("_syncBaseUrl").and_then(Value::as_str).unwrap_or(SYNC_BASE_URL_DEFAULT).to_string();
            let client_type = if cfg!(target_os = "android") { "app" } else { "desktop" };
            let config = json!({ "clientType": client_type, "baseUrl": base_url }).to_string();
            let core = Core::open(library_path(app.path().resource_dir().ok()), dir.to_str().ok_or("data dir is not UTF-8")?, &config)?;
            let groups = prefs.data.get("resourceGroups").cloned().unwrap_or_else(|| json!([]));
            let reply: Value = serde_json::from_str(&core.call("groups.edit", &json!({ "before": [], "groups": groups, "initialize": true }).to_string())?)?;
            if let Some(error) = reply.get("error") { return Err(error.to_string().into()); }
            app.manage(AppState { core, prefs: Mutex::new(prefs) });
            #[cfg(windows)]
            win::start(app.handle().clone(), dir);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![core_call, prefs_get, prefs_set, prefs_remove, app_version])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
