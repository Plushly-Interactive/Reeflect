// The app's platform seam: the same surface as ui/shared/host.js, over Tauri. Prefs live in one
// JSON file on the Rust side; a change arrives as the `prefs-changed` event. Nothing here decides anything.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const unlisteners = new Map();
// Set by the app before any page script runs (lib.rs, `js_init_script`): no top-level await here.
const version = window.__REEFLECT_VERSION__;
const BLANK_ICON = 'data:image/gif;base64,R0lGODlhAQABAAAAACH5BAEKAAEALAAAAAABAAEAAAICTAEAOw==';
const android = /Android/i.test(navigator.userAgent);
// Windows and Linux run the same shield as Android, from win.rs and linux/mod.rs.
const shield = android || /Windows|Linux/i.test(navigator.userAgent);
// Desktop runs without native decorations (`decorations: false`), so the titlebar drives the window.
// Android has no window at all.
const appWindow = android ? null : window.__TAURI__.window.getCurrentWindow();

export const host = {
  prefs: {
    get: (keys) => invoke('prefs_get', { keys: keys ?? null }),
    set: (items) => invoke('prefs_set', { items }),
    remove: (keys) => invoke('prefs_remove', { keys }),
    bytesInUse: async () => 0,
    quota: 10485760,
    onChanged(fn) {
      unlisteners.set(fn, listen('prefs-changed', (event) => fn(event.payload)));
    },
    offChanged(fn) {
      const pending = unlisteners.get(fn);
      if (!pending) return;
      unlisteners.delete(fn);
      pending.then((unlisten) => unlisten());
    },
  },
  assetUrl: (path) => `/${path}`,
  version: () => version,
  uiLanguage: () => navigator.language,
  faviconUrl: () => BLANK_ICON,
  open: (url) => invoke('plugin:tracker|open_url', { url }),
  openPage: (name) => { location.href = `/src/pages/${name}/${name}.html`; },
  findPage: async () => null,
  focusPage: async () => {},
  permissions: {
    request: async () => true,
    remove: async () => {},
    contains: async () => true,
  },
  features: { badge: false, popup: false, installEvent: false, storageQuota: false, appShield: shield, siteFavicons: false, hostPermissions: false },
  sync: null,
  // Android: the usage tracker and the blocking shield are Kotlin services the user must allow.
  tracker: android ? {
    status: () => invoke('plugin:tracker|status'),
    openUsageSettings: () => invoke('plugin:tracker|open_settings'),
    openAccessibilitySettings: () => invoke('plugin:tracker|open_accessibility_settings'),
    openAutostartSettings: () => invoke('plugin:tracker|open_autostart_settings'),
    openMediaSettings: () => invoke('plugin:tracker|open_media_settings'),
    requestNotifications: () => invoke('plugin:tracker|request_notifications'),
    leave: () => invoke('plugin:tracker|leave'),
  } : null,
  // Installed apps a user can open: `[{package, label}]`, for app rules.
  apps: android ? () => invoke('plugin:tracker|apps') : null,
  launchApp: android ? (pkg) => invoke('plugin:tracker|launch_app', { pkg }) : null,
  // "Close app" on the blocked page: the home screen on Android; on Windows the desktop, with the
  // window in the tray and the blocked program minimized underneath.
  leaveShield: () => invoke('plugin:tracker|leave'),
  windowControls: appWindow ? {
    minimize: () => appWindow.minimize(),
    toggleMaximize: () => appWindow.toggleMaximize(),
    close: () => appWindow.close(),
    isMaximized: () => appWindow.isMaximized(),
    onResized: (fn) => appWindow.onResized(fn),
  } : null,
};

// The webview's own right-click menu (Back, Reload, Inspect) belongs to a browser, not to an app.
document.addEventListener('contextmenu', (e) => e.preventDefault());

// A web link goes to the default browser. Followed inside the app, it would replace the page, or do
// nothing at all (`target="_blank"` on desktop). A page that already handled its click keeps it.
document.addEventListener('click', (e) => {
  const link = e.target.closest?.('a[href]');
  if (!link || e.defaultPrevented || link.origin === location.origin || !/^https?:$/.test(link.protocol)) return;
  e.preventDefault();
  host.open(link.href);
});

// The shield asks for a page: the host keeps the route, the page asks for it when it becomes
// visible, when Windows' shield says so, and, as a safety net, every two seconds.
if (shield) {
  const follow = () => invoke('plugin:tracker|pending_route').then(({ url }) => { if (url) location.replace(url); }).catch(() => {});
  follow();
  document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'visible') follow(); });
  if (!android) listen('shield', follow);
  setInterval(follow, 2000);
}
