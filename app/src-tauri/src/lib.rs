//! The app's backend: loads the prebuilt core library, opens its process-wide session in the app's
//! data directory, and exposes it to the pages as `core_call`. Prefs are one JSON file beside it.
//! The tracker plugin is Kotlin on Android (TrackerPlugin.kt); on Windows a poll loop (win.rs). No logic.
#[cfg(target_os = "android")]
mod android;
#[cfg(windows)]
mod dpapi;
#[cfg(windows)]
mod controller;
#[cfg(any(windows, target_os = "linux"))]
mod desktop;
#[cfg(target_os = "android")]
mod keystore;
#[cfg(target_os = "linux")]
mod linux;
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
    /// Set when the file was unreadable and the load fell back to the backup or to empty settings.
    pub recovered: Option<String>,
}

impl Prefs {
    /// A damaged file never blocks a start: it is set aside, and the last backup (or empty settings)
    /// takes its place. Only a file the system refuses to read stays an error.
    pub fn load(path: PathBuf) -> Result<Prefs, String> {
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Prefs { path, data: Map::new(), recovered: None }),
            Err(e) => return Err(format!("prefs.json: {e}")),
        };
        if let Ok(data) = serde_json::from_slice(&bytes) {
            return Ok(Prefs { path, data, recovered: None });
        }
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let broken = path.with_extension(format!("json.broken-{stamp}"));
        match std::fs::rename(&path, &broken) {
            Ok(()) => {}
            // Another thread set it aside first and wrote the recovered file.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Prefs::load(path),
            Err(e) => return Err(format!("prefs.json: {e}")),
        }
        let backup = std::fs::read(path.with_extension("json.bak")).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let source = if backup.is_some() { "the settings saved at its last start" } else { "empty settings" };
        let prefs = Prefs {
            path,
            data: backup.unwrap_or_default(),
            recovered: Some(format!("The settings file was damaged. Reeflect started with {source}.\n\nThe damaged file is kept as:\n{}", broken.display())),
        };
        prefs.save()?;
        Ok(prefs)
    }

    fn save(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(&self.data).map_err(|e| e.to_string())?;
        write_atomic(&self.path, &bytes).map_err(|e| format!("prefs.json: {e}"))
    }

    /// The copy a damaged file falls back to; taken at each start, after a good load.
    pub fn backup(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(&self.data).map_err(|e| e.to_string())?;
        write_atomic(&self.path.with_extension("json.bak"), &bytes).map_err(|e| format!("prefs.json.bak: {e}"))
    }
}

/// A crash mid-write leaves the old file or the new one, never a blank one: the bytes reach the
/// disk in a temporary file first, and the rename replaces the target in one step.
pub fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
}

/// A native message box on its own thread: on the event loop's thread Windows closes it at once.
#[cfg(windows)]
fn message_box(text: String, error: bool) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_ICONWARNING, MB_OK};
        let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let title: Vec<u16> = "Reeflect".encode_utf16().chain([0]).collect();
        let icon = if error { MB_ICONERROR } else { MB_ICONWARNING };
        unsafe { MessageBoxW(None, windows::core::PCWSTR(text.as_ptr()), windows::core::PCWSTR(title.as_ptr()), MB_OK | icon) };
    })
}

/// A failed start otherwise closes with no sign; the message names the cause.
fn report_start_error(e: &str) {
    eprintln!("{e}");
    #[cfg(windows)]
    let _ = message_box(format!("Reeflect could not start.\n\n{e}"), true).join();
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
/// Off the main thread: a command without `async` runs there, and a long call (linking a device,
/// a first sync of every device's rows) froze the window until it returned.
#[tauri::command]
async fn core_call(app: AppHandle, cmd: String, args: String) -> Result<tauri::ipc::Response, String> {
    let reply = tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().core.call(&cmd, &args)).await.map_err(|e| e.to_string())??;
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
    #[cfg(target_os = "linux")]
    {
        linux::leave(&app);
        Ok(Value::Null)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    tracker_call(&app, "leave", Value::Null)
}

#[tauri::command]
async fn launch_app<R: Runtime>(app: AppHandle<R>, pkg: String) -> Result<Value, String> {
    tracker_call(&app, "launchApp", json!({ "pkg": pkg }))
}

/// The app version reaches the pages before their first script, so `host.js` needs no top-level
/// `await`: WebKitGTK 2.50 ran a page module before an awaiting dependency had finished.
fn tracker<R: Runtime>(version: &str) -> TauriPlugin<R> {
    PluginBuilder::new("tracker")
        .js_init_script(format!("window.__REEFLECT_VERSION__ = {};", Value::from(version)))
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
/// Linux: start at login through a user unit on `graphical-session.target`, which Game Mode on the
/// Steam Deck and systemd-managed desktops (KDE, GNOME) start, and an XDG autostart entry for the
/// rest; the single-instance plugin drops the second start. Both point at the
/// AppImage file itself (`$APPIMAGE`), never at the temporary folder it runs from.
#[cfg(target_os = "linux")]
fn linux_autostart() {
    let Some(appimage) = std::env::var_os("APPIMAGE").map(PathBuf::from) else { return };
    let Some(config) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"))) else { return };
    let exe = appimage.to_string_lossy();
    let unit = format!("[Unit]
Description=Reeflect
PartOf=graphical-session.target
After=graphical-session.target

[Service]
ExecStart=\"{exe}\" {HIDDEN}
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
");
    let entry = format!("[Desktop Entry]
Type=Application
Name=Reeflect
Exec=\"{}\" {HIDDEN}
X-GNOME-Autostart-enabled=true
", appimage.to_string_lossy());
    let write = |path: PathBuf, text: &str| -> std::io::Result<()> {
        std::fs::create_dir_all(path.parent().unwrap_or(&config))?;
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
            std::fs::write(&path, text)?;
        }
        Ok(())
    };
    if let Err(e) = write(config.join("systemd/user/reeflect.service"), &unit).and_then(|_| write(config.join("autostart/reeflect.desktop"), &entry)) {
        eprintln!("autostart: {e}");
        return;
    }
    let _ = std::process::Command::new("systemctl").args(["--user", "daemon-reload"]).status();
    let _ = std::process::Command::new("systemctl").args(["--user", "enable", "reeflect.service"]).status();
}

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
    #[cfg(not(target_os = "linux"))]
    use tauri_plugin_autostart::ManagerExt;
    app.handle().plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec![HIDDEN])))?;
    if !cfg!(debug_assertions) {
        #[cfg(not(target_os = "linux"))]
        let _ = app.autolaunch().enable();
        #[cfg(target_os = "linux")]
        linux_autostart();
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
    // Game Mode on the Steam Deck has no tray: Reeflect runs on without one.
    if let Err(e) = tray.build(app) {
        eprintln!("tray: {e}");
    }
    if std::env::args().any(|a| a == HIDDEN) {
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.hide();
        }
    }
    Ok(())
}

fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(desktop)]
    stay_running(app)?;
    let dir = app.path().app_data_dir()?;
    std::fs::create_dir_all(&dir)?;
    let prefs = Prefs::load(dir.join("prefs.json")).map_err(|e| format!("{e}\nFile: {}", dir.join("prefs.json").display()))?;
    if let Some(notice) = &prefs.recovered {
        eprintln!("{notice}");
        #[cfg(windows)]
        message_box(notice.clone(), false);
    }
    prefs.backup()?;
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
    #[cfg(target_os = "linux")]
    linux::start(app.handle().clone(), dir);
    // WebKitGTK keeps the page's console to itself; on Linux it goes to the app's log (journalctl).
    // The page reloads so that errors from its first load are written too.
    #[cfg(target_os = "linux")]
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.with_webview(|view| {
            use webkit2gtk::{SettingsExt, WebViewExt};
            if let Some(settings) = view.inner().settings() {
                settings.set_enable_write_console_messages_to_stdout(true);
            }
        });
        let _ = w.eval("location.reload()");
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let context = tauri::generate_context!();
    // Game Mode's session hands its services no display; gamescope's own X server is always `:0`.
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_lowercase().contains("gamescope")) {
        unsafe { std::env::set_var("DISPLAY", ":0") };
    }
    let builder = tauri::Builder::default();
    // A second start (Steam's library in Game Mode, the app menu) shows the running Reeflect.
    #[cfg(target_os = "linux")]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
        // The login start comes twice where a desktop runs both the unit and the autostart entry.
        if args.iter().any(|a| a == HIDDEN) {
            return;
        }
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.unminimize();
            let _ = w.show();
            let _ = w.set_focus();
        }
    }));
    builder
        .plugin(tracker(&context.package_info().version.to_string()))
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
            setup(app).inspect_err(|e| report_start_error(&e.to_string()))
        })
        .invoke_handler(tauri::generate_handler![core_call, prefs_get, prefs_set, prefs_remove, app_version])
        .run(context)
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    #[test]
    fn atomic_write_replaces_the_file_and_leaves_no_temporary() {
        let dir = std::env::temp_dir().join(format!("reeflect-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("prefs.json");
        super::write_atomic(&path, b"{\"a\":1}").unwrap();
        super::write_atomic(&path, b"{\"a\":2}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"a\":2}");
        assert!(!dir.join("prefs.tmp").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("reeflect-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn broken_files(dir: &std::path::Path) -> Vec<Vec<u8>> {
        std::fs::read_dir(dir).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().starts_with("prefs.json.broken-")).map(|e| std::fs::read(e.path()).unwrap()).collect()
    }

    #[test]
    fn a_blank_settings_file_falls_back_to_the_backup_and_is_kept_aside() {
        let dir = temp("prefs-backup");
        let path = dir.join("prefs.json");
        std::fs::write(&path, br#"{"weekStart":"sun"}"#).unwrap();
        let good = super::Prefs::load(path.clone()).unwrap();
        assert!(good.recovered.is_none());
        good.backup().unwrap();
        std::fs::write(&path, vec![0u8; 64]).unwrap();
        let prefs = super::Prefs::load(path.clone()).unwrap();
        assert_eq!(prefs.data.get("weekStart").and_then(|v| v.as_str()), Some("sun"));
        assert!(prefs.recovered.as_deref().unwrap().contains("last start"));
        assert_eq!(broken_files(&dir), vec![vec![0u8; 64]]);
        assert!(super::Prefs::load(path).unwrap().recovered.is_none(), "the recovered file is written back");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_blank_settings_file_without_a_backup_starts_empty() {
        let dir = temp("prefs-empty");
        let path = dir.join("prefs.json");
        std::fs::write(&path, vec![0u8; 64]).unwrap();
        let prefs = super::Prefs::load(path).unwrap();
        assert!(prefs.data.is_empty());
        assert!(prefs.recovered.as_deref().unwrap().contains("empty settings"));
        assert_eq!(broken_files(&dir).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
