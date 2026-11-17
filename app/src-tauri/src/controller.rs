use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use windows::Gaming::Input::{GameControllerSwitchPosition, RawGameController};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

// Chosen here: 10 samples/second catches taps between the tracker's five-second polls.
const POLL: Duration = Duration::from_millis(100);
// Microsoft Raw game controller's deadzone example, on axes normalized to 0..1.
const AXIS_DEADZONE: f64 = 0.1;
static LAST_INPUT: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct ControllerState {
    neutral_axes: Option<Vec<f64>>,
}

impl ControllerState {
    fn active(&mut self, buttons: &[bool], switches: &[GameControllerSwitchPosition], axes: &[f64]) -> bool {
        // Raw axes have no labels: triggers and sticks can have different rest positions.
        let neutral = self.neutral_axes.get_or_insert_with(|| axes.to_vec());
        buttons.iter().any(|b| *b)
            || switches.iter().any(|s| *s != GameControllerSwitchPosition::Center)
            || axes.iter().zip(neutral).any(|(axis, rest)| (axis - *rest).abs() > AXIS_DEADZONE)
    }
}

struct Reading {
    id: String,
    buttons: Vec<bool>,
    switches: Vec<GameControllerSwitchPosition>,
    axes: Vec<f64>,
}

fn read(controller: &RawGameController) -> windows::core::Result<Reading> {
    let mut buttons = vec![false; controller.ButtonCount()?.max(0) as usize];
    let mut switches = vec![GameControllerSwitchPosition::Center; controller.SwitchCount()?.max(0) as usize];
    let mut axes = vec![0.0; controller.AxisCount()?.max(0) as usize];
    controller.GetCurrentReading(&mut buttons, &mut switches, &mut axes)?;
    Ok(Reading { id: controller.NonRoamableId()?.to_string(), buttons, switches, axes })
}

fn input_time(now: i64, ticks: u64, last: u64) -> Option<i64> {
    (last != 0).then(|| now.saturating_sub(ticks.saturating_sub(last) as i64))
}

pub fn last_input(now: i64) -> Option<i64> {
    input_time(now, unsafe { GetTickCount64() }, LAST_INPUT.load(Ordering::Relaxed))
}

pub fn start() {
    std::thread::spawn(|| {
        if let Err(e) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
            eprintln!("controller: {e}");
            return;
        }
        let mut states: HashMap<String, ControllerState> = HashMap::new();
        let mut failed = false;
        loop {
            match RawGameController::RawGameControllers() {
                Ok(controllers) => {
                    failed = false;
                    let mut connected = HashSet::new();
                    for controller in controllers {
                        let Ok(r) = read(&controller) else { continue };
                        connected.insert(r.id.clone());
                        if states.entry(r.id).or_default().active(&r.buttons, &r.switches, &r.axes) {
                            LAST_INPUT.store(unsafe { GetTickCount64() }, Ordering::Relaxed);
                        }
                    }
                    states.retain(|id, _| connected.contains(id));
                }
                Err(e) => {
                    if !failed { eprintln!("controller: {e}"); }
                    failed = true;
                }
            }
            std::thread::sleep(POLL);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracker::{self, Front, State, ACTIVITY_RESUMED, IDLE};

    #[test]
    fn controller_input_keeps_the_foreground_game_active_after_keyboard_timeout() {
        let mut controller = ControllerState::default();
        let mut last_controller_input = 0;
        let state = State::default();
        for now in (0..=600_000).step_by(5_000) {
            if controller.active(&[true], &[], &[0.5, 0.5]) {
                last_controller_input = now as u64 + 1;
            }
            let input = input_time(now, now as u64 + 1, last_controller_input).unwrap_or(0);
            let front = Some(Front { exe: "game.exe".into(), label: None });
            let events = tracker::desktop_events(&state, front, false, input, 300_000, now, 15_000);
            assert_eq!(events.last().unwrap().kind, ACTIVITY_RESUMED, "controller play became idle at {now} ms");
        }
        let input = input_time(900_000, 900_001, last_controller_input).unwrap();
        let events = tracker::desktop_events(&state, Some(Front { exe: "game.exe".into(), label: None }), false, input, 300_000, 900_000, 15_000);
        assert_eq!(events.last().unwrap().kind, IDLE, "an unattended game must become idle");
    }

    #[test]
    fn neutral_controls_and_analog_drift_do_not_count_as_activity() {
        let mut state = ControllerState::default();
        assert!(!state.active(&[false, false], &[GameControllerSwitchPosition::Center], &[0.5, 0.51, 0.0]));
        for _ in 0..100 {
            assert!(!state.active(&[false, false], &[GameControllerSwitchPosition::Center], &[0.52, 0.49, 0.01]));
        }
    }

    #[test]
    fn held_controls_stay_active_and_release_returns_to_neutral() {
        let mut state = ControllerState::default();
        state.active(&[false], &[GameControllerSwitchPosition::Center], &[0.5, 0.0, 1.0]);
        for _ in 0..100 {
            assert!(state.active(&[true], &[], &[0.5, 0.0, 1.0]));
            assert!(state.active(&[false], &[GameControllerSwitchPosition::Up], &[0.5, 0.0, 1.0]));
            assert!(state.active(&[false], &[], &[0.9, 0.0, 1.0]));
            assert!(state.active(&[false], &[], &[0.5, 0.3, 1.0]));
            assert!(state.active(&[false], &[], &[0.5, 0.0, 0.6]));
        }
        assert!(!state.active(&[false], &[GameControllerSwitchPosition::Center], &[0.5, 0.0, 1.0]));
    }

    #[test]
    fn a_locked_screen_stays_idle_despite_controller_input() {
        let state = State { open: Some(tracker::Open { package: "game.exe".into(), ..Default::default() }), ..Default::default() };
        let events = tracker::desktop_events(&state, Some(Front { exe: "lockapp.exe".into(), label: None }), true, 600_000, 300_000, 600_000, 15_000);
        assert_eq!(events.last().unwrap().kind, IDLE);
    }

    #[test]
    fn controller_input_expires_through_sleep_and_clock_changes() {
        assert_eq!(input_time(1_000, 5_000, 0), None);
        assert_eq!(input_time(1_000, 5_000, 4_900), Some(900));
        assert_eq!(input_time(3_601_000, 3_605_000, 4_900), Some(900));
        assert_eq!(input_time(-1_000, 5_000, 4_900), Some(-1_100));
    }

    #[test]
    #[ignore = "needs a connected controller"]
    fn connected_controllers_are_readable() {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.unwrap();
        for _ in 0..20 {
            let controllers = RawGameController::RawGameControllers().unwrap();
            if controllers.Size().unwrap() > 0 {
                for controller in controllers {
                    let r = read(&controller).unwrap();
                    println!("{}: vendor={}, product={}, buttons={}, switches={}, axes={:?}", controller.DisplayName().unwrap(), controller.HardwareVendorId().unwrap(), controller.HardwareProductId().unwrap(), r.buttons.len(), r.switches.len(), r.axes);
                }
                return;
            }
            std::thread::sleep(POLL);
        }
        panic!("Windows exposes no connected controller");
    }
}
