//! When the person last touched anything, from two sources, the newer one counting, as the Windows
//! tracker joins keyboard, mouse and controller:
//! - every input device this user may read (`/dev/input`): controllers on any desktop; on the Steam
//!   Deck in Game Mode also Steam's virtual keyboard and mouse. A normal desktop keeps keyboards and
//!   mice closed to the user, so that no program can log keys.
//! - the Wayland compositor's idle notice (`ext-idle-notify`), which sees keyboard and mouse there;
//!   on GNOME, which has no such notice, Mutter's idle monitor over DBus.
use crate::desktop::now_ms;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notification_v1::{self, ExtIdleNotificationV1};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notifier_v1::ExtIdleNotifierV1;

/// Wall-clock time of the last device input; 0 before any.
static DEVICE_INPUT: AtomicI64 = AtomicI64::new(0);
/// Set while the compositor reports idle: when the person stopped. 0 while active.
static IDLE_SINCE: AtomicI64 = AtomicI64::new(0);
/// -1 until the compositor answers, then 1 when it gives idle notices, 0 when it cannot.
static COMPOSITOR: AtomicI64 = AtomicI64::new(-1);
/// The compositor calls the person idle after this much quiet; the stop time is that much earlier.
const NOTICE_MS: u32 = 1_000;
/// Microsoft's raw game controller deadzone, as `controller.rs` uses: a tenth of the axis range.
const AXIS_DEADZONE: f64 = 0.1;
const RESCAN: Duration = Duration::from_secs(10);

/// Input devices report only new input, so a fresh start knows no last input. `seed` is the one the
/// saved tracker state implies: an idle stay's start, else the last poll before the restart.
pub fn start(seed: i64) {
    DEVICE_INPUT.store(seed, Ordering::Relaxed);
    std::thread::spawn(read_devices);
    let gnome = std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_lowercase().contains("gnome"));
    if gnome {
        std::thread::spawn(|| {
            if let Err(e) = watch_mutter() {
                COMPOSITOR.store(0, Ordering::Relaxed);
                eprintln!("idle: Mutter: {e}");
            }
        });
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        std::thread::spawn(|| {
            if let Err(e) = watch_compositor() {
                COMPOSITOR.store(0, Ordering::Relaxed);
                eprintln!("idle: {e}");
            }
        });
    } else {
        COMPOSITOR.store(0, Ordering::Relaxed);
    }
}

/// The last input as a wall-clock time. With no source at all, `now`: never idle, as Windows does
/// when it cannot read the last input.
pub fn last_input(now: i64) -> i64 {
    let devices = DEVICE_INPUT.load(Ordering::Relaxed);
    let compositor = match (COMPOSITOR.load(Ordering::Relaxed), IDLE_SINCE.load(Ordering::Relaxed)) {
        (1, 0) => now,
        (1, since) => since,
        _ => 0,
    };
    match devices.max(compositor) {
        0 => now,
        t => t,
    }
}

const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
/// `INPUT_PROP_ACCELEROMETER`: a motion sensor reports all the time and never means a person.
const PROP_ACCELEROMETER: u32 = 6;

#[repr(C)]
struct InputEvent {
    _sec: i64,
    _usec: i64,
    kind: u16,
    code: u16,
    value: i32,
}

#[repr(C)]
#[derive(Default)]
struct AbsInfo {
    value: i32,
    min: i32,
    max: i32,
    _fuzz: i32,
    flat: i32,
    _resolution: i32,
}

struct Device {
    file: File,
    /// Each axis's reading when the device opened, and how far it must move to count.
    axes: HashMap<u16, (i32, i32)>,
}

/// `EVIOCGABS(code)`: an axis's range and current value.
fn abs_info(file: &File, code: u16) -> Option<AbsInfo> {
    let request = (2u64 << 30) | ((size_of::<AbsInfo>() as u64) << 16) | ((b'E' as u64) << 8) | (0x40 + code as u64);
    let mut info = AbsInfo::default();
    let ok = unsafe { libc::ioctl(file.as_raw_fd(), request as _, &mut info as *mut AbsInfo) } >= 0;
    ok.then_some(info)
}

fn accelerometer(event: &str) -> bool {
    let props = std::fs::read_to_string(format!("/sys/class/input/{event}/device/properties")).unwrap_or_default();
    u32::from_str_radix(props.trim(), 16).is_ok_and(|p| p & (1 << PROP_ACCELEROMETER) != 0)
}

impl Device {
    /// Did this event come from a person? A button or a relative move always; an axis only past the
    /// deadzone from where it rested, so stick drift and a trigger's rest never count.
    fn moved(&mut self, kind: u16, code: u16, value: i32) -> bool {
        match kind {
            EV_KEY | EV_REL => true,
            EV_ABS => {
                let file = &self.file;
                let (rest, reach) = *self.axes.entry(code).or_insert_with(|| match abs_info(file, code) {
                    Some(a) => (a.value, ((f64::from(a.max - a.min) * AXIS_DEADZONE) as i32).max(a.flat)),
                    None => (value, 0),
                });
                (value - rest).abs() > reach
            }
            _ => false,
        }
    }
}

fn read_devices() {
    let mut devices: HashMap<String, Device> = HashMap::new();
    let mut scanned: Option<Instant> = None;
    loop {
        if scanned.is_none_or(|t| t.elapsed() >= RESCAN) {
            scanned = Some(Instant::now());
            let names: Vec<String> = std::fs::read_dir("/dev/input").into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("event")).collect();
            devices.retain(|name, _| names.contains(name));
            for name in names {
                if devices.contains_key(&name) || accelerometer(&name) {
                    continue;
                }
                let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(format!("/dev/input/{name}")) else { continue };
                devices.insert(name, Device { file, axes: HashMap::new() });
            }
        }
        if devices.is_empty() {
            std::thread::sleep(RESCAN);
            continue;
        }
        let mut fds: Vec<libc::pollfd> = devices.values().map(|d| libc::pollfd { fd: d.file.as_raw_fd(), events: libc::POLLIN, revents: 0 }).collect();
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 1_000) };
        let mut gone = Vec::new();
        for (name, device) in devices.iter_mut() {
            let mut buf = [0u8; size_of::<InputEvent>() * 64];
            loop {
                match (&device.file).read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for chunk in buf[..n].chunks_exact(size_of::<InputEvent>()) {
                            let e = unsafe { std::ptr::read_unaligned(chunk.as_ptr() as *const InputEvent) };
                            if device.moved(e.kind, e.code, e.value) {
                                DEVICE_INPUT.store(now_ms(), Ordering::Relaxed);
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        gone.push(name.clone());
                        break;
                    }
                }
            }
        }
        for name in gone {
            devices.remove(&name);
        }
    }
}

struct Idle;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Idle {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_seat::WlSeat, ()> for Idle {
    fn event(_: &mut Self, _: &wl_seat::WlSeat, _: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ExtIdleNotifierV1, ()> for Idle {
    fn event(_: &mut Self, _: &ExtIdleNotifierV1, _: <ExtIdleNotifierV1 as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ExtIdleNotificationV1, ()> for Idle {
    fn event(_: &mut Self, _: &ExtIdleNotificationV1, event: ext_idle_notification_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            ext_idle_notification_v1::Event::Idled => IDLE_SINCE.store(now_ms() - i64::from(NOTICE_MS), Ordering::Relaxed),
            ext_idle_notification_v1::Event::Resumed => IDLE_SINCE.store(0, Ordering::Relaxed),
            _ => {}
        }
    }
}

/// Version 2's input notice ignores idle inhibitors: a video or a game that keeps the screen awake
/// must not keep the person active.
fn watch_compositor() -> Result<(), Box<dyn std::error::Error>> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Idle>(&conn)?;
    let qh = queue.handle();
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ())?;
    let notifier: ExtIdleNotifierV1 = globals.bind(&qh, 1..=2, ())?;
    if notifier.version() >= 2 {
        notifier.get_input_idle_notification(NOTICE_MS, &seat, &qh, ());
    } else {
        notifier.get_idle_notification(NOTICE_MS, &seat, &qh, ());
    }
    COMPOSITOR.store(1, Ordering::Relaxed);
    loop {
        queue.blocking_dispatch(&mut Idle)?;
    }
}

/// Mutter counts milliseconds since the last keyboard or mouse input; asked once a second.
fn watch_mutter() -> zbus::Result<()> {
    let conn = zbus::blocking::Connection::session()?;
    let monitor = zbus::blocking::Proxy::new(&conn, "org.gnome.Mutter.IdleMonitor", "/org/gnome/Mutter/IdleMonitor/Core", "org.gnome.Mutter.IdleMonitor")?;
    loop {
        let idle: u64 = monitor.call("GetIdletime", &())?;
        COMPOSITOR.store(1, Ordering::Relaxed);
        IDLE_SINCE.store(if idle < u64::from(NOTICE_MS) { 0 } else { now_ms() - idle as i64 }, Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stick_drift_does_not_count_but_a_push_does() {
        let file = File::open("/dev/null").unwrap();
        let mut d = Device { file, axes: HashMap::from([(0, (0, 3_276))]) };
        assert!(!d.moved(EV_ABS, 0, 1_500));
        assert!(!d.moved(EV_ABS, 0, -3_000));
        assert!(d.moved(EV_ABS, 0, 20_000));
        assert!(d.moved(EV_KEY, 304, 1));
        assert!(d.moved(EV_REL, 0, -2));
        assert!(!d.moved(0, 0, 0), "a sync report is not input");
    }
}
