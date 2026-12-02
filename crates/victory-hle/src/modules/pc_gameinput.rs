//! `gameinput.dll`: input devices from the host. Gamepads come from XInput
//! (host slots 0-3) and, while XInput lists none (or, with
//! `VICTORY_DUALSENSE=1`, in the slots it leaves empty), from HID
//! ([`playstation`]: DualShock 4, DualSense, DualSense Edge; [`generic`]:
//! any other HID joystick or gamepad; `stadia`: Google's Stadia controller);
//! while none is
//! connected, the keyboard drives one
//! stand-in gamepad (`FALLBACK_BUTTONS`). The keyboard is a device of its own
//! too. A poll thread turns host state into readings (a new one per change)
//! and runs device callbacks on connect and disconnect.
#![allow(non_snake_case)]
// Title code calls these through the objects, passing pointers the real API
// would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use victory_core::pad::{PadControl, fallback_key};

use super::xasync::{E_INVALIDARG, E_NOTIMPL};
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleExport, HleModule};

// PS5 pads (DualSense, DualSense Edge) read straight from HID, USB or Bluetooth (from AnyXboxX's VIctory copy);
// PS4 pads (DualShock 4) and rumble from FrancescoGelosoEterea/VIscosity (d8db7a0).
#[cfg(any(windows, test))]
mod playstation;
// Any other HID pad (no-name USB pads and the like), after VIscosity (d8db7a0).
#[cfg(any(windows, test))]
mod generic;

// Stadia controllers read straight from HID (Bluetooth or USB).
#[cfg(windows)]
mod stadia;

/// Stops the motors of the PlayStation pads read over HID, before the
/// process ends (XInput pads stop by themselves when it does).
pub(crate) fn stop_rumble() {
    #[cfg(windows)]
    if playstation::stop_rumble() {
        // Their readers send it with their next report.
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The documented errors.
pub const DEVICE_DISCONNECTED: HRESULT = 0x838A_0001_u32 as i32;
pub const DEVICE_NOT_FOUND: HRESULT = 0x838A_0002_u32 as i32;
pub const READING_NOT_FOUND: HRESULT = 0x838A_0003_u32 as i32;
pub const REFERENCE_TOO_OLD: HRESULT = 0x838A_0004_u32 as i32;
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;

/// Input kinds (bits) our devices have.
const KEYBOARD_KIND: u32 = 0x10;
const MOUSE_KIND: u32 = 0x20;
const GAMEPAD_KIND: u32 = 0x4_0000;
/// Device status of a connected device: connected, input enabled.
const STATUS_CONNECTED: u32 = 0x3;
const ASYNC_ENUMERATION: u32 = 1;

/// Gamepad buttons; the title maps each bit to one of its pad buttons.
const MENU: u32 = 0x1;
const VIEW: u32 = 0x2;
const A: u32 = 0x4;
const B: u32 = 0x8;
const X: u32 = 0x10;
const Y: u32 = 0x20;
const UP: u32 = 0x40;
const DOWN: u32 = 0x80;
const LEFT: u32 = 0x100;
const RIGHT: u32 = 0x200;
const LEFT_SHOULDER: u32 = 0x400;
const RIGHT_SHOULDER: u32 = 0x800;
const LEFT_STICK: u32 = 0x1000;
const RIGHT_STICK: u32 = 0x2000;

#[cfg(windows)]
pub(super) mod mnk;
#[cfg(all(windows, feature = "diagnostics"))]
mod phone_hud;

/// Devices: host pad slots, the keyboard's stand-in pad, the keyboard, and the mouse.
const PADS: usize = 4;
const FALLBACK: usize = PADS;
const KEYBOARD: usize = PADS + 1;
const MOUSE: usize = PADS + 2;
const DEVICES: usize = PADS + 3;

/// Readings kept per device for next/previous lookups.
const HISTORY: usize = 256;
const POLL: Duration = Duration::from_millis(8);

/// The keyboard's stand-in gamepad (key, button); README lists it.
/// Sticks: W/A/S/D left, I/J/K/L right; triggers Z and C. The letters are
/// where a US keyboard has them ([`pad_key`]): the same keys under the
/// fingers on every layout (Z/Q/S/D on AZERTY).
/// Extra shooter bindings append Space (A), R (B), LShift/RShift (L3), LCtrl/RCtrl (R3).
const FALLBACK_BUTTONS: [(u8, u32); 20] = [
    (fallback_key(PadControl::Menu), MENU),
    (fallback_key(PadControl::View), VIEW),
    (fallback_key(PadControl::A), A),
    (fallback_key(PadControl::B), B),
    (fallback_key(PadControl::X), X),
    (fallback_key(PadControl::Y), Y),
    (fallback_key(PadControl::Up), UP),
    (fallback_key(PadControl::Down), DOWN),
    (fallback_key(PadControl::Left), LEFT),
    (fallback_key(PadControl::Right), RIGHT),
    (fallback_key(PadControl::LeftShoulder), LEFT_SHOULDER),
    (fallback_key(PadControl::RightShoulder), RIGHT_SHOULDER),
    (fallback_key(PadControl::LeftStick), LEFT_STICK),
    (fallback_key(PadControl::RightStick), RIGHT_STICK),
    (0x20, A),           // Space
    (b'R', B),           // Reload / Back
    (0xA0, LEFT_STICK),  // LShift
    (0xA1, LEFT_STICK),  // RShift
    (0xA2, RIGHT_STICK), // LCtrl
    (0xA3, RIGHT_STICK), // RCtrl
];

/// Where the stand-in pad's letters are on the keyboard: scan code (set 1)
/// and the letter a US layout prints there.
const LETTER_POSITIONS: [(u32, u8); 17] = [
    (0x10, b'Q'),
    (0x11, b'W'),
    (0x12, b'E'),
    (0x13, b'R'),
    (0x15, b'Y'),
    (0x17, b'I'),
    (0x1E, b'A'),
    (0x1F, b'S'),
    (0x20, b'D'),
    (0x21, b'F'),
    (0x23, b'H'),
    (0x24, b'J'),
    (0x25, b'K'),
    (0x26, b'L'),
    (0x2C, b'Z'),
    (0x2D, b'X'),
    (0x2E, b'C'),
];

/// The scan code of the stand-in pad's letter `vk` on a US layout.
fn letter_position(vk: u8) -> Option<u32> {
    LETTER_POSITIONS.iter().find(|(_, letter)| *letter == vk).map(|&(scan, _)| scan)
}

/// Which of the stand-in pad's keys `key` is. A letter key counts by where
/// it is, not by what the layout prints on it: with the virtual key, an
/// AZERTY keyboard had forward on the key marked W, in the bottom row. Other
/// keys (Esc, Enter, the arrows) are the same key on every layout. 0: a
/// letter key in none of the pad's places.
fn pad_key(key: &KeyState) -> u8 {
    match LETTER_POSITIONS.iter().find(|(scan, _)| *scan == key.scan_code) {
        Some(&(_, letter)) => letter,
        None if key.virtual_key.is_ascii_uppercase() => 0,
        None => key.virtual_key,
    }
}

/// A gamepad reading: triggers 0 to 1, sticks -1 to 1 (up positive).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadState {
    buttons: u32,
    left_trigger: f32,
    right_trigger: f32,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
}

/// The pads' readings written to a file, and played back from one, for test
/// runs nobody sits at: `VICTORY_INPUT_RECORD=<file>` writes every change of
/// a pad's reading with the milliseconds since the first poll;
/// `VICTORY_INPUT_REPLAY=<file>` gives the title those readings at those
/// times instead of the pads'. A line is `ms slot -` (no pad) or
/// `ms slot buttons lt rt lx ly rx ry`, all in hex (the floats' bits). In a
/// replayed file a line `wait` holds the readings until the file
/// `<file>.go` exists; the times after it count from that moment.
mod padtape {
    use super::{PADS, PadState};
    use std::io::Write;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    type Pads = [Option<PadState>; PADS];

    struct Record {
        file: std::fs::File,
        last: Option<Pads>,
    }

    struct Replay {
        /// `None`: a `wait` line.
        steps: Vec<Option<(u64, usize, Option<PadState>)>>,
        at: usize,
        now: Pads,
        /// The milliseconds the times of the steps count from.
        from: u64,
        go: std::path::PathBuf,
        asked: u64,
    }

    fn start() -> Instant {
        static START: OnceLock<Instant> = OnceLock::new();
        *START.get_or_init(Instant::now)
    }

    fn line(text: &str) -> Option<(u64, usize, Option<PadState>)> {
        let mut words = text.split_whitespace();
        let ms = u64::from_str_radix(words.next()?, 16).ok()?;
        let slot = usize::from_str_radix(words.next()?, 16).ok().filter(|&s| s < PADS)?;
        let rest: Vec<u32> = words.map_while(|w| u32::from_str_radix(w, 16).ok()).collect();
        let pad = (rest.len() == 7).then(|| PadState {
            buttons: rest[0],
            left_trigger: f32::from_bits(rest[1]),
            right_trigger: f32::from_bits(rest[2]),
            left_x: f32::from_bits(rest[3]),
            left_y: f32::from_bits(rest[4]),
            right_x: f32::from_bits(rest[5]),
            right_y: f32::from_bits(rest[6]),
        });
        Some((ms, slot, pad))
    }

    pub(super) fn apply(pads: &mut Pads) {
        static REPLAY: OnceLock<Option<Mutex<Replay>>> = OnceLock::new();
        static RECORD: OnceLock<Option<Mutex<Record>>> = OnceLock::new();
        let ms = start().elapsed().as_millis() as u64;
        let replay = REPLAY.get_or_init(|| {
            let path = std::env::var_os("VICTORY_INPUT_REPLAY").filter(|v| !v.is_empty())?;
            let text = std::fs::read_to_string(&path).ok()?;
            let steps: Vec<_> = text
                .lines()
                .filter_map(|l| if l.trim() == "wait" { Some(None) } else { line(l).map(Some) })
                .collect();
            println!("input          replayed from a file: {} steps", steps.len());
            let mut go = path.clone();
            go.push(".go");
            Some(Mutex::new(Replay { steps, at: 0, now: [None; PADS], from: 0, go: go.into(), asked: 0 }))
        });
        if let Some(replay) = replay {
            let mut r = replay.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(&step) = r.steps.get(r.at) {
                match step {
                    None => {
                        // Asked four times a second at most.
                        if ms < r.asked + 250 {
                            break;
                        }
                        r.asked = ms;
                        if !r.go.exists() {
                            break;
                        }
                        r.from = ms;
                    }
                    Some((at, slot, pad)) => {
                        if at > ms - r.from {
                            break;
                        }
                        r.now[slot] = pad;
                    }
                }
                r.at += 1;
            }
            *pads = r.now;
            return;
        }
        let record = RECORD.get_or_init(|| {
            let path = std::env::var_os("VICTORY_INPUT_RECORD").filter(|v| !v.is_empty())?;
            let file = std::fs::File::create(path).ok()?;
            println!("input          recorded to a file");
            Some(Mutex::new(Record { file, last: None }))
        });
        if let Some(record) = record {
            let mut r = record.lock().unwrap_or_else(|e| e.into_inner());
            for slot in 0..PADS {
                if r.last.is_some_and(|last| last[slot] == pads[slot]) {
                    continue;
                }
                let _ = match pads[slot] {
                    None => writeln!(r.file, "{ms:x} {slot:x} -"),
                    Some(p) => writeln!(
                        r.file,
                        "{ms:x} {slot:x} {:x} {:x} {:x} {:x} {:x} {:x} {:x}",
                        p.buttons,
                        p.left_trigger.to_bits(),
                        p.right_trigger.to_bits(),
                        p.left_x.to_bits(),
                        p.left_y.to_bits(),
                        p.right_x.to_bits(),
                        p.right_y.to_bits(),
                    ),
                };
            }
            r.last = Some(*pads);
        }
    }
}

/// One key held down: scan code (0xE0xx when extended), character, key.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct KeyState {
    scan_code: u32,
    code_point: u32,
    virtual_key: u8,
    dead_key: bool,
}

const _: () = assert!(size_of::<KeyState>() == 12 && size_of::<PadState>() == 28);

/// GameInput v0: cumulative motion; scroll axes are not sampled.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct MouseState {
    buttons: u32,
    position_x: i64,
    position_y: i64,
    wheel_x: i64,
    wheel_y: i64,
}
const _: () = assert!(size_of::<MouseState>() == 40);

/// Applies one captured mouse sample. While the F1 settings menu is open,
/// motion deltas are discarded and button bits are cleared while keeping the
/// virtual mouse connected at its last position (so closing the menu causes
/// no camera jump and no disconnect/reconnect churn).
fn apply_mouse_sample(
    mouse: &mut MouseState,
    (dx, dy): (i64, i64),
    buttons: u32,
    menu_open: bool,
) -> MouseState {
    if menu_open {
        mouse.buttons = 0;
    } else {
        mouse.position_x += dx;
        mouse.position_y += dy;
        mouse.buttons = buttons;
    }
    *mouse
}

#[cfg(windows)]
use crate::mousehook::VehicleSeat;
#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum VehicleSeat {
    #[default]
    None,
    Driver,
    BoatDriver,
    BicycleRider,
    AircraftPilot,
    Passenger,
}

impl VehicleSeat {
    fn uses_driving_controls(self) -> bool {
        matches!(self, Self::Driver | Self::BoatDriver | Self::BicycleRider)
    }
}

#[cfg(all(test, windows))]
pub(crate) fn test_movement_axes(seat: VehicleSeat, keys: &[u8]) -> (f32, f32, f32, f32) {
    let keys: Vec<_> = keys.iter().map(|&virtual_key| KeyState { virtual_key, ..Default::default() }).collect();
    let pad = mnk::test_profile_pad(
        "MoveUp=W\nMoveDown=S\nMoveLeft=A\nMoveRight=D", &keys, 0,
        mnk::InputContext { seat, ..Default::default() },
    );
    (pad.left_x, pad.left_y, pad.left_trigger, pad.right_trigger)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadOverlay {
    pad: PadState,
    mapped_keys: Option<PadState>,
    lt_override: Option<f32>,
    rt_override: Option<f32>,
    seat: VehicleSeat,
    stick_override: Option<Stick>,
    manual_sticks: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stick {
    Left(f32, f32),
    Right(f32, f32),
}

impl PadOverlay {
    fn apply(self, pad: PadState) -> PadState {
        let mut pad = apply_trigger_overrides(pad, self.lt_override, self.rt_override);
        if let Some(input) = self.mapped_keys.filter(|_| self.manual_sticks) {
            (pad.left_x, pad.left_y) = (input.left_x, input.left_y);
            (pad.right_x, pad.right_y) = (input.right_x, input.right_y);
            (pad.left_trigger, pad.right_trigger) = (input.left_trigger, input.right_trigger);
        } else {
            match self.stick_override {
                Some(Stick::Left(x, y)) => (pad.left_x, pad.left_y) = (x, y),
                Some(Stick::Right(x, y)) => (pad.right_x, pad.right_y) = (x, y),
                None => {}
            }
        }
        pad
    }
}

/// Host input, or a fake in tests.
trait Source: Send {
    fn mouse(&mut self) -> Option<MouseState> { None }
    /// The pad in host slot `slot`, `None` when the slot is empty.
    fn pad(&mut self, slot: usize) -> Option<PadState>;
    /// Extra pad overlay (mouse triggers & radial wheel while captured).
    fn pad_overlay(&mut self) -> PadState {
        PadState::default()
    }
    /// Extended overlay carrying radial-wheel trigger overrides and current vehicle seat.
    fn overlay(&mut self, _pads: &[Option<PadState>; PADS], _keys: &[KeyState]) -> PadOverlay {
        PadOverlay {
            pad: self.pad_overlay(),
            ..Default::default()
        }
    }
    /// Keys held down; none while the title's window lacks focus.
    fn keys(&mut self) -> Vec<KeyState>;
    /// Motor speeds: low frequency (left), high frequency (right).
    fn rumble(&mut self, slot: usize, low: u16, high: u16);
}

fn fallback_for_seat(keys: &[KeyState], seat: VehicleSeat) -> PadState {
    // The legacy sampler recenters the cursor; raw-input aiming owns it in native mode.
    #[cfg(windows)]
    if !native_mouse_enabled() && let Some(state) = mnk::sample() {
        return state;
    }
    let on_key = |vk: u8| -> f32 {
        if keys.iter().any(|k| pad_key(k) == vk) {
            1.0
        } else {
            0.0
        }
    };
    let on = |control| on_key(fallback_key(control));
    let driving = seat.uses_driving_controls();
    let buttons = FALLBACK_BUTTONS
        .iter()
        .filter(|&&(vk, _)| {
            !(driving && matches!(vk, 0xA0..=0xA3)) && on_key(vk) != 0.0
        })
        .fold(0, |all, (_, bit)| all | bit);
    let (left_trigger, right_trigger, left_y) = if driving {
        (
            on(PadControl::LeftTrigger).max(on(PadControl::LeftStickDown)),
            on(PadControl::RightTrigger).max(on(PadControl::LeftStickUp)),
            on_key(0xA0) - on_key(0xA2),
        )
    } else {
        (
            on(PadControl::LeftTrigger),
            on(PadControl::RightTrigger),
            on(PadControl::LeftStickUp) - on(PadControl::LeftStickDown),
        )
    };
    PadState {
        buttons,
        left_trigger,
        right_trigger,
        left_x: on(PadControl::LeftStickRight) - on(PadControl::LeftStickLeft),
        left_y,
        right_x: on(PadControl::RightStickRight) - on(PadControl::RightStickLeft),
        right_y: on(PadControl::RightStickUp) - on(PadControl::RightStickDown),
    }
}

/// Mouse look for a title that reads only the gamepad: the captured mouse's
/// motion becomes the stand-in pad's right stick, its left and right buttons
/// the right and left triggers. Needs `VICTORY_MOUSE_CAPTURE=1`.
/// `VICTORY_MOUSE_STICK=0` turns it off; `VICTORY_MOUSE_SENS` is the stick
/// per pixel moved in one poll (default 0.06), `VICTORY_MOUSE_FLOOR` the
/// least push once the mouse moves, above the title's dead zone (default
/// 0.25); `VICTORY_MOUSE_INVERT_Y=1` inverts up and down.
struct LookConfig {
    on: bool,
    sens: f32,
    floor: f32,
    invert_y: bool,
}

static LOOK: LazyLock<LookConfig> = LazyLock::new(|| {
    let num = |name: &str, default: f32| {
        std::env::var(name).ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite()).unwrap_or(default)
    };
    LookConfig {
        on: std::env::var_os("VICTORY_MOUSE_STICK").is_none_or(|v| v != "0"),
        sens: num("VICTORY_MOUSE_SENS", 0.06).max(0.0),
        floor: num("VICTORY_MOUSE_FLOOR", 0.25).clamp(0.0, 0.95),
        invert_y: std::env::var_os("VICTORY_MOUSE_INVERT_Y").is_some_and(|v| v == "1"),
    }
});

#[derive(Default)]
struct MouseLook {
    last: Option<(i64, i64)>,
    x: f32,
    y: f32,
}

impl MouseLook {
    fn pad(&mut self, mouse: Option<MouseState>, config: &LookConfig) -> PadState {
        let Some(m) = mouse.filter(|_| config.on) else {
            *self = Self::default();
            return PadState::default();
        };
        let (dx, dy) = self.last.map_or((0, 0), |(x, y)| (m.position_x - x, m.position_y - y));
        self.last = Some((m.position_x, m.position_y));
        // Polls come every 8 ms and the host's samples do not line up with
        // them: eased, a poll without motion between two with it does not
        // drop the stick to the middle.
        let ease = |held: f32, wanted: f32| held * 0.6 + wanted * 0.4;
        let up = if config.invert_y { 1.0 } else { -1.0 };
        self.x = ease(self.x, dx as f32 * config.sens);
        self.y = ease(self.y, dy as f32 * config.sens * up);
        let shape = |v: f32| {
            if v.abs() < 0.01 { 0.0 } else { v.signum() * (config.floor + (1.0 - config.floor) * v.abs().min(1.0)) }
        };
        let held = |bit: u32| if m.buttons & bit != 0 { 1.0 } else { 0.0 };
        PadState {
            right_x: shape(self.x),
            right_y: shape(self.y),
            right_trigger: held(0b01),
            left_trigger: held(0b10),
            ..Default::default()
        }
    }
}

#[cfg(test)]
fn fallback(keys: &[KeyState]) -> PadState {
    fallback_for_seat(keys, VehicleSeat::None)
}

fn apply_trigger_overrides(mut pad: PadState, lt: Option<f32>, rt: Option<f32>) -> PadState {
    if let Some(v) = lt {
        pad.left_trigger = v;
    }
    if let Some(v) = rt {
        pad.right_trigger = v;
    }
    pad
}

fn effective_base_triggers(
    one_pad: bool,
    pads: &[Option<PadState>; PADS],
    fallback: PadState,
    overlay_lt: f32,
    overlay_rt: f32,
) -> (f32, f32) {
    let base = if one_pad {
        pads.iter()
            .flatten()
            .fold(fallback, |a, b| merged(a, *b))
    } else if let Some(first_pad) = pads.iter().flatten().next().copied() {
        first_pad
    } else {
        fallback
    };
    (
        base.left_trigger.max(overlay_lt),
        base.right_trigger.max(overlay_rt),
    )
}

/// Two pads as one: buttons of both, and of each axis and trigger the one
/// pushed further.
fn merged(a: PadState, b: PadState) -> PadState {
    let further = |x: f32, y: f32| if y.abs() > x.abs() { y } else { x };
    PadState {
        buttons: a.buttons | b.buttons,
        left_trigger: further(a.left_trigger, b.left_trigger),
        right_trigger: further(a.right_trigger, b.right_trigger),
        left_x: further(a.left_x, b.left_x),
        left_y: further(a.left_y, b.left_y),
        right_x: further(a.right_x, b.right_x),
        right_y: further(a.right_y, b.right_y),
    }
}

/// Whether the title sees one pad that is always there, fed by the keyboard
/// and by every host pad (on by default; `VICTORY_ONE_PAD=0` shows each host
/// pad as a device of its own, and the stand-in only while there is none).
/// The title keeps to the pad it started with: with the stand-in taken away
/// when a pad was switched on, it showed its controller-disconnected screen
/// until the pad was off again. It also keeps a pad the host lists twice (its
/// own slot and a remapper's) from being two players.
fn one_pad() -> bool {
    std::env::var_os("VICTORY_ONE_PAD").is_none_or(|v| v != "0")
}

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

/// The input object; one per hub.
#[repr(C)]
pub struct Object {
    vtable: &'static Table<30>,
    hub: *const Hub,
}

#[repr(C)]
pub struct Device {
    vtable: &'static Table<29>,
    hub: *const Hub,
    index: usize,
    info: DeviceInfo,
}

/// What a device says about itself. The title reads `id` (+0x20); the rest
/// follows the public layout and is zero where we have nothing to say.
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)] // read by title code
struct DeviceInfo {
    size: u32,
    vendor: u16,
    product: u16,
    revision: u16,
    interface: u8,
    collection: u8,
    usage: [u16; 2],
    versions: [u16; 8],
    id: [u8; 32],
    root_id: [u8; 32],
    family: i32,
    capabilities: u32,
    supported_input: u32,
    rumble_motors: u32,
    /// Counts and optional detail pointers.
    rest: [u64; 26],
}

const _: () = assert!(std::mem::offset_of!(DeviceInfo, id) == 0x20);

fn kind(index: usize) -> u32 {
    if index == MOUSE { return MOUSE_KIND; }
    if index == KEYBOARD {
        KEYBOARD_KIND
    } else {
        GAMEPAD_KIND
    }
}

/// Whether `id` is one of our devices' (`APP_LOCAL_DEVICE_ID`), for
/// `XUserFindForDevice`.
pub(crate) fn is_device_id(id: &[u8; 32]) -> bool {
    (0..DEVICES).any(|i| Device::new(i).info.id == *id)
}

/// A device id of ours, for other modules' tests.
#[cfg(test)]
pub(crate) fn a_device_id() -> [u8; 32] {
    Device::new(0).info.id
}

impl Device {
    fn new(index: usize) -> Device {
        let mut id = [0; 32];
        id[..7].copy_from_slice(b"victory");
        id[31] = index as u8 + 1;
        let info = DeviceInfo {
            size: size_of::<DeviceInfo>() as u32,
            id,
            root_id: id,
            supported_input: kind(index),
            // Low and high frequency.
            rumble_motors: if index <= FALLBACK { 0x3 } else { 0 },
            ..Default::default()
        };
        Device {
            vtable: &DEVICE,
            hub: std::ptr::null(),
            index,
            info,
        }
    }

    fn hub(&self) -> &'static Hub {
        // SAFETY: set by `Hub::new`; hubs are never freed.
        unsafe { &*self.hub }
    }
}

#[derive(PartialEq)]
enum Value {
    Mouse(MouseState),
    Pad(PadState),
    Keys(Vec<KeyState>),
}

#[repr(C)]
pub struct Reading {
    vtable: &'static Table<33>,
    refs: AtomicU32,
    device: *const Device,
    sequence: u64,
    timestamp: u64,
    value: Value,
}

impl Reading {
    fn kind(&self) -> u32 {
        match self.value {
            Value::Mouse(_) => MOUSE_KIND,
            Value::Pad(_) => GAMEPAD_KIND,
            Value::Keys(_) => KEYBOARD_KIND,
        }
    }
}

/// A counted reference to a reading.
struct Ref(NonNull<Reading>);

impl Ref {
    fn new(reading: Reading) -> Ref {
        Ref(NonNull::from(Box::leak(Box::new(reading))))
    }

    /// Another reference, for the title.
    fn share(&self) -> *const Reading {
        reading_add_ref(self.0.as_ptr());
        self.0.as_ptr()
    }
}

impl Deref for Ref {
    type Target = Reading;
    fn deref(&self) -> &Reading {
        // SAFETY: we hold a reference, so it is alive.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Ref {
    fn drop(&mut self) {
        reading_release(self.0.as_ptr());
    }
}

type DeviceCallback = extern "system" fn(u64, *mut c_void, *const Device, u64, u32, u32);

#[derive(Clone, Copy)]
struct Registration {
    token: u64,
    /// One device's address, or 0 for any.
    device: usize,
    kind: u32,
    status: u32,
    context: usize,
    callback: DeviceCallback,
}

impl Registration {
    fn matches(&self, devices: &[Device; DEVICES], index: usize) -> bool {
        kind(index) & self.kind != 0
            && (self.device == 0 || self.device == &devices[index] as *const Device as usize)
    }

    fn event(&self, device: usize, timestamp: u64, current: u32, previous: u32) -> Event {
        Event {
            registration: *self,
            device,
            timestamp,
            current,
            previous,
        }
    }
}

struct Event {
    registration: Registration,
    device: usize,
    timestamp: u64,
    current: u32,
    previous: u32,
}

#[derive(Default)]
struct Slot {
    connected: bool,
    sequence: u64,
    history: VecDeque<Ref>,
}

struct State {
    slots: [Slot; DEVICES],
    callbacks: Vec<Registration>,
    /// Asynchronous enumerations, delivered by the next poll.
    pending: Vec<Event>,
    /// Device callbacks running now: token and thread.
    running: Vec<(u64, ThreadId)>,
    look: MouseLook,
    /// Host pads that have shown input. Some wireless receivers answer for a
    /// pad that is switched off with a success and an all-zero state: that is
    /// not a device the title can use, and counting it as one would take the
    /// keyboard's stand-in pad away.
    shown_input: [bool; PADS],
}

pub struct Hub {
    object: Object,
    devices: [Device; DEVICES],
    /// Apart from the state: XInput can be slow, and the title reads
    /// readings every frame.
    source: Mutex<Box<dyn Source>>,
    /// The title sees one pad ([`one_pad`]).
    one_pad: bool,
    state: Mutex<State>,
    /// A device callback returned.
    returned: Condvar,
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// SAFETY: the back pointers are set before the hub is shared and never
// change; what changes sits behind the mutex or is atomic.
unsafe impl Send for Hub {}
// SAFETY: as above.
unsafe impl Sync for Hub {}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Microseconds, the clock of every timestamp we hand out.
fn now() -> u64 {
    START.elapsed().as_micros() as u64
}

impl Hub {
    fn new(source: Box<dyn Source>, one_pad: bool) -> &'static Hub {
        let hub = Box::into_raw(Box::new(Hub {
            object: Object {
                vtable: &INPUT,
                hub: std::ptr::null(),
            },
            devices: std::array::from_fn(Device::new),
            source: Mutex::new(source),
            one_pad,
            state: Mutex::new(State {
                slots: Default::default(),
                callbacks: Vec::new(),
                pending: Vec::new(),
                running: Vec::new(),
                look: MouseLook::default(),
                shown_input: [false; PADS],
            }),
            returned: Condvar::new(),
        }));
        // SAFETY: just allocated and never freed; nothing else sees it yet.
        unsafe {
            (*hub).object.hub = hub;
            for device in &mut (*hub).devices {
                device.hub = hub;
            }
            &*hub
        }
    }

    /// A hub over the host's input, polled from now on.
    fn start(source: Box<dyn Source>) -> &'static Hub {
        let hub = Hub::new(source, one_pad());
        hub.poll();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(POLL);
                hub.poll();
            }
        });
        hub
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Reads the host once; device callbacks run on the calling thread.
    fn poll(&self) {
        let (pads, keys, mouse, overlay) = {
            let mut source = lock(&self.source);
            let mut pads: [_; PADS] = std::array::from_fn(|slot| source.pad(slot));
            padtape::apply(&mut pads);
            let keys = source.keys();
            let mouse = source.mouse();
            let overlay = source.overlay(&pads, &keys);
            (pads, keys, mouse, overlay)
        };
        let events = self
            .state()
            .poll(&self.devices, self.one_pad, pads, keys, mouse, overlay);
        self.deliver(events);
    }

    /// Runs callbacks, never under our lock: they call back into us. One
    /// unregistered since the event was taken does not run, and
    /// `UnregisterCallback` waits for one that runs.
    fn deliver(&self, events: Vec<Event>) {
        let me = std::thread::current().id();
        for e in events {
            let r = e.registration;
            {
                let mut state = self.state();
                if !state.callbacks.iter().any(|c| c.token == r.token) {
                    continue;
                }
                state.running.push((r.token, me));
            }
            (r.callback)(
                r.token,
                r.context as *mut c_void,
                &self.devices[e.device],
                e.timestamp,
                e.current,
                e.previous,
            );
            let mut state = self.state();
            if let Some(i) = state.running.iter().position(|&x| x == (r.token, me)) {
                state.running.swap_remove(i);
            }
            self.returned.notify_all();
        }
    }

    fn index(&self, device: *const Device) -> Option<usize> {
        self.devices.iter().position(|d| std::ptr::eq(d, device))
    }
}

impl State {
    fn poll(
        &mut self,
        devices: &[Device; DEVICES],
        one_pad: bool,
        pads: [Option<PadState>; PADS],
        keys: Vec<KeyState>,
        mouse: Option<MouseState>,
        overlay: PadOverlay,
    ) -> Vec<Event> {
        let now = now();
        let mut events = std::mem::take(&mut self.pending);
        // CONTROLS GAMEPAD (or DUALSENSE): no keyboard nor mouse device at all, so the title
        // shows its controller prompts (a keyboard with no keys down still turned them to keys).
        let pads_only = pads_only();
        let mouse = mouse.filter(|_| !pads_only);
        let look = self.look.pad(mouse.filter(|_| !native_mouse_enabled()), &LOOK);
        self.update(devices, MOUSE, mouse.map(Value::Mouse), now, &mut events);
        // One source only: the keys' stand-in pad and that source merged.
        let base_fallback = overlay.mapped_keys.unwrap_or_else(|| fallback_for_seat(&keys, overlay.seat));
        if one_pad {
            let pad = pads
                .into_iter()
                .flatten()
                .fold(merged(merged(base_fallback, look), overlay.pad), merged);
            let pad = overlay.apply(pad);
            self.update(devices, FALLBACK, Some(Value::Pad(pad)), now, &mut events);
            self.update(devices, KEYBOARD, (!pads_only).then(|| Value::Keys(keys)), now, &mut events);
            return events;
        }
        // Counted over the pads actually shown below: an all-zero pad is no
        // device, and must not keep the keyboard's stand-in pad away.
        let mut any_pad = false;
        let mut first_merged = false;
        for (slot, pad) in pads.into_iter().enumerate() {
            // A pad that has never shown input is not a device: it neither
            // takes the keyboard's stand-in pad away nor shows up as a
            // connected device the title could wait on.
            let pad = match pad {
                Some(pad) => {
                    if pad != PadState::default() {
                        self.shown_input[slot] = true;
                    }
                    self.shown_input[slot].then_some(pad)
                }
                None => {
                    self.shown_input[slot] = false;
                    None
                }
            };
            any_pad |= pad.is_some();
            let pad = pad.map(|p| {
                if !first_merged {
                    first_merged = true;
                    overlay.apply(merged(p, overlay.pad))
                } else {
                    p
                }
            });
            self.update(devices, slot, pad.map(Value::Pad), now, &mut events);
        }
        let fallback = (!any_pad).then(|| {
            Value::Pad(overlay.apply(merged(merged(base_fallback, look), overlay.pad)))
        });
        self.update(devices, FALLBACK, fallback, now, &mut events);
        self.update(devices, KEYBOARD, (!pads_only).then(|| Value::Keys(keys)), now, &mut events);
        events
    }

    /// Records a device's state: a reading when it changed, callbacks when
    /// the device came or went.
    fn update(
        &mut self,
        devices: &[Device; DEVICES],
        index: usize,
        value: Option<Value>,
        now: u64,
        events: &mut Vec<Event>,
    ) {
        let slot = &mut self.slots[index];
        let was = slot.connected;
        slot.connected = value.is_some();
        if let Some(value) = value
            && (!was || slot.history.back().is_none_or(|r| r.value != value))
        {
            slot.sequence += 1;
            if slot.history.len() == HISTORY {
                slot.history.pop_front();
            }
            slot.history.push_back(Ref::new(Reading {
                vtable: &READING,
                refs: AtomicU32::new(1),
                device: &devices[index],
                sequence: slot.sequence,
                timestamp: now,
                value,
            }));
        }
        if was != slot.connected {
            tracing::info!(device = index, connected = !was, "input device");
            let (current, previous) = if was {
                (0, STATUS_CONNECTED)
            } else {
                (STATUS_CONNECTED, 0)
            };
            events.extend(
                self.callbacks
                    .iter()
                    .filter(|r| r.matches(devices, index) && r.status & STATUS_CONNECTED != 0)
                    .map(|r| r.event(index, now, current, previous)),
            );
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Controls {
    Auto,
    Keyboard,
    Gamepad,
    DualSense,
}

#[cfg(windows)]
pub(super) fn controls() -> Controls {
    static MODE: LazyLock<Controls> = LazyLock::new(|| match std::env::var("VICTORY_CONTROLS").as_deref() {
        Ok("keyboard") => Controls::Keyboard,
        Ok("gamepad") => Controls::Gamepad,
        Ok("dualsense") => Controls::DualSense,
        _ => Controls::Auto,
    });
    *MODE
}

/// Whether the title sees pads only, with no keyboard nor mouse device, so it shows its
/// controller prompts from the start. True unless MOUSE AND KEYBOARD is on in F1
/// (`VICTORY_MNK=1`) or CONTROLS is KEYBOARD; GAMEPAD and DUALSENSE are pads only always.
#[cfg(windows)]
pub(crate) fn pads_only() -> bool {
    // The device tests feed keys and a mouse whatever the switches say.
    !cfg!(test) && pads_only_for(controls(), mnk_on())
}

/// [`pads_only`] for a CONTROLS mode and MOUSE AND KEYBOARD.
#[cfg(windows)]
fn pads_only_for(controls: Controls, mnk: bool) -> bool {
    match controls {
        Controls::Gamepad | Controls::DualSense => true,
        Controls::Keyboard => false,
        Controls::Auto => !mnk,
    }
}

/// MOUSE AND KEYBOARD in F1 (`VICTORY_MNK=1`).
#[cfg(windows)]
fn mnk_on() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_MNK").is_some_and(|v| v == "1"));
    *ON
}
#[cfg(not(windows))]
pub(crate) fn pads_only() -> bool {
    false
}

#[cfg(windows)]
fn host() -> Box<dyn Source> {
    Box::new(host::Host::default())
}

#[cfg(not(windows))]
fn host() -> Box<dyn Source> {
    struct Nothing;
    impl Source for Nothing {
        fn pad(&mut self, _: usize) -> Option<PadState> {
            None
        }
        fn keys(&mut self) -> Vec<KeyState> {
            Vec::new()
        }
        fn rumble(&mut self, _: usize, _: u16, _: u16) {}
    }
    Box::new(Nothing)
}

static HUB: LazyLock<&'static Hub> = LazyLock::new(|| Hub::start(host()));

type This = *const Object;
type Out = *mut *const c_void;

/// The DLL's only export (ordinal 1): the input object, static and shared.
pub extern "system" fn GameInputCreate(out: *mut This) -> HRESULT {
    tracing::info!("GameInputCreate");
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes room for a pointer.
    unsafe { out.write(&HUB.object) };
    S_OK
}

fn hub(this: This) -> &'static Hub {
    // SAFETY: `this` is a hub's object; hubs are never freed.
    unsafe { &*(*this).hub }
}

/// Clears a COM out pointer and returns `hr`.
fn fail(out: Out, hr: HRESULT) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null()) };
    }
    hr
}

/// Gives the title a reference to `reading`, or fails as with none.
fn hand(out: Out, reading: Option<&Ref>) -> HRESULT {
    match reading {
        _ if out.is_null() => E_INVALIDARG,
        Some(reading) => {
            // SAFETY: checked non-null; the title passes room for a pointer.
            unsafe { out.write(reading.share().cast()) };
            S_OK
        }
        None => fail(out, READING_NOT_FOUND),
    }
}

extern "system" fn no_interface(_: *const c_void, _iid: *const c_void, out: Out) -> HRESULT {
    tracing::warn!("input QueryInterface not implemented");
    fail(out, E_NOINTERFACE)
}
/// The input object and devices live as long as the process.
extern "system" fn add_ref(_: *const c_void) -> u32 {
    1
}

extern "system" fn timestamp(_: This) -> u64 {
    now()
}

extern "system" fn current_reading(
    this: This,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let state = hub.state();
    let newest = |i: usize| {
        state.slots[i]
            .history
            .back()
            .filter(|r| r.kind() & kind != 0)
    };
    let found = if device.is_null() {
        (0..DEVICES)
            .filter(|&i| state.slots[i].connected)
            .filter_map(newest)
            .max_by_key(|r| r.timestamp)
    } else {
        match hub.index(device) {
            None => return fail(out, E_INVALIDARG),
            Some(i) if !state.slots[i].connected => return fail(out, DEVICE_DISCONNECTED),
            Some(i) => newest(i),
        }
    };
    tracing::trace!(
        kind = format_args!("{kind:#x}"),
        device = ?hub.index(device),
        sequence = found.map(|r| r.sequence),
        "current reading"
    );
    hand(out, found)
}

/// The reading after (`forward`) or before `reference` on its device.
fn relative(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
    forward: bool,
) -> HRESULT {
    if reference.is_null() {
        return fail(out, E_INVALIDARG);
    }
    let hub = hub(this);
    // SAFETY: a reading we handed out and the title still holds.
    let reference = unsafe { &*reference };
    // shortcut: with no device given only the reference's device is walked,
    // not every device's readings in time order; the title walks
    // only keyboard readings (one device) and the current pad's previous one.
    let Some(index) = hub.index(reference.device) else {
        return fail(out, E_INVALIDARG);
    };
    if !device.is_null() && !std::ptr::eq(device, reference.device) {
        return fail(out, E_INVALIDARG);
    }
    let state = hub.state();
    let history = &state.slots[index].history;
    if history
        .front()
        .is_none_or(|oldest| reference.sequence < oldest.sequence)
    {
        return fail(out, REFERENCE_TOO_OLD);
    }
    let wanted = |r: &&Ref| r.kind() & kind != 0;
    let found = if forward {
        history
            .iter()
            .filter(|r| r.sequence > reference.sequence)
            .find(wanted)
    } else {
        history
            .iter()
            .rev()
            .filter(|r| r.sequence < reference.sequence)
            .find(wanted)
    };
    hand(out, found)
}
extern "system" fn next_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, true)
}
extern "system" fn previous_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, false)
}
/// The device's reading at `time`, among those still kept.
extern "system" fn temporal_reading(
    this: This,
    time: u64,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let Some(index) = hub.index(device) else {
        return fail(out, E_INVALIDARG);
    };
    let state = hub.state();
    let history = &state.slots[index].history;
    hand(out, history.iter().rev().find(|r| r.timestamp <= time))
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn token(out: *mut u64) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)) };
    }
    S_OK
}

/// Reading callbacks are not implemented here, and the title polls instead of
/// registering one. The platform refuses the registration too (measured on
/// the host's GameInput.dll: E_NOTIMPL with the token cleared), so a title
/// that checks the HRESULT falls back to polling instead of waiting for
/// callbacks this runtime would never call.
extern "system" fn register_reading(
    _: This,
    _device: *const c_void,
    _kind: u32,
    _threshold: f32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(0) };
    }
    E_NOTIMPL
}

/// Device callbacks run on our poll thread when a device comes or goes.
/// Enumeration reports the devices already there: blocking on the caller's
/// thread before we return (the title registers holding a lock its callback
/// takes again), asynchronous on the next poll.
extern "system" fn register_device(
    this: This,
    device: *const Device,
    kind: u32,
    status: u32,
    enumeration: u32,
    context: *mut c_void,
    callback: Option<DeviceCallback>,
    out: *mut u64,
) -> HRESULT {
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let hub = hub(this);
    let registration = Registration {
        token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        device: device as usize,
        kind,
        status,
        context: context as usize,
        callback,
    };
    let mut found = Vec::new();
    {
        let mut state = hub.state();
        if enumeration != 0 && status & STATUS_CONNECTED != 0 {
            let now = now();
            found = (0..DEVICES)
                .filter(|&i| state.slots[i].connected && registration.matches(&hub.devices, i))
                .map(|i| registration.event(i, now, STATUS_CONNECTED, 0))
                .collect();
        }
        tracing::info!(
            kind = format_args!("{kind:#x}"),
            enumeration,
            devices = found.len(),
            "input device callback"
        );
        state.callbacks.push(registration);
        if enumeration == ASYNC_ENUMERATION {
            state.pending.append(&mut found);
        }
    }
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(registration.token) };
    }
    hub.deliver(found);
    S_OK
}
/// The system button callback (guide, share and the like): a registration and
/// its token; no callback ever runs. Its button filter comes between the
/// device and the context (six arguments), so it cannot share the
/// keyboard-layout handler below.
extern "system" fn register_button(
    _: This,
    _device: *const c_void,
    _button: u32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

/// Keyboard layout callbacks: a registration and its token; the layout never
/// changes here.
extern "system" fn register_layout(
    _: This,
    _device: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

fn forget(this: This, token: u64) {
    let mut state = hub(this).state();
    state.callbacks.retain(|r| r.token != token);
    state.pending.retain(|e| e.registration.token != token);
}
extern "system" fn stop_callback(this: This, token: u64) {
    forget(this, token);
}
/// Stops the callback, then waits up to `timeout` µs for a call of it that
/// is running; false on time-out, or from inside that callback (it cannot
/// wait for itself), as documented. Either way it is never called again.
extern "system" fn unregister_callback(this: This, token: u64, timeout: u64) -> bool {
    forget(this, token);
    let hub = hub(this);
    let me = std::thread::current().id();
    let deadline = Instant::now().checked_add(Duration::from_micros(timeout));
    let mut state = hub.state();
    loop {
        let running = state.running.iter().filter(|r| r.0 == token);
        if running.clone().any(|r| r.1 == me) {
            return false;
        }
        if running.count() == 0 {
            return true;
        }
        state = match deadline {
            None => hub.returned.wait(state).unwrap_or_else(PoisonError::into_inner),
            Some(deadline) => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let waited = hub.returned.wait_timeout(state, left);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
        };
    }
}

/// Dispatcher and aggregate device: no title of ours asks for them.
extern "system" fn create_dispatcher(_: This, out: Out) -> HRESULT {
    tracing::warn!("input dispatcher not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn create_aggregate(_: This, _kind: u32, out: Out) -> HRESULT {
    tracing::warn!("aggregate input device not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn find_by_id(this: This, id: *const [u8; 32], out: Out) -> HRESULT {
    if id.is_null() || out.is_null() {
        return fail(out, E_INVALIDARG);
    }
    // SAFETY: checked non-null; the title passes a device id.
    let id = unsafe { &*id };
    match hub(this).devices.iter().find(|d| d.info.id == *id
        && (d.index != MOUSE || hub(this).state().slots[MOUSE].connected)) {
        Some(device) => {
            // SAFETY: checked non-null.
            unsafe { out.write((device as *const Device).cast()) };
            S_OK
        }
        None => fail(out, DEVICE_NOT_FOUND),
    }
}
/// Lookup by object, platform handle or platform string: our devices have
/// none of these.
extern "system" fn find_device(_: This, _value: *const c_void, out: Out) -> HRESULT {
    fail(out, DEVICE_NOT_FOUND)
}
extern "system" fn enable_oem_device(
    _: This,
    _vendor: u16,
    _product: u16,
    _interface: u8,
    _collection: u8,
) -> HRESULT {
    S_OK
}
extern "system" fn set_focus_policy(_: This, _policy: u32) {}

static INPUT: Table<30> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    timestamp as *const (),           // 0x18
    current_reading as *const (),     // 0x20
    next_reading as *const (),        // 0x28
    previous_reading as *const (),    // 0x30
    temporal_reading as *const (),    // 0x38
    register_reading as *const (),    // 0x40
    register_device as *const (),     // 0x48
    register_button as *const (),     // 0x50 guide button
    register_layout as *const (),     // 0x58 keyboard layout
    stop_callback as *const (),       // 0x60
    unregister_callback as *const (), // 0x68
    create_dispatcher as *const (),   // 0x70
    create_aggregate as *const (),    // 0x78
    find_by_id as *const (),          // 0x80
    find_device as *const (),         // 0x88 by object
    find_device as *const (),         // 0x90 by platform handle
    find_device as *const (),         // 0x98 by platform string
    enable_oem_device as *const (),   // 0xa0
    set_focus_policy as *const (),    // 0xa8
    beyond_input::<0xb0> as *const (),
    beyond_input::<0xb8> as *const (),
    beyond_input::<0xc0> as *const (),
    beyond_input::<0xc8> as *const (),
    beyond_input::<0xd0> as *const (),
    beyond_input::<0xd8> as *const (),
    beyond_input::<0xe0> as *const (),
    beyond_input::<0xe8> as *const (),
]);

extern "system" fn device_info(this: *const Device) -> *const DeviceInfo {
    // SAFETY: one of our devices.
    unsafe { &(*this).info }
}
extern "system" fn device_status(this: *const Device) -> u32 {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    if device.hub().state().slots[device.index].connected {
        STATUS_CONNECTED
    } else {
        0
    }
}
// shortcut: trigger motors are dropped (XInput has none). The host API that
// drives them without a redistributable is Windows.Gaming.Input (WinRT
// `Gamepad.Vibration`), which needs WinRT bindings this crate lacks outside
// diagnostics builds; the title sends trigger levels in slot 0x50.
/// `GameInputBatteryState`: four rates and capacities, then the status.
#[repr(C)]
struct BatteryState {
    charge_rate: f32,
    max_charge_rate: f32,
    remaining_capacity: f32,
    full_charge_capacity: f32,
    status: i32,
}

/// `GetBatteryState`: XInput does not say, so the status is
/// `GameInputBatteryUnknown` with no figures.
extern "system" fn battery_state(_: *const Device, out: *mut BatteryState) {
    const UNKNOWN: i32 = -1;
    if !out.is_null() {
        // SAFETY: the title passes room for the structure.
        unsafe {
            out.write(BatteryState {
                charge_rate: 0.0,
                max_charge_rate: 0.0,
                remaining_capacity: 0.0,
                full_charge_capacity: 0.0,
                status: UNKNOWN,
            });
        }
    }
}

/// `IsForceFeedbackMotorPoweredOn`: no force-feedback motors are reported.
extern "system" fn motor_powered_on(_: *const Device, _motor: u32) -> bool {
    false
}

/// `AcquireExclusiveRawDeviceAccess`: raw device access is not offered.
extern "system" fn exclusive_raw_access(_: *const Device, _timeout_us: u64) -> bool {
    false
}

extern "system" fn set_rumble(this: *const Device, params: *const [f32; 4]) {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    let one_pad = device.hub().one_pad;
    if device.index >= PADS && !(one_pad && device.index == FALLBACK) {
        return;
    }
    let [low, high, ..] = if params.is_null() {
        [0.0; 4]
    } else {
        // SAFETY: checked non-null; four motor levels.
        unsafe { *params }
    };
    let speed = |level: f32| (level.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;
    let mut source = lock(&device.hub().source);
    if one_pad {
        // The one pad is every host pad.
        for slot in 0..PADS {
            if source.pad(slot).is_some() {
                source.rumble(slot, speed(low), speed(high));
            }
        }
    } else {
        source.rumble(device.index, speed(low), speed(high));
    }
}
extern "system" fn unsupported<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device method not implemented"
    );
    E_NOTIMPL
}

/// Past the methods we know, so that a method a newer title adds logs
/// instead of jumping into whatever follows the table. The input object's.
extern "system" fn beyond_input<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input object method not implemented"
    );
    E_NOTIMPL
}

/// The same for a device's.
extern "system" fn beyond_device<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device method not implemented"
    );
    E_NOTIMPL
}

/// The same for a reading's. Its methods return a bool, a count, a value or
/// nothing, never a result code, so this answers 0 like the unwritten ones.
extern "system" fn beyond_reading<const SLOT: usize>(_: *const c_void) -> usize {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input reading method not implemented"
    );
    0
}

static DEVICE: Table<29> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    device_info as *const (),         // 0x18
    device_status as *const (),       // 0x20
    battery_state as *const (),       // 0x28 battery
    unsupported::<0x30> as *const (), // force feedback
    motor_powered_on as *const (),    // 0x38 force feedback motor powered on
    unsupported::<0x40> as *const (), //
    unsupported::<0x48> as *const (), // haptics
    set_rumble as *const (),          // 0x50
    unsupported::<0x58> as *const (), // input synchronization
    unsupported::<0x60> as *const (), //
    unsupported::<0x68> as *const (), // power off
    unsupported::<0x70> as *const (), // raw device access
    unsupported::<0x78> as *const (), //
    unsupported::<0x80> as *const (), //
    unsupported::<0x88> as *const (), //
    unsupported::<0x90> as *const (), //
    unsupported::<0x98> as *const (), //
    exclusive_raw_access as *const (), // 0xa0 exclusive raw device access
    beyond_device::<0xa8> as *const (),
    beyond_device::<0xb0> as *const (),
    beyond_device::<0xb8> as *const (),
    beyond_device::<0xc0> as *const (),
    beyond_device::<0xc8> as *const (),
    beyond_device::<0xd0> as *const (),
    beyond_device::<0xd8> as *const (),
    beyond_device::<0xe0> as *const (),
]);

fn reading<'a>(this: *const Reading) -> &'a Reading {
    // SAFETY: a reading we handed out and the title still holds.
    unsafe { &*this }
}
extern "system" fn reading_add_ref(this: *const Reading) -> u32 {
    reading(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
extern "system" fn reading_release(this: *const Reading) -> u32 {
    let left = reading(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference is gone; `Ref::new` boxed it.
        drop(unsafe { Box::from_raw(this.cast_mut()) });
    }
    left
}
extern "system" fn input_kind(this: *const Reading) -> u32 {
    reading(this).kind()
}
extern "system" fn sequence_number(this: *const Reading, kind: u32) -> u64 {
    let reading = reading(this);
    if reading.kind() & kind != 0 {
        reading.sequence
    } else {
        0
    }
}
extern "system" fn reading_timestamp(this: *const Reading) -> u64 {
    reading(this).timestamp
}
extern "system" fn reading_device(this: *const Reading, out: *mut *const Device) {
    if !out.is_null() {
        // SAFETY: checked non-null; devices need no reference.
        unsafe { out.write(reading(this).device) };
    }
}
extern "system" fn key_count(this: *const Reading) -> u32 {
    match &reading(this).value {
        Value::Keys(keys) => keys.len() as u32,
        _ => 0,
    }
}
extern "system" fn key_state(this: *const Reading, count: u32, out: *mut KeyState) -> u32 {
    let Value::Keys(keys) = &reading(this).value else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    let n = keys.len().min(count as usize);
    // SAFETY: the title passes room for `count` keys.
    unsafe { std::ptr::copy_nonoverlapping(keys.as_ptr(), out, n) };
    n as u32
}
extern "system" fn gamepad_state(this: *const Reading, out: *mut PadState) -> bool {
    let r = reading(this);
    match &r.value {
        Value::Pad(state) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(*state) };
            PAD_DELIVERED_TS.fetch_max(r.timestamp, Ordering::Relaxed);
            #[cfg(windows)]
            STICK_PAD_READS.fetch_add(1, Ordering::Relaxed);
            true
        }
        _ => false,
    }
}
extern "system" fn mouse_state(this: *const Reading, out: *mut MouseState) -> bool {
    if let Value::Mouse(state) = &reading(this).value && !out.is_null() {
        // SAFETY: the caller supplies room for one v0 mouse state.
        unsafe { out.write(*state) };
        return true;
    }
    false
}
/// `GetRawReport`: no raw reports; the out pointer is cleared so a title
/// never reads a stale one.
extern "system" fn raw_report(_: *const c_void, out: *mut *mut c_void) -> bool {
    if !out.is_null() {
        // SAFETY: the title passes room for a pointer or null.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    false
}

/// Kinds our devices do not have: no count, no state.
extern "system" fn nothing(_: *const c_void) -> usize {
    0
}

static READING: Table<33> = Table([
    no_interface as *const (),      // 0x00
    reading_add_ref as *const (),   // 0x08
    reading_release as *const (),   // 0x10
    input_kind as *const (),        // 0x18
    sequence_number as *const (),   // 0x20
    reading_timestamp as *const (), // 0x28
    reading_device as *const (),    // 0x30
    raw_report as *const (),        // 0x38 raw report
    nothing as *const (),           // 0x40 controller axes, buttons, switches
    nothing as *const (),           // 0x48
    nothing as *const (),           // 0x50
    nothing as *const (),           // 0x58
    nothing as *const (),           // 0x60
    nothing as *const (),           // 0x68
    key_count as *const (),         // 0x70
    key_state as *const (),         // 0x78
    mouse_state as *const (),       // 0x80 mouse
    nothing as *const (),           // 0x88 touch
    nothing as *const (),           // 0x90
    nothing as *const (),           // 0x98 motion
    nothing as *const (),           // 0xa0 arcade stick
    nothing as *const (),           // 0xa8 flight stick
    gamepad_state as *const (),     // 0xb0
    nothing as *const (),           // 0xb8 racing wheel
    nothing as *const (),           // 0xc0 UI navigation
    beyond_reading::<0xc8> as *const (),
    beyond_reading::<0xd0> as *const (),
    beyond_reading::<0xd8> as *const (),
    beyond_reading::<0xe0> as *const (),
    beyond_reading::<0xe8> as *const (),
    beyond_reading::<0xf0> as *const (),
    beyond_reading::<0xf8> as *const (),
    beyond_reading::<0x100> as *const (),
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "gameinput",
        dlls: &["gameinput.dll"],
        // Titles import it by ordinal only.
        exports: vec![HleExport {
            name: "#1",
            address: GameInputCreate as *const () as usize,
        }],
    }
}

/// Native mouse capture & radian-hook shared state (`#[cfg(windows)]` + tests).
const DEFAULT_MOUSE_SENS: f32 = 0.0015;
const MIN_MOUSE_SENS: f32 = 0.00005;
const MAX_MOUSE_SENS: f32 = 0.05;
const DEFAULT_WHEEL_SENS: f32 = 0.008;
const MIN_WHEEL_SENS: f32 = 0.0005;
const MAX_WHEEL_SENS: f32 = 0.1;
const WHEEL_DEADZONE: f32 = 0.28;
const WHEEL_MIN_DEFLECTION: f32 = 0.90;
const WHEEL_MIN_PHASE_US: u64 = 45_000;
const WHEEL_STALL_CAP_US: u64 = 500_000;
const WHEEL_QUEUE_LIMIT: usize = 6;
#[cfg(windows)]
const WHEEL_OPEN_GRACE_US: u64 = 750_000;

/// The native mouse path: only with MOUSE AND KEYBOARD on in F1 (`VICTORY_MNK=1`), as the
/// rest of the keyboard and mouse input; `VICTORY_NATIVE_MOUSE=0` turns it off even then.
static NATIVE_MOUSE_ON: LazyLock<bool> = LazyLock::new(|| {
    std::env::var_os("VICTORY_MNK").is_some_and(|v| v == "1")
        && std::env::var_os("VICTORY_NATIVE_MOUSE").is_none_or(|v| v != "0")
});
static MOUSE_INVERT_Y: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_MOUSE_INVERT_Y").is_some_and(|v| v == "1"));
static WHEEL_SCROLL_INVERT: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_WHEEL_SCROLL_INVERT").is_some_and(|v| v == "1"));
static MOUSE_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_MOUSE_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_MOUSE_SENS)
        .clamp(MIN_MOUSE_SENS, MAX_MOUSE_SENS);
    AtomicU32::new(sens.to_bits())
});
static WHEEL_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_WHEEL_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_WHEEL_SENS)
        .clamp(MIN_WHEEL_SENS, MAX_WHEEL_SENS);
    AtomicU32::new(sens.to_bits())
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WheelPhase {
    #[default]
    Idle,
    PreRelease {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
    Pulse {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
    Gap {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
}

#[derive(Clone, Debug, Default)]
struct WheelState {
    active: bool,
    cursor_initialized: bool,
    radio: bool,
    cx: f32,
    cy: f32,
    wheel_rem: i32,
    scroll_notches: VecDeque<bool>,
    phase: WheelPhase,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct RadialWheelOut {
    right_x: f32,
    right_y: f32,
    lt_override: Option<f32>,
    rt_override: Option<f32>,
    scroll_stick: Option<Stick>,
}

#[derive(Clone, Copy, Debug, Default)]
struct WheelStepCtx {
    now_us: u64,
    engine_time_ms: Option<u32>,
    pad_delivered_ts: u64,
    base_lt: f32,
    base_rt: f32,
    radio_opening: bool,
    radio_mouse_horizontal: bool,
}

#[cfg(windows)]
#[derive(Default)]
struct WheelOpener {
    last: Option<(u32, u64)>,
}

#[cfg(windows)]
impl WheelOpener {
    fn sample(&mut self, held: u32, active: bool, now_us: u64) -> bool {
        let openers = held & (LEFT_SHOULDER | LEFT);
        if !active && openers != 0 {
            self.last = Some((openers, now_us));
        }
        if openers != 0 {
            return openers == LEFT;
        }
        // The shared Quick Select HUD can become visible after the opener
        // was released. Keep the last source briefly to identify that wheel.
        self.last.is_some_and(|(buttons, at)| {
            buttons == LEFT && now_us.saturating_sub(at) <= WHEEL_OPEN_GRACE_US
        })
    }
}

static WHEEL_STATE: Mutex<WheelState> = Mutex::new(WheelState {
    active: false,
    cursor_initialized: false,
    radio: false,
    cx: 0.0,
    cy: 0.0,
    wheel_rem: 0,
    scroll_notches: VecDeque::new(),
    phase: WheelPhase::Idle,
});

static PAD_DELIVERED_TS: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static WAS_MENU_OPEN: AtomicBool = AtomicBool::new(false);
static USER_WANT_CAPTURE: AtomicBool = AtomicBool::new(true);
static CAPTURED: AtomicBool = AtomicBool::new(false);
static SWALLOW_LMB: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static STICK_ROTATING: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static STICK_PAD_READS: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static WHEEL_CONFIRM: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static GAME_HWND: AtomicUsize = AtomicUsize::new(0);
static RAW_DX: AtomicI32 = AtomicI32::new(0);
static RAW_DY: AtomicI32 = AtomicI32::new(0);
static BLEND_LATCH: Mutex<(usize, u64, i32, i32)> = Mutex::new((0, 0, 0, 0));
#[cfg(windows)]
static MOUSE_STICK_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static MOUSE_STICK: Mutex<MouseStick> = Mutex::new(MouseStick { x: 0.0, y: 0.0 });

#[cfg(windows)]
#[derive(Default)]
struct MouseStick {
    x: f32,
    y: f32,
}

#[cfg(windows)]
impl MouseStick {
    fn push(&mut self, dx: i32, dy: i32) {
        // Relative counts define a persistent deflection, with room for fine adjustments.
        const COUNTS_TO_EDGE: f32 = 160.0;
        self.x += dx as f32 / COUNTS_TO_EDGE;
        self.y -= dy as f32 / COUNTS_TO_EDGE;
        let scale = self.x.hypot(self.y).max(1.0);
        self.x /= scale;
        self.y /= scale;
    }
}

fn should_capture_mouse(enabled: bool, user_wants: bool, focused: bool, in_menu: bool) -> bool {
    enabled && user_wants && focused && !in_menu
}

#[cfg(windows)]
fn mouse_bindings_after_phone(held_in_phone: &mut u8, mouse: u8, phone: bool) -> u8 {
    const COMBAT_MOUSE: u8 = (1 << 1) | (1 << 2);
    *held_in_phone &= mouse;
    if phone {
        // The buttons can still be bound to phone actions while the HUD is open.
        *held_in_phone |= mouse & COMBAT_MOUSE;
        mouse
    } else {
        mouse & !*held_in_phone
    }
}

pub fn native_mouse_enabled() -> bool {
    *NATIVE_MOUSE_ON
}

#[cfg(windows)]
pub fn pc_input_profile() -> bool {
    static ENABLED: LazyLock<bool> = LazyLock::new(|| {
        native_mouse_enabled() && std::env::var_os("VICTORY_PC_INPUT").is_some_and(|v| v == "1")
    });
    *ENABLED
}

#[cfg(windows)]
pub fn prompt_key(control: PadControl) -> Option<u8> {
    if pc_input_profile() && mnk::enabled() {
        mnk::prompt_key(control)
    } else {
        Some(fallback_key(control))
    }
}

#[cfg(windows)]
pub fn prompt_trigger_keys(control: PadControl) -> Option<victory_core::pad::TriggerPromptKeys> {
    static ENABLED: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_CONTEXT_TRIGGER_CAPS").is_some_and(|v| v == "1"));
    if pc_input_profile() && *ENABLED {
        mnk::prompt_trigger_keys(control)
    } else {
        None
    }
}

pub fn mouse_captured() -> bool {
    CAPTURED.load(Ordering::Relaxed)
}

#[cfg(windows)]
pub(crate) fn receives_raw_mouse() -> bool {
    mouse_captured() || MOUSE_STICK_ACTIVE.load(Ordering::Acquire)
}

#[cfg(windows)]
fn sample_mouse_stick(active: bool) -> (f32, f32) {
    if !active && !MOUSE_STICK_ACTIVE.load(Ordering::Acquire) {
        return (0.0, 0.0);
    }
    let mut stick = lock(&MOUSE_STICK);
    if MOUSE_STICK_ACTIVE.swap(active, Ordering::AcqRel) != active {
        *stick = MouseStick::default();
        RAW_DX.store(0, Ordering::Relaxed);
        RAW_DY.store(0, Ordering::Relaxed);
        *lock(&BLEND_LATCH) = (0, 0, 0, 0);
        tracing::info!(active, "PC mouse right stick");
    }
    (stick.x, stick.y)
}

#[cfg(windows)]
fn add_raw_mouse_delta(dx: i32, dy: i32) {
    if MOUSE_STICK_ACTIVE.load(Ordering::Acquire) {
        let mut stick = lock(&MOUSE_STICK);
        if MOUSE_STICK_ACTIVE.load(Ordering::Relaxed) {
            stick.push(dx, dy);
        }
    } else if mouse_captured() {
        RAW_DX.fetch_add(dx, Ordering::Relaxed);
        RAW_DY.fetch_add(dy, Ordering::Relaxed);
    }
}

#[cfg(windows)]
pub(crate) fn pc_stick_rotation_active() -> bool {
    mouse_captured() && STICK_ROTATING.load(Ordering::Relaxed)
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum VehicleLook {
    Normal,
    Follow,
    Manual,
    ReleaseHold,
}

#[cfg(windows)]
#[derive(Default)]
struct DriverLook {
    manual_until_us: u64,
}

#[cfg(windows)]
impl DriverLook {
    fn update(&mut self, now_us: u64, driving: bool, manual: bool) -> VehicleLook {
        if !driving {
            self.manual_until_us = 0;
            VehicleLook::Normal
        } else if manual {
            self.manual_until_us = now_us.saturating_add(250_000);
            VehicleLook::Manual
        } else if now_us < self.manual_until_us {
            VehicleLook::ReleaseHold
        } else {
            VehicleLook::Follow
        }
    }
}

#[cfg(windows)]
static VEHICLE_LOOK: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(VehicleLook::Normal as u8);

#[cfg(windows)]
fn look_blocks_mouse(look: u8) -> bool {
    look == VehicleLook::Follow as u8 || look == VehicleLook::ReleaseHold as u8
}

#[cfg(windows)]
pub(crate) fn vehicle_look_holds_follow() -> bool {
    let look = VEHICLE_LOOK.load(Ordering::Acquire);
    mouse_captured() && (look == VehicleLook::Manual as u8 || look == VehicleLook::ReleaseHold as u8)
}

#[cfg(windows)]
fn publish_vehicle_look(look: VehicleLook) {
    let before = VEHICLE_LOOK.swap(look as u8, Ordering::AcqRel);
    if before != look as u8 {
        if look_blocks_mouse(before) != look_blocks_mouse(look as u8) {
            RAW_DX.store(0, Ordering::Relaxed);
            RAW_DY.store(0, Ordering::Relaxed);
            *lock(&BLEND_LATCH) = (0, 0, 0, 0);
        }
        tracing::info!(?look, "vehicle camera input mode");
    }
}

pub fn mouse_sensitivity() -> f32 {
    f32::from_bits(MOUSE_SENS_BITS.load(Ordering::Relaxed))
}

#[cfg(windows)]
pub(super) fn set_pc_mouse_sensitivity(value: f32) {
    let scale = (value * DEFAULT_MOUSE_SENS).clamp(MIN_MOUSE_SENS, MAX_MOUSE_SENS);
    MOUSE_SENS_BITS.store(scale.to_bits(), Ordering::Relaxed);
}

pub fn wheel_sensitivity() -> f32 {
    f32::from_bits(WHEEL_SENS_BITS.load(Ordering::Relaxed))
}

pub fn mouse_invert_y() -> bool {
    *MOUSE_INVERT_Y
}

pub fn wheel_scroll_invert() -> bool {
    *WHEEL_SCROLL_INVERT
}

pub fn adjust_mouse_sensitivity(factor: f32) -> f32 {
    let current = mouse_sensitivity();
    let next = (current * factor).clamp(MIN_MOUSE_SENS, MAX_MOUSE_SENS);
    MOUSE_SENS_BITS.store(next.to_bits(), Ordering::Relaxed);
    tracing::info!(sensitivity = format_args!("{next:.5}"), "native mouse sensitivity updated");
    next
}

fn overlay_mouse_mapping(
    seat: VehicleSeat,
    wheel_active: bool,
    lmb: bool,
    rmb: bool,
    mmb: bool,
) -> (u32, f32, f32) {
    let mmb_btn = if mmb { RIGHT_STICK } else { 0 };
    if seat.uses_driving_controls() {
        if wheel_active {
            (mmb_btn, 0.0, 0.0)
        } else {
            let mut buttons = mmb_btn;
            if rmb {
                buttons |= LEFT_SHOULDER;
            }
            if lmb {
                buttons |= RIGHT_SHOULDER;
            }
            (buttons, 0.0, 0.0)
        }
    } else {
        (
            mmb_btn,
            if rmb { 1.0 } else { 0.0 },
            if lmb { 1.0 } else { 0.0 },
        )
    }
}

#[cfg(windows)]
fn pc_mouse_mapping(seat: VehicleSeat, radial: bool, lmb: bool, rmb: bool, mmb: bool) -> (u32, f32, f32) {
    if radial {
        (0, 0.0, 0.0)
    } else if seat.uses_driving_controls() {
        // Reserve the right mouse button for the camera in the PC profile.
        overlay_mouse_mapping(seat, false, lmb, false, false)
    } else {
        overlay_mouse_mapping(seat, false, lmb || mmb, rmb || mmb, false)
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MouseAction {
    #[default]
    None,
    Triggers,
}

#[cfg(windows)]
#[derive(Default)]
struct ContextButton {
    down: bool,
    action: MouseAction,
}

#[cfg(windows)]
impl ContextButton {
    fn update(&mut self, down: bool, context: MouseAction) -> (MouseAction, bool) {
        let pressed = down && !self.down;
        self.down = down;
        if pressed {
            self.action = context;
        } else if !down || self.action != context {
            self.action = MouseAction::None;
        }
        (self.action, pressed)
    }
}

#[cfg(windows)]
#[derive(Default)]
struct WheelConfirm {
    click_started: Option<(u64, Option<u32>)>,
    released_at: Option<(u64, Option<u32>)>,
    queued: usize,
}

#[cfg(windows)]
impl WheelConfirm {
    fn update(&mut self, active: bool, click: bool, ctx: WheelStepCtx) -> u32 {
        if !active {
            *self = Self::default();
            return 0;
        }
        if click {
            self.queued = (self.queued + 1).min(WHEEL_QUEUE_LIMIT);
        }
        if let Some((started, engine_ms)) = self.click_started {
            // Send A while the wheel is open, leaving its opener held.
            if !phase_ready(started, engine_ms, ctx, WHEEL_MIN_PHASE_US, WHEEL_MIN_PHASE_US) {
                return A;
            }
            self.click_started = None;
            self.released_at = Some((ctx.now_us, ctx.engine_time_ms));
            return 0;
        }
        if let Some((released, engine_ms)) = self.released_at {
            if !phase_ready(released, engine_ms, ctx, 0, WHEEL_MIN_PHASE_US) {
                return 0;
            }
            self.released_at = None;
        }
        if self.queued == 0 {
            return 0;
        }
        self.queued -= 1;
        self.click_started = Some((ctx.now_us, ctx.engine_time_ms));
        A
    }
}

fn phase_ready(
    start_us: u64,
    start_engine_ms: Option<u32>,
    ctx: WheelStepCtx,
    min_with_engine_us: u64,
    fallback_us: u64,
) -> bool {
    let elapsed_us = ctx.now_us.saturating_sub(start_us);
    if elapsed_us >= WHEEL_STALL_CAP_US {
        return true;
    }
    match (start_engine_ms, ctx.engine_time_ms) {
        (Some(start_ms), Some(cur_ms)) => {
            elapsed_us >= min_with_engine_us
                && cur_ms != start_ms
                && ctx.pad_delivered_ts >= start_us
        }
        _ => elapsed_us >= fallback_us,
    }
}

fn trigger_override(rt: bool, value: f32) -> (Option<f32>, Option<f32>) {
    if rt {
        (None, Some(value))
    } else {
        (Some(value), None)
    }
}

fn step_radial_wheel(
    ws: &mut WheelState,
    wheel_active: bool,
    dx: i32,
    dy: i32,
    sens: f32,
    ctx: WheelStepCtx,
) -> RadialWheelOut {
    if !wheel_active {
        *ws = WheelState::default();
        return RadialWheelOut::default();
    }
    let (rx, ry) = if !ws.cursor_initialized {
        ws.active = true;
        ws.cursor_initialized = true;
        ws.radio = ctx.radio_opening;
        ws.cx = 0.0;
        ws.cy = 0.0;
        (0.0, 0.0)
    } else if ws.radio {
        ws.cx = if ctx.radio_mouse_horizontal {
            (ws.cx + dx as f32 * sens).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let x = if ws.cx.abs() >= WHEEL_DEADZONE {
            ws.cx.signum() * ws.cx.abs().max(WHEEL_MIN_DEFLECTION)
        } else {
            0.0
        };
        (x, 0.0)
    } else {
        ws.cx += (dx as f32) * sens;
        ws.cy += -(dy as f32) * sens;
        let r = ws.cx.hypot(ws.cy);
        if r > 1.0 {
            ws.cx /= r;
            ws.cy /= r;
        }
        let r = ws.cx.hypot(ws.cy);
        if r < WHEEL_DEADZONE {
            (0.0, 0.0)
        } else {
            let out = r.clamp(WHEEL_MIN_DEFLECTION, 1.0);
            (ws.cx / r * out, ws.cy / r * out)
        }
    };

    let radio = ws.radio;
    let begin_notch = |rt: bool, already_zero: bool| -> (WheelPhase, Option<(bool, f32)>) {
        let down = if radio {
            rx != 0.0 || ry != 0.0
        } else {
            (if rt { ctx.base_rt } else { ctx.base_lt }) >= 0.5
        };
        if !already_zero && down {
            (
                WheelPhase::PreRelease {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                },
                Some((rt, 0.0)),
            )
        } else {
            (
                WheelPhase::Pulse {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                },
                Some((rt, 1.0)),
            )
        }
    };

    let scroll = match ws.phase {
        WheelPhase::Idle => {
            if let Some(rt) = ws.scroll_notches.pop_front() {
                let (next_phase, ov) = begin_notch(rt, false);
                ws.phase = next_phase;
                ov
            } else {
                None
            }
        }
        WheelPhase::PreRelease {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(start_us, start_engine_ms, ctx, 0, WHEEL_MIN_PHASE_US) {
                ws.phase = WheelPhase::Pulse {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                };
                Some((rt, 1.0))
            } else {
                Some((rt, 0.0))
            }
        }
        WheelPhase::Pulse {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(
                start_us,
                start_engine_ms,
                ctx,
                WHEEL_MIN_PHASE_US,
                WHEEL_MIN_PHASE_US,
            ) {
                ws.phase = WheelPhase::Gap {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                };
                Some((rt, 0.0))
            } else {
                Some((rt, 1.0))
            }
        }
        WheelPhase::Gap {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(
                start_us,
                start_engine_ms,
                ctx,
                WHEEL_MIN_PHASE_US,
                WHEEL_MIN_PHASE_US,
            ) {
                if let Some(next_rt) = ws.scroll_notches.pop_front() {
                    let (next_phase, ov) = begin_notch(next_rt, radio || next_rt == rt);
                    ws.phase = next_phase;
                    ov
                } else {
                    ws.phase = WheelPhase::Idle;
                    None
                }
            } else {
                Some((rt, 0.0))
            }
        }
    };

    if let Some((down, value)) = scroll.filter(|_| radio) {
        // Keep these samples vertical or neutral so that a held horizontal
        // tilt never turns a notch into a diagonal movement.
        return RadialWheelOut {
            scroll_stick: Some(Stick::Right(0.0, if down { -value } else { value })),
            ..Default::default()
        };
    }
    let (lt_override, rt_override) = scroll.map_or((None, None), |(rt, value)| trigger_override(rt, value));
    RadialWheelOut {
        right_x: rx,
        right_y: ry,
        lt_override,
        rt_override,
        scroll_stick: None,
    }
}

fn queue_wheel_scroll(ws: &mut WheelState, delta: i16, invert: bool) {
    if !ws.active || delta == 0 {
        return;
    }
    let signed = if invert {
        -i32::from(delta)
    } else {
        i32::from(delta)
    };
    if ws.wheel_rem != 0 && (ws.wheel_rem < 0) != (signed < 0) {
        ws.wheel_rem = 0;
    }
    ws.wheel_rem += signed;
    let notches = ws.wheel_rem / 120;
    if notches != 0 {
        ws.wheel_rem %= 120;
        let count = (notches.unsigned_abs() as usize).min(WHEEL_QUEUE_LIMIT - ws.scroll_notches.len());
        ws.scroll_notches.extend(std::iter::repeat_n(notches < 0, count));
    }
}

pub fn on_mouse_wheel(delta: i16) {
    #[cfg(windows)]
    let radial = crate::mousehook::is_radial_wheel_active();
    #[cfg(not(windows))]
    let radial = false;
    if !mouse_captured() || !radial {
        return;
    }
    let mut ws = lock(&WHEEL_STATE);
    if !ws.active {
        ws.active = true;
    }
    queue_wheel_scroll(&mut ws, delta, wheel_scroll_invert());
}

/// Drains `(dx, dy)` mouse counts once per frame tick while still sharing the
/// exact same frame delta if a second blending camera reads a different
/// `LookInputBlock` within 1.5 ms.
pub fn take_mouse_delta_for_block(block_addr: usize) -> (i32, i32) {
    #[cfg(windows)]
    take_mouse_delta_at(block_addr, now())
}

fn take_mouse_delta_at(block_addr: usize, now_us: u64) -> (i32, i32) {
    #[cfg(windows)]
    if MOUSE_STICK_ACTIVE.load(Ordering::Acquire) {
        return (0, 0);
    }
    if !mouse_captured() {
        RAW_DX.store(0, Ordering::Relaxed);
        RAW_DY.store(0, Ordering::Relaxed);
        return (0, 0);
    }
    #[cfg(windows)]
    if crate::mousehook::is_radial_wheel_active() {
        return (0, 0);
    }
    {
        let mut ws = lock(&WHEEL_STATE);
        if ws.active {
            *ws = WheelState::default();
            RAW_DX.store(0, Ordering::Relaxed);
            RAW_DY.store(0, Ordering::Relaxed);
            *lock(&BLEND_LATCH) = (0, 0, 0, 0);
            return (0, 0);
        }
    }
    #[cfg(windows)]
    if look_blocks_mouse(VEHICLE_LOOK.load(Ordering::Acquire)) {
        RAW_DX.store(0, Ordering::Relaxed);
        RAW_DY.store(0, Ordering::Relaxed);
        return (0, 0);
    }
    let mut latch = lock(&BLEND_LATCH);
    let (last_block, last_us, last_dx, last_dy) = *latch;
    if block_addr != 0
        && last_block != 0
        && block_addr != last_block
        && now_us.saturating_sub(last_us) < 1_500
    {
        return (last_dx, last_dy);
    }
    let dx = RAW_DX.swap(0, Ordering::AcqRel);
    let dy = RAW_DY.swap(0, Ordering::AcqRel);
    *latch = (block_addr, now_us, dx, dy);
    (dx, dy)
}

#[cfg(windows)]
pub fn register_raw_mouse(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RegisterRawInputDevices};
    if !native_mouse_enabled() || hwnd.is_null() {
        return;
    }
    GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: 0,
        hwndTarget: hwnd,
    };
    // SAFETY: valid single RAWINPUTDEVICE entry pointing to `hwnd`.
    let ok = unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) };
    if ok == 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "RegisterRawInputDevices(mouse) failed"
        );
    } else {
        tracing::info!("registered raw mouse input on title window");
    }
}

#[cfg(windows)]
fn notify_window_cursor(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HTCLIENT, PostMessageW, WM_MOUSEMOVE, WM_SETCURSOR,
    };
    if hwnd.is_null() {
        return;
    }
    // SAFETY: triggers the title window thread to re-run `WM_SETCURSOR` immediately.
    unsafe {
        let _ = PostMessageW(
            hwnd,
            WM_SETCURSOR,
            hwnd as usize,
            (HTCLIENT as isize) | ((WM_MOUSEMOVE as isize) << 16),
        );
    }
}

#[cfg(windows)]
pub fn refresh_cursor_clip(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::{ClipCursor, GetClientRect, GetClipCursor, GetForegroundWindow, IsIconic};
    if !mouse_captured() || hwnd.is_null() {
        return;
    }
    let mut rect = RECT::default();
    // SAFETY: `hwnd` is a live title window handle.
    if unsafe { GetForegroundWindow() != hwnd || IsIconic(hwnd) != 0 || GetClientRect(hwnd, &mut rect) == 0 } {
        return;
    }
    let mut tl = POINT {
        x: rect.left,
        y: rect.top,
    };
    let mut br = POINT {
        x: rect.right,
        y: rect.bottom,
    };
    // SAFETY: valid window and POINT outputs.
    unsafe {
        if ClientToScreen(hwnd, &mut tl) == 0 || ClientToScreen(hwnd, &mut br) == 0 {
            return;
        }
    }
    if br.x <= tl.x || br.y <= tl.y {
        return;
    }
    if br.x - tl.x > 4 && br.y - tl.y > 4 {
        tl.x += 1;
        tl.y += 1;
        br.x -= 1;
        br.y -= 1;
    }
    let clip = RECT {
        left: tl.x,
        top: tl.y,
        right: br.x,
        bottom: br.y,
    };
    let mut current = RECT::default();
    // SAFETY: querying and applying a valid desktop rectangle for the focused game.
    unsafe {
        if GetClipCursor(&mut current) == 0
            || (current.left, current.top, current.right, current.bottom)
                != (clip.left, clip.top, clip.right, clip.bottom)
        {
            let _ = ClipCursor(&clip);
        }
    }
}

#[cfg(windows)]
pub fn apply_effective_capture(
    hwnd: windows_sys::Win32::Foundation::HWND,
    capture: bool,
    swallow_lmb: bool,
) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    use windows_sys::Win32::UI::WindowsAndMessaging::ClipCursor;
    let capture = capture && native_mouse_enabled();
    let prev = CAPTURED.swap(capture, Ordering::SeqCst);
    if prev == capture {
        return;
    }
    RAW_DX.store(0, Ordering::Relaxed);
    RAW_DY.store(0, Ordering::Relaxed);
    let target_hwnd = if !hwnd.is_null() {
        GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
        hwnd
    } else {
        GAME_HWND.load(Ordering::Relaxed) as windows_sys::Win32::Foundation::HWND
    };
    if capture {
        // SAFETY: plain virtual key query so exiting menu/clicking in cannot misfire.
        let lmb_down = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON)) } < 0;
        SWALLOW_LMB.store(swallow_lmb || lmb_down, Ordering::Relaxed);
        refresh_cursor_clip(target_hwnd);
        notify_window_cursor(target_hwnd);
        tracing::info!("native mouse capture ACTIVE");
    } else {
        publish_vehicle_look(VehicleLook::Normal);
        SWALLOW_LMB.store(false, Ordering::Relaxed);
        WHEEL_CONFIRM.store(false, Ordering::Relaxed);
        *lock(&WHEEL_STATE) = WheelState::default();
        // SAFETY: releases desktop cursor clip immediately.
        unsafe { ClipCursor(std::ptr::null()) };
        notify_window_cursor(target_hwnd);
        tracing::info!("native mouse capture RELEASED");
    }
}

#[cfg(windows)]
pub fn on_client_lbutton_down(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    if !native_mouse_enabled() {
        return false;
    }
    if !hwnd.is_null() {
        GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
    }
    USER_WANT_CAPTURE.store(true, Ordering::SeqCst);
    if crate::mousehook::is_menu_or_paused() {
        apply_effective_capture(hwnd, false, false);
        return false;
    }
    if pc_input_profile() && mouse_captured() && crate::mousehook::is_radial_wheel_active() {
        WHEEL_CONFIRM.store(true, Ordering::Release);
        SWALLOW_LMB.store(true, Ordering::Relaxed);
        return true;
    }
    if !mouse_captured() {
        apply_effective_capture(hwnd, true, true);
        return true;
    }
    false
}

#[cfg(windows)]
pub fn toggle_user_mouse_capture(hwnd: windows_sys::Win32::Foundation::HWND) {
    if !native_mouse_enabled() {
        return;
    }
    let next = !USER_WANT_CAPTURE.load(Ordering::SeqCst);
    USER_WANT_CAPTURE.store(next, Ordering::SeqCst);
    let in_menu = crate::mousehook::is_menu_or_paused();
    apply_effective_capture(hwnd, should_capture_mouse(true, next, true, in_menu), false);
    tracing::info!(user_enabled = next, in_menu, "native mouse capture toggled");
}

#[cfg(windows)]
pub fn on_window_unfocused(destroyed_hwnd: windows_sys::Win32::Foundation::HWND) {
    if !destroyed_hwnd.is_null() {
        let _ = GAME_HWND.compare_exchange(
            destroyed_hwnd as usize,
            0,
            Ordering::SeqCst,
            Ordering::Relaxed,
        );
    }
    mnk::clear_native_scroll();
    sample_mouse_stick(false);
    apply_effective_capture(std::ptr::null_mut(), false, false);
}

#[cfg(windows)]
pub fn on_lbutton_up() {
    SWALLOW_LMB.store(false, Ordering::Relaxed);
}

#[cfg(windows)]
pub fn on_raw_input(hwnd: windows_sys::Win32::Foundation::HWND, lparam: isize) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTHEADER, RID_INPUT,
        RIM_TYPEMOUSE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, SetCursorPos};
    if !receives_raw_mouse() {
        return;
    }
    let mut buf = [0u64; 8];
    let mut size = size_of_val(&buf) as u32;
    let handle = lparam as HRAWINPUT;
    // SAFETY: stack buffer large enough for standard `RAWINPUT` (48 bytes on x64).
    let read = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            buf.as_mut_ptr().cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX || (read as usize) < size_of::<RAWINPUTHEADER>() {
        return;
    }
    // SAFETY: `buf` is 8-byte aligned and contains at least `RAWINPUTHEADER`.
    let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
    if raw.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // SAFETY: `dwType == RIM_TYPEMOUSE`.
    let mouse = unsafe { &raw.data.mouse };
    if (mouse.usFlags & MOUSE_MOVE_ABSOLUTE) == 0 {
        add_raw_mouse_delta(mouse.lLastX, mouse.lLastY);
    } else if !hwnd.is_null() {
        let mut rect = RECT::default();
        let mut cur = POINT::default();
        // SAFETY: queries window center and cursor screen position for absolute-pointer fallback.
        unsafe {
            if GetClientRect(hwnd, &mut rect) != 0 && GetCursorPos(&mut cur) != 0 {
                let mut center = POINT {
                    x: (rect.right - rect.left) / 2,
                    y: (rect.bottom - rect.top) / 2,
                };
                if ClientToScreen(hwnd, &mut center) != 0 {
                    add_raw_mouse_delta(cur.x - center.x, cur.y - center.y);
                    SetCursorPos(center.x, center.y);
                }
            }
        }
    }
}

/// Host input: XInput pads, the keyboard while our process has focus.
#[cfg(windows)]
mod host {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Power::{
        ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK,
        XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT,
        XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB,
        XINPUT_GAMEPAD_LEFT_THUMB_DEADZONE, XINPUT_GAMEPAD_RIGHT_SHOULDER,
        XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_RIGHT_THUMB_DEADZONE, XINPUT_GAMEPAD_START,
        XINPUT_GAMEPAD_TRIGGER_THRESHOLD, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE,
        XINPUT_VIBRATION, XInputGetState, XInputSetState,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::*;

    /// Asking XInput about an empty slot is slow; look again this often.
    const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);

    type GetState = unsafe extern "system" fn(u32, *mut XINPUT_STATE) -> u32;
    type SetState = unsafe extern "system" fn(u32, *const XINPUT_VIBRATION) -> u32;

    fn gameinput_shim() -> Option<(GetState, SetState)> {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        static API: std::sync::OnceLock<Option<(GetState, SetState)>> = std::sync::OnceLock::new();
        *API.get_or_init(|| {
            if !std::env::var_os("VICTORY_GAMEPAD_SHIM").is_some_and(|v| v == "1") {
                return None;
            }
            // Load only the installed GameInput DLL. Keep it loaded for the
            // lifetime of the cached, ABI-compatible XInput function pointers.
            unsafe {
                let module = LoadLibraryW(windows_sys::w!(r"C:\Program Files\Microsoft GameInput\x64\XInput1_3.dll"));
                if module.is_null() {
                    return None;
                }
                match (GetProcAddress(module, c"XInputGetState".as_ptr().cast()),
                       GetProcAddress(module, c"XInputSetState".as_ptr().cast())) {
                    (Some(get), Some(set)) => Some((
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, GetState>(get),
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, SetState>(set),
                    )),
                    _ => {
                        FreeLibrary(module);
                        None
                    }
                }
            }
        })
    }

    const BUTTONS: [(u16, u32); 14] = [
        (XINPUT_GAMEPAD_START, MENU),
        (XINPUT_GAMEPAD_BACK, VIEW),
        (XINPUT_GAMEPAD_A, A),
        (XINPUT_GAMEPAD_B, B),
        (XINPUT_GAMEPAD_X, X),
        (XINPUT_GAMEPAD_Y, Y),
        (XINPUT_GAMEPAD_DPAD_UP, UP),
        (XINPUT_GAMEPAD_DPAD_DOWN, DOWN),
        (XINPUT_GAMEPAD_DPAD_LEFT, LEFT),
        (XINPUT_GAMEPAD_DPAD_RIGHT, RIGHT),
        (XINPUT_GAMEPAD_LEFT_SHOULDER, LEFT_SHOULDER),
        (XINPUT_GAMEPAD_RIGHT_SHOULDER, RIGHT_SHOULDER),
        (XINPUT_GAMEPAD_LEFT_THUMB, LEFT_STICK),
        (XINPUT_GAMEPAD_RIGHT_THUMB, RIGHT_STICK),
    ];

    /// Raw values, no dead zone: titles apply their own.
    pub(super) fn convert(pad: &XINPUT_GAMEPAD) -> PadState {
        let stick = |v: i16| (f32::from(v) / 32767.0).max(-1.0);
        PadState {
            buttons: BUTTONS
                .iter()
                .filter(|(host, _)| pad.wButtons & host != 0)
                .fold(0, |all, (_, bit)| all | bit),
            left_trigger: f32::from(pad.bLeftTrigger) / 255.0,
            right_trigger: f32::from(pad.bRightTrigger) / 255.0,
            left_x: stick(pad.sThumbLX),
            left_y: stick(pad.sThumbLY),
            right_x: stick(pad.sThumbRX),
            right_y: stick(pad.sThumbRY),
        }
    }

    /// Button presses and analog input outside the XInput dead zones, in
    /// `PadState` units. This never changes the input the title receives.
    fn pad_active(pad: PadState) -> bool {
        let outside = |x: f32, y: f32, dead_zone: u16| {
            let radius = f32::from(dead_zone) / f32::from(i16::MAX);
            x * x + y * y > radius * radius
        };
        let trigger = f32::from(XINPUT_GAMEPAD_TRIGGER_THRESHOLD) / f32::from(u8::MAX);
        pad.buttons != 0
            || pad.left_trigger > trigger
            || pad.right_trigger > trigger
            || outside(pad.left_x, pad.left_y, XINPUT_GAMEPAD_LEFT_THUMB_DEADZONE)
            || outside(
                pad.right_x,
                pad.right_y,
                XINPUT_GAMEPAD_RIGHT_THUMB_DEADZONE,
            )
    }

    #[derive(Default)]
    struct PadActivity {
        last_reset: Option<Instant>,
    }

    impl PadActivity {
        /// Checks all physical pads once per poll, then returns slot zero
        /// with the scripted keys it would get anyway.
        fn first_pad(
            &mut self,
            pads: &[Option<PadState>; PADS],
            clock: impl FnOnce() -> Instant,
            is_foreground: impl FnOnce() -> bool,
            reset_idle: impl FnOnce(),
            scripted_keys: impl FnOnce() -> Vec<u8>,
        ) -> Option<PadState> {
            if pads.iter().flatten().copied().any(pad_active) {
                let now = clock();
                if self
                    .last_reset
                    .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
                    && is_foreground()
                {
                    reset_idle();
                    self.last_reset = Some(now);
                }
            }
            let mut pad = pads[0]?;
            // Scripted keys also press the first pad's buttons: with a real
            // pad connected, the title's start screen sees no stand-in pad.
            for vk in scripted_keys() {
                if let Some(&(_, button)) = FALLBACK_BUTTONS.iter().find(|(key, _)| *key == vk) {
                    pad.buttons |= button;
                }
            }
            Some(pad)
        }
    }

    fn reset_idle_timers() {
        // SAFETY: supported flags combined without ES_CONTINUOUS, so this
        // only restarts the current display and system idle timers.
        unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
    }

    #[derive(Default)]
    pub(super) struct Host {
        empty_until: [Option<Instant>; PADS],
        shim_slots: [bool; PADS],
        mouse: MouseState,
        menu_cursor: Option<(i32, i32)>,
        /// The input snapshot for this poll and the HID connection owning each slot.
        pads: [Option<PadState>; PADS],
        hid_slots: [Option<u64>; PADS],
        pad_activity: PadActivity,
        clip_checked_at: Option<Instant>,
        wheel_confirm: super::WheelConfirm,
        wheel_opener: super::WheelOpener,
        blocked_mouse: u8,
        mouse_held_in_phone: u8,
        phone_navigation: super::mnk::PhoneNavigation,
        #[cfg(feature = "diagnostics")]
        phone_hud: super::phone_hud::PhoneHud,
        middle_button: ContextButton,
        stick_hold: super::mnk::StickHold,
        driver_look: super::DriverLook,
    }

    impl Host {
        fn menu_mouse_delta(&mut self) -> Option<(i64, i64)> {
            let position = focused_window().filter(|_| {
                crate::mousehook::input_screen() == crate::mousehook::InputScreen::Menu
                    && !victory_gpu::SETTINGS_MENU_OPEN.load(Ordering::Relaxed)
                    && !crate::modules::lifecycle::key_panel_open()
            }).and_then(|hwnd| {
                let mut point = POINT::default();
                let mut rect = RECT::default();
                // SAFETY: queries the cursor and the focused game's client area.
                let inside = unsafe {
                    GetCursorPos(&mut point) != 0 && ScreenToClient(hwnd, &mut point) != 0
                        && GetClientRect(hwnd, &mut rect) != 0
                } && (rect.left..rect.right).contains(&point.x) && (rect.top..rect.bottom).contains(&point.y);
                inside.then_some((point.x, point.y))
            });
            let last = std::mem::replace(&mut self.menu_cursor, position);
            position.map(|(x, y)| last.map_or((0, 0), |(px, py)| {
                (i64::from(x) - i64::from(px), i64::from(y) - i64::from(py))
            }))
        }

        fn xinput(&mut self, slot: usize) -> Option<PadState> {
            if !super::native_mouse_enabled() && super::mnk::enabled() {
                return None;
            }
            if self.empty_until[slot].is_some_and(|until| Instant::now() < until) {
                return None;
            }
            let mut state = XINPUT_STATE::default();
            // SAFETY: room for the state.
            let through_shim = gameinput_shim()
                .is_some_and(|(get, _)| unsafe { get(slot as u32, &mut state) } == 0);
            self.shim_slots[slot] = through_shim;
            // `VICTORY_GAMEPAD_LOG=1`: say which path answered each slot, once per slot, so a pad
            // that does not work can be told apart from a pad that is not there. GameInput's own
            // XInput says 1167 for every slot when the system one does not see the pad at all.
            if std::env::var_os("VICTORY_GAMEPAD_LOG").is_some_and(|v| v == "1") {
                use std::sync::atomic::{AtomicU8, Ordering};
                static SAID: AtomicU8 = AtomicU8::new(0);
                if SAID.load(Ordering::Relaxed) & (1 << slot) == 0 {
                    let system = unsafe { XInputGetState(slot as u32, &mut state) };
                    SAID.fetch_or(1 << slot, Ordering::Relaxed);
                    if through_shim || system == 0 {
                        tracing::info!(
                            slot,
                            through = if through_shim { "Microsoft GameInput's XInput" } else { "the system XInput" },
                            buttons = format_args!("{:#x}", state.Gamepad.wButtons),
                            left_x = state.Gamepad.sThumbLX,
                            right_x = state.Gamepad.sThumbRX,
                            "VICTORY_GAMEPAD_LOG: a pad answered this slot"
                        );
                    } else {
                        tracing::info!(
                            slot,
                            system = system,
                            gameinput = "no pad in this slot either",
                            "VICTORY_GAMEPAD_LOG: no pad answered this slot"
                        );
                    }
                }
            }
            if !self.shim_slots[slot] && unsafe { XInputGetState(slot as u32, &mut state) } != 0 {
                self.empty_until[slot] = Some(Instant::now() + EMPTY_SLOT_RECHECK);
                return None;
            }
            self.empty_until[slot] = None;
            Some(convert(&state.Gamepad))
        }
    }

    impl Source for Host {
        fn mouse(&mut self) -> Option<MouseState> {
            let (delta, blocked) = if super::pc_input_profile() {
                (self.menu_mouse_delta()?, self.blocked_mouse)
            } else {
                (crate::modules::lifecycle::captured_mouse_delta()?, 0)
            };
            let menu_open = victory_gpu::SETTINGS_MENU_OPEN.load(std::sync::atomic::Ordering::Relaxed);
            let buttons = if menu_open {
                0
            } else {
                [0x01, 0x02, 0x04, 0x05, 0x06].into_iter().enumerate()
                    // SAFETY: virtual-key state query.
                    .fold(0, |bits, (i, vk)| {
                        let down = blocked & (1 << vk) == 0 && unsafe { GetAsyncKeyState(vk) } < 0;
                        bits | (u32::from(down) << i)
                    })
            };
            Some(super::apply_mouse_sample(&mut self.mouse, delta, buttons, menu_open))
        }
        fn overlay(&mut self, pads: &[Option<PadState>; PADS], keys: &[KeyState]) -> PadOverlay {
            let f1_open = victory_gpu::SETTINGS_MENU_OPEN.load(std::sync::atomic::Ordering::Relaxed)
                || crate::modules::lifecycle::key_panel_open();
            let prev_f1_open = super::WAS_MENU_OPEN.swap(f1_open, Ordering::Relaxed);
            if f1_open || prev_f1_open {
                crate::mousehook::sync_vehicle_auto_center_from_env();
            }
            let focused = focused_window();
            if let Some(hwnd) = focused {
                super::GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
            }
            let pc = super::pc_input_profile();
            let screen = crate::mousehook::input_screen();
            let in_menu = screen != crate::mousehook::InputScreen::Play;
            // The phone HUD shares the live scene with walking and driving.
            let phone = pc && !in_menu && crate::mousehook::is_phone_active();
            let map_open = pc && in_menu && crate::mousehook::is_map_active();
            let want = super::should_capture_mouse(
                super::native_mouse_enabled(),
                super::USER_WANT_CAPTURE.load(Ordering::Relaxed),
                focused.is_some() && !f1_open && !crate::modules::lifecycle::mouse_dragging(),
                in_menu,
            );
            super::apply_effective_capture(focused.unwrap_or(std::ptr::null_mut()), want, false);
            let seat = crate::mousehook::vehicle_seat_in(screen);
            let captured = super::mouse_captured();
            let wheel_active = captured && crate::mousehook::is_radial_wheel_active();
            let allow_stick_mode = pc && screen.allows_stick_input() && focused.is_some()
                && !f1_open && !phone && !map_open && !wheel_active;
            // SAFETY: plain Win32 queries, only while our window has focus.
            let (mut mouse, alt) = if focused.is_some() {
                let mouse = [1, 2, 4, 5, 6].into_iter().fold(0u8, |bits, vk| {
                    bits | (u8::from(unsafe { GetAsyncKeyState(vk) } < 0) << vk)
                });
                (mouse, unsafe { GetAsyncKeyState(0x12) } < 0)
            } else {
                (0, false)
            };
            let lmb_mask = 1 << VK_LBUTTON;
            if mouse & lmb_mask == 0 {
                super::on_lbutton_up();
            }
            if f1_open || prev_f1_open {
                self.blocked_mouse |= mouse;
            }
            self.blocked_mouse &= mouse;
            mouse &= !self.blocked_mouse;
            if super::SWALLOW_LMB.load(Ordering::Relaxed) {
                mouse &= !lmb_mask;
            }
            let pc_follow = pc && !crate::mousehook::vehicle_auto_center_disabled();
            let driver_follow = pc_follow && seat.uses_driving_controls();
            let menu_keys = in_menu && !f1_open && focused.is_some();
            let phone_controls = phone && !f1_open && focused.is_some();
            let raw_rmb = mouse & (1 << VK_RBUTTON) != 0;
            if pc && focused.is_some() && !f1_open && !menu_keys {
                mouse = super::mouse_bindings_after_phone(&mut self.mouse_held_in_phone, mouse, phone_controls);
            }
            let lmb = mouse & lmb_mask != 0;
            let rmb = mouse & (1 << VK_RBUTTON) != 0;
            let mmb = mouse & (1 << VK_MBUTTON) != 0;
            let contextual_phone = pc && super::mnk::contextual_phone_wheel();
            let bind_mouse = if captured || menu_keys || phone_controls {
                mouse
            } else if !f1_open {
                mouse & 0x60
            } else {
                0
            };
            let mut input_context = super::mnk::InputContext {
                seat, menu: menu_keys, radial: wheel_active, allow_stick_mode,
                phone: phone_controls,
                phone_page: self.phone_navigation.page,
                ..Default::default()
            };
            // Check physical Confirm/Back before a queued wheel notch can be
            // attached to the previous page or impersonate those buttons.
            let pre_sampled = contextual_phone && phone_controls;
            let mut native = pre_sampled.then(|| super::mnk::native_input(keys, bind_mouse, input_context)).flatten();
            if contextual_phone {
                let buttons = pads.iter().flatten().fold(
                    native.as_ref().map_or(0, |input| input.pad.buttons),
                    |bits, pad| bits | pad.buttons,
                );
                let first_open = phone_controls && !self.phone_navigation.is_open();
                if self.phone_navigation.context_changed(phone_controls, buttons) {
                    super::mnk::phone_scroll_transition(phone_controls, first_open);
                    #[cfg(feature = "diagnostics")]
                    if phone_controls {
                        self.phone_hud.invalidate();
                    }
                }
            }
            #[cfg(feature = "diagnostics")]
            let (phone_page, phone_page_pending) = self.phone_hud.page(focused.filter(|_| phone_controls));
            #[cfg(not(feature = "diagnostics"))]
            let (phone_page, phone_page_pending) = (None, false);
            if let Some(page) = phone_page
                && self.phone_navigation.page != page
            {
                if contextual_phone {
                    self.phone_navigation.wheel_page(None);
                }
                self.phone_navigation.page = page;
                tracing::debug!(?page, "PC phone page recognized from HUD");
            }
            let (mut scroll, phone_wheel) = super::mnk::native_scroll_pad(super::mnk::ScrollContext {
                in_menu: menu_keys,
                map_open,
                radial: wheel_active,
                aiming: captured && rmb && !seat.uses_driving_controls(),
                alt,
                phone: phone_controls,
                confirmed_page: phone_page,
                phone_page_pending,
            });
            let wheel_page = self.phone_navigation.wheel_page(phone_wheel);
            if pc && (!pre_sampled || phone_wheel.is_some() || wheel_page != input_context.phone_page) {
                input_context.phone_page = wheel_page;
                input_context.phone_wheel = phone_wheel;
                native = super::mnk::native_input(keys, bind_mouse, input_context);
            }
            if pc && !contextual_phone && focused.is_some() && !f1_open && !menu_keys {
                let buttons = pads.iter().flatten().fold(
                    native.as_ref().map_or(0, |input| input.pad.buttons),
                    |bits, pad| bits | pad.buttons,
                );
                self.phone_navigation.observe(phone_controls, buttons, phone_page);
            }
            let radio_mouse_horizontal = native.as_ref().is_some_and(|input| input.stick_modifier);
            let manual_sticks = native.as_ref().is_some_and(|input| input.manual_sticks);
            let right_stick = super::sample_mouse_stick(manual_sticks);
            if let Some(input) = native.as_mut().filter(|input| input.manual_sticks) {
                (input.pad.right_x, input.pad.right_y) = right_stick;
            }
            let allow_locks = allow_stick_mode && !manual_sticks;
            let allow_reel = allow_locks && captured
                && matches!(seat, VehicleSeat::None | VehicleSeat::Passenger);
            let stick_override = self.stick_hold.sample(
                (super::now() / 1000) as u32,
                super::STICK_PAD_READS.load(Ordering::Relaxed),
                keys,
                allow_reel,
                allow_locks,
            );
            let rotating = matches!(stick_override, Some(Stick::Right(..)));
            if super::STICK_ROTATING.swap(rotating, Ordering::Relaxed) != rotating {
                tracing::info!(active = rotating, "PC right stick rotation");
            }
            let middle = if pc {
                let middle_context = if !wheel_active && !phone && captured
                    && matches!(seat, VehicleSeat::None | VehicleSeat::Passenger)
                    && !native.as_ref().is_some_and(|input| input.middle_bound)
                {
                    MouseAction::Triggers
                } else {
                    MouseAction::None
                };
                self.middle_button.update(mmb || focused.is_none(), middle_context).0
            } else {
                MouseAction::None
            };
            let mapped_keys = native.as_ref().map(|input| input.pad);
            if !captured {
                self.driver_look = DriverLook::default();
                super::publish_vehicle_look(VehicleLook::Normal);
                self.clip_checked_at = None;
                self.wheel_confirm = super::WheelConfirm::default();
                self.wheel_opener = super::WheelOpener::default();
                return PadOverlay {
                    pad: scroll,
                    mapped_keys,
                    seat,
                    stick_override,
                    manual_sticks,
                    ..Default::default()
                };
            }
            let instant = Instant::now();
            if self.clip_checked_at.is_none_or(|last| instant.duration_since(last) >= Duration::from_millis(250))
                && let Some(hwnd) = focused
            {
                super::refresh_cursor_clip(hwnd);
                self.clip_checked_at = Some(instant);
            }
            let fallback = mapped_keys.unwrap_or_else(|| super::fallback_for_seat(keys, seat));
            let (buttons, left_trigger, right_trigger) = if mapped_keys.is_some() {
                let chord = if middle == MouseAction::Triggers { 1.0 } else { 0.0 };
                (0, chord, chord)
            } else if pc {
                super::pc_mouse_mapping(seat, wheel_active, lmb, rmb, middle == MouseAction::Triggers)
            } else {
                super::overlay_mouse_mapping(seat, wheel_active, lmb, rmb, mmb)
            };
            if pc {
                let keyboard_look = native.as_ref().map_or(
                    fallback.buttons & (RIGHT_STICK | RIGHT_SHOULDER) != 0,
                    |input| input.vehicle_look_button,
                );
                let pad_looking = pc_follow && pads.iter().flatten().any(|pad| {
                    pad.right_x.hypot(pad.right_y) > 0.2 || pad.buttons & RIGHT_STICK != 0
                        || match seat {
                            VehicleSeat::Passenger => pad.left_trigger > 0.2,
                            VehicleSeat::Driver | VehicleSeat::BoatDriver | VehicleSeat::BicycleRider => {
                                pad.buttons & RIGHT_SHOULDER != 0
                            }
                            _ => false,
                        }
                });
                let manual = manual_sticks || stick_override.is_some()
                    || (driver_follow && raw_rmb) || rmb || pad_looking
                    || keyboard_look
                    || (mapped_keys.is_none() && lmb);
                let driver_look = self.driver_look.update(super::now(), driver_follow && !wheel_active, manual);
                let passenger_aim = seat == VehicleSeat::Passenger
                    && (rmb || middle == MouseAction::Triggers || pad_looking);
                let vehicle_wheel = wheel_active && seat != VehicleSeat::None;
                let look = if pc_follow && (passenger_aim || vehicle_wheel) {
                    VehicleLook::Manual
                } else {
                    driver_look
                };
                super::publish_vehicle_look(look);
            }
            let held = pads.iter().flatten().fold(fallback.buttons | buttons, |bits, pad| bits | pad.buttons);
            let now_us = super::now();
            let radio_opening = pc && self.wheel_opener.sample(held, wheel_active, now_us);
            let click = pc && super::WHEEL_CONFIRM.swap(false, Ordering::AcqRel);
            let wheel = {
                let mut ws = super::lock(&super::WHEEL_STATE);
                if wheel_active || ws.active {
                    let dx = super::RAW_DX.swap(0, Ordering::AcqRel);
                    let dy = super::RAW_DY.swap(0, Ordering::AcqRel);
                    *super::lock(&super::BLEND_LATCH) = (0, 0, 0, 0);
                    let (base_lt, base_rt) = super::effective_base_triggers(
                        super::one_pad(),
                        pads,
                        fallback,
                        left_trigger,
                        right_trigger,
                    );
                    let ctx = super::WheelStepCtx {
                        now_us,
                        engine_time_ms: crate::mousehook::engine_time_ms(),
                        pad_delivered_ts: super::PAD_DELIVERED_TS.load(Ordering::Relaxed),
                        base_lt,
                        base_rt,
                        radio_opening,
                        radio_mouse_horizontal,
                    };
                    let out = super::step_radial_wheel(
                        &mut ws,
                        wheel_active,
                        dx,
                        dy,
                        super::wheel_sensitivity(),
                        ctx,
                    );
                    if pc {
                        scroll.buttons |= self.wheel_confirm.update(wheel_active, click, ctx);
                    }
                    out
                } else {
                    self.wheel_confirm = super::WheelConfirm::default();
                    super::RadialWheelOut::default()
                }
            };
            scroll.buttons |= buttons;
            scroll.left_trigger = scroll.left_trigger.max(left_trigger);
            scroll.right_trigger = scroll.right_trigger.max(right_trigger);
            (scroll.right_x, scroll.right_y) = (wheel.right_x, wheel.right_y);
            PadOverlay {
                pad: scroll,
                mapped_keys,
                lt_override: wheel.lt_override,
                rt_override: wheel.rt_override,
                seat,
                stick_override: wheel.scroll_stick.or(stick_override),
                manual_sticks,
            }
        }

        fn pad(&mut self, slot: usize) -> Option<PadState> {
            if controls() == Controls::Keyboard {
                return None;
            }
            // XInput first; HID pads take the slots XInput leaves free: PlayStation pads (PS4
            // and PS5; `VICTORY_DUALSENSE`: 0 off, 1 both) and generic ones (no-name USB pads
            // and the like; `VICTORY_GENERIC_PADS=0` off), which follow `VICTORY_DUALSENSE`'s
            // 1 too. The F1 menu's DualSense source: both, no XInput.
            if slot == 0 {
                use super::playstation::Mode;
                // Mouse and keyboard owns the gameplay slot: no XInput pad there.
                let mnk = super::mnk::enabled();
                let dualsense_only = controls() == Controls::DualSense;
                let xinput = if dualsense_only || mnk { [None; PADS] } else { std::array::from_fn(|slot| self.xinput(slot)) };
                let sony = if dualsense_only { Mode::Both } else { super::playstation::mode() };
                let generic = super::generic::enabled();
                let hid_mode = if sony == Mode::Off && generic { Mode::Auto } else { sony };
                self.pads = super::playstation::slots(hid_mode, xinput, &mut self.hid_slots, || {
                    let mut pads =
                        if sony == Mode::Off { Vec::new() } else { super::playstation::pads() };
                    if generic {
                        pads.extend(super::generic::pads());
                    }
                    pads
                });
                // A Stadia controller takes the first slot XInput and the
                // PlayStation pads leave empty (`VICTORY_HID_PADS=0`: not).
                if let Some(stadia) = super::stadia::latest()
                    && let Some(free) = self.pads.iter_mut().find(|p| p.is_none())
                {
                    *free = Some(stadia);
                }
                return self.pad_activity.first_pad(
                    &self.pads,
                    Instant::now,
                    focused,
                    reset_idle_timers,
                    scripted,
                );
            }
            self.pads[slot]
        }

        fn keys(&mut self) -> Vec<KeyState> {
            // The F1 settings menu takes the keyboard while it is shown.
            if matches!(controls(), Controls::Gamepad | Controls::DualSense)
                || victory_gpu::SETTINGS_MENU_OPEN.load(std::sync::atomic::Ordering::Relaxed)
                || crate::modules::lifecycle::key_panel_open()
            {
                return Vec::new();
            }
            let mut down = scripted();
            let scripted_keys = down.len();
            if focused() {
                // Left/right modifier keys only, as devices report them; no
                // mouse buttons (below 0x08).
                let held: Vec<u8> = (0x08..=0xFE_u8)
                    .filter(|vk| !matches!(*vk, 0x77 | 0x78) && !(0x10..=0x12).contains(vk) && !down.contains(vk))
                    // SAFETY: plain queries.
                    .filter(|&vk| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0)
                    .collect();
                down.extend(held);
            }
            down.into_iter()
                .enumerate()
                .map(|(i, vk)| KeyState {
                    // A scripted letter is the stand-in pad's key of that
                    // name, where a US layout has it (`pad_key`).
                    scan_code: (i < scripted_keys).then_some(vk).and_then(super::letter_position).unwrap_or_else(|| {
                        // SAFETY: plain query.
                        unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) }
                    }),
                    virtual_key: vk,
                    // shortcut: no characters (code point 0);
                    // the title reads scan codes and virtual keys only.
                    ..Default::default()
                })
                .collect()
        }

        fn rumble(&mut self, slot: usize, low: u16, high: u16) {
            // A slot a HID pad has is one XInput left empty. Generic pads do not rumble.
            if let Some(id) = self.hid_slots[slot] {
                if id & super::generic::ID == 0 {
                    super::playstation::rumble(id, low, high);
                }
                return;
            }
            if matches!(controls(), Controls::Keyboard | Controls::DualSense) {
                return;
            }
            let speeds = XINPUT_VIBRATION {
                wLeftMotorSpeed: low,
                wRightMotorSpeed: high,
            };
            // SAFETY: a valid vibration; an empty slot just fails.
            unsafe {
                if self.shim_slots[slot] && let Some((_, set)) = gameinput_shim() {
                    set(slot as u32, &speeds);
                } else {
                    XInputSetState(slot as u32, &speeds);
                }
            }
        }
    }

    /// A scripted key's virtual key: a letter, a digit, or `Enter`, `Esc`,
    /// `Tab`, `Back`, `Up`, `Down`, `Left`, `Right`.
    fn key_code(name: &str) -> Option<u8> {
        Some(match name.trim() {
            "Enter" => 0x0D,
            "Esc" => 0x1B,
            "Tab" => 0x09,
            "Back" => 0x08,
            "Up" => 0x26,
            "Down" => 0x28,
            "Left" => 0x25,
            "Right" => 0x27,
            k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => k.as_bytes()[0].to_ascii_uppercase(),
            _ => return None,
        })
    }

    /// `VICTORY_KEYS_FROM=world`: scripted keys count from the world's first
    /// frame (the first of 500 draws or more, `victory_gpu::world_since`)
    /// instead of from when input starts, and none is pressed before it. A
    /// route then begins at the same place whatever the loading took.
    fn from_world() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            let on = std::env::var("VICTORY_KEYS_FROM").is_ok_and(|v| v.trim().eq_ignore_ascii_case("world"));
            if on {
                tracing::info!("scripted keys count from the world's first frame (VICTORY_KEYS_FROM=world)");
            }
            on
        })
    }

    /// What `VICTORY_KEYS` times count from: when input started, or with
    /// [`from_world`] the world's first frame (none before it).
    fn script_base(start: Instant, world: Option<Instant>, from_world: bool) -> Option<Instant> {
        if from_world { world } else { Some(start) }
    }

    /// Debugging aid: `VICTORY_KEYS=<seconds>:<key>,...` holds each key for
    /// 0.2 s that long after input starts (`<from>-<to>:<key>`: all that
    /// time; with `VICTORY_KEYS_FROM=world`, after the world's first frame),
    /// with or without focus. Keys as [`key_code`] names them (the stand-in
    /// pad's table maps them to buttons). Also the keys of [`live`]
    /// (`VICTORY_KEYS_FILE`).
    fn scripted() -> Vec<u8> {
        static SCRIPT: LazyLock<(Instant, Vec<(Duration, Duration, u8)>)> = LazyLock::new(|| {
            let list = std::env::var("VICTORY_KEYS").unwrap_or_default();
            let keys = list.split(',').filter_map(|entry| {
                let (at, key) = entry.split_once(':')?;
                let vk = key_code(key)?;
                let time = |t: &str| Duration::try_from_secs_f64(t.trim().parse().ok()?).ok();
                let (from, to) = match at.split_once('-') {
                    Some((from, to)) => (time(from)?, time(to)?),
                    None => (time(at)?, time(at)? + Duration::from_millis(200)),
                };
                Some((from, to, vk))
            });
            (Instant::now(), keys.collect())
        });
        let (start, keys) = &*SCRIPT;
        let mut down: Vec<u8> = match script_base(*start, None, from_world()) {
            Some(base) => {
                let now = base.elapsed();
                keys.iter().filter(|&&(from, to, _)| (from..to).contains(&now)).map(|&(_, _, vk)| vk).collect()
            }
            None => Vec::new(),
        };
        for vk in live() {
            if !down.contains(&vk) {
                down.push(vk);
            }
        }
        down
    }

    /// A key [`live`] holds: from `from` for `hold`.
    struct LiveKey {
        from: Instant,
        hold: Duration,
        vk: u8,
    }

    /// One line of `VICTORY_KEYS_FILE`: `<key> [<hold s> [<after s>]]`, held
    /// 0.2 s by default, starting `after` seconds after it is read (0 by
    /// default). `None` for a line that says nothing of the kind.
    fn live_line(line: &str, read: Instant) -> Option<LiveKey> {
        let mut words = line.split_whitespace();
        let vk = key_code(words.next()?)?;
        let mut seconds = || words.next().and_then(|w| w.parse::<f64>().ok()).and_then(|s| Duration::try_from_secs_f64(s).ok());
        let hold = seconds().unwrap_or(Duration::from_millis(200)).min(Duration::from_secs(60));
        let after = seconds().unwrap_or_default().min(Duration::from_secs(600));
        Some(LiveKey { from: read + after, hold, vk })
    }

    /// Debugging aid for a driver outside the process:
    /// `VICTORY_KEYS_FILE=<file>`, a text file the driver appends lines to
    /// while the title runs, each `<key> [<hold seconds> [<after seconds>]]`
    /// (keys as [`key_code`] names them), e.g. `Enter`, `W 3` (walk ahead for
    /// three seconds) or `Enter 0.2 5`. A thread of ours reads what was
    /// appended every 50 ms; lines in the file before the run are skipped.
    /// With or without focus, as [`scripted`]; not held back by
    /// `VICTORY_KEYS_FROM` (a driver passes the menus this way). The keys
    /// held now.
    fn live() -> Vec<u8> {
        use std::io::{Read, Seek, SeekFrom};
        use std::sync::Mutex;
        static KEYS: Mutex<Vec<LiveKey>> = Mutex::new(Vec::new());
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let Some(path) = std::env::var_os("VICTORY_KEYS_FILE") else { return };
            tracing::info!(file = %std::path::Path::new(&path).display(), "keys are read from a file as it grows (VICTORY_KEYS_FILE)");
            let _ = std::thread::Builder::new().name("victory-keys-file".into()).spawn(move || {
                // Skip what is there already.
                let mut at = std::fs::metadata(&path).map_or(0, |m| m.len());
                let mut rest = String::new();
                loop {
                    std::thread::sleep(Duration::from_millis(50));
                    let Ok(mut file) = std::fs::File::open(&path) else { continue };
                    let len = file.metadata().map_or(0, |m| m.len());
                    if len < at {
                        // Emptied or replaced: read it from the start.
                        at = 0;
                        rest.clear();
                    }
                    if len == at || file.seek(SeekFrom::Start(at)).is_err() {
                        continue;
                    }
                    let mut bytes = Vec::new();
                    let Ok(n) = file.read_to_end(&mut bytes) else { continue };
                    at += n as u64;
                    rest.push_str(&String::from_utf8_lossy(&bytes));
                    let read = Instant::now();
                    // Whole lines only; a line still being written waits.
                    let Some(end) = rest.rfind('\n') else { continue };
                    let lines: String = rest.drain(..=end).collect();
                    let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
                    for line in lines.lines().filter(|l| !l.trim().is_empty()) {
                        match live_line(line, read) {
                            Some(key) => keys.push(key),
                            None => tracing::warn!(line, "VICTORY_KEYS_FILE: not a key line"),
                        }
                    }
                }
            });
        });
        let now = Instant::now();
        let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
        keys.retain(|k| now < k.from + k.hold);
        keys.iter().filter(|k| k.from <= now).map(|k| k.vk).collect()
    }

    #[test]
    fn live_key_lines() {
        let t = Instant::now();
        let k = live_line("Enter", t).unwrap();
        assert_eq!((k.vk, k.from, k.hold), (0x0D, t, Duration::from_millis(200)));
        let k = live_line("  w 3  ", t).unwrap();
        assert_eq!((k.vk, k.hold), (b'W', Duration::from_secs(3)));
        let k = live_line("Up 0.5 2", t).unwrap();
        assert_eq!((k.vk, k.from, k.hold), (0x26, t + Duration::from_secs(2), Duration::from_millis(500)));
        // Holds are kept to a minute; unknown keys and bad numbers say nothing or fall back.
        assert_eq!(live_line("S 999", t).unwrap().hold, Duration::from_secs(60));
        assert_eq!(live_line("D x", t).unwrap().hold, Duration::from_millis(200));
        assert!(live_line("Shift", t).is_none());
        assert!(live_line("", t).is_none());
    }

    #[test]
    fn keys_from_the_world() {
        let t = Instant::now();
        let world = t + Duration::from_secs(90);
        // VICTORY_KEYS: from input's start, or from the world (nothing before it).
        assert_eq!(script_base(t, None, false), Some(t));
        assert_eq!(script_base(t, Some(world), false), Some(t));
        assert_eq!(script_base(t, None, true), None);
        assert_eq!(script_base(t, Some(world), true), Some(world));
    }

    /// The foreground window is one of ours (the title's or our fallback).
    fn focused() -> bool {
        focused_window().is_some()
    }

    fn focused_window() -> Option<HWND> {
        let mut process = 0;
        // SAFETY: plain queries; a null window gives process 0.
        unsafe {
            let window = GetForegroundWindow();
            GetWindowThreadProcessId(window, &mut process);
            (process == GetCurrentProcessId()).then_some(window)
        }
    }

    #[test]
    fn all_physical_pad_slots_share_one_idle_reset_per_second() {
        let mut activity = PadActivity::default();
        let start = Instant::now();
        let pressed = Some(PadState {
            buttons: A,
            ..Default::default()
        });
        let pads = [None, pressed, pressed, None];
        let mut resets = 0;
        for (ms, expected) in [(0, 1), (999, 1), (1000, 2)] {
            let first = activity.first_pad(
                &pads,
                || start + Duration::from_millis(ms),
                || true,
                || resets += 1,
                Vec::new,
            );
            assert_eq!(first, None);
            assert_eq!(resets, expected);
        }
    }

    #[test]
    fn pad_idle_reset_uses_normalized_xinput_thresholds() {
        let quiet = PadState {
            left_x: 7848.0 / 32767.0,
            right_y: -8689.0 / 32767.0,
            left_trigger: 30.0 / 255.0,
            right_trigger: 29.0 / 255.0,
            ..Default::default()
        };
        let mut activity = PadActivity::default();
        for pads in [[None; PADS], [Some(quiet); PADS]] {
            assert_eq!(
                activity.first_pad(
                    &pads,
                    Instant::now,
                    || true,
                    || panic!("idle input reset the timers"),
                    Vec::new,
                ),
                pads[0]
            );
        }
        for pad in [
            PadState {
                left_x: 7850.0 / 32767.0,
                ..quiet
            },
            PadState {
                right_y: -8690.0 / 32767.0,
                ..quiet
            },
            PadState {
                left_trigger: 31.0 / 255.0,
                ..quiet
            },
            PadState {
                right_trigger: 31.0 / 255.0,
                ..quiet
            },
            PadState {
                left_x: 0.2,
                left_y: 0.2,
                ..quiet
            },
        ] {
            assert!(pad_active(pad));
        }
    }

    #[test]
    fn a_background_pad_does_not_reset_idle_or_delay_the_first_foreground_reset() {
        let mut activity = PadActivity::default();
        let now = Instant::now();
        let pad = Some(PadState {
            buttons: B,
            ..Default::default()
        });
        let pads = [pad, None, None, None];
        let mut resets = 0;
        for (foreground, expected) in [(false, 0), (true, 1)] {
            let first = activity.first_pad(&pads, || now, || foreground, || resets += 1, Vec::new);
            assert_eq!(first, pad);
            assert_eq!(resets, expected);
        }
    }

    #[test]
    fn scripted_buttons_are_delivered_without_resetting_idle() {
        let mut activity = PadActivity::default();
        let pads = [Some(PadState::default()), None, None, None];
        let first = activity.first_pad(
            &pads,
            Instant::now,
            || true,
            || panic!("a scripted button reset the timers"),
            || vec![0x0D], // Enter -> A
        );
        assert_eq!(
            first,
            Some(PadState {
                buttons: A,
                ..Default::default()
            })
        );
        assert_eq!(pads[0], Some(PadState::default()));
    }

    #[test]
    fn host_pads_convert_to_console_pads() {
        let pad = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_START | XINPUT_GAMEPAD_DPAD_LEFT,
            bLeftTrigger: 255,
            sThumbLX: -32768,
            sThumbLY: 32767,
            ..Default::default()
        };
        let state = convert(&pad);
        assert_eq!(state.buttons, A | MENU | LEFT);
        assert_eq!(
            (
                state.left_trigger,
                state.left_x,
                state.left_y,
                state.right_x
            ),
            (1.0, -1.0, 1.0, 0.0)
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::HleResolver;
    use crate::HostPolicy;
    use victory_loader::Provenance;
    use victory_pe::ImportSymbol;

    #[cfg(windows)]
    #[test]
    fn pc_driver_camera_returns_to_follow_only_after_manual_control_is_released() {
        use VehicleLook::{Follow, Manual, Normal, ReleaseHold};
        let mut view = DriverLook::default();
        assert_eq!(view.update(100_000, true, false), Follow);
        assert_eq!(view.update(120_000, true, true), Manual);
        assert_eq!(view.update(480_000, true, true), Manual);
        assert_eq!(view.update(729_999, true, false), ReleaseHold);
        assert_eq!(view.update(730_000, true, false), Follow);
        assert_eq!(view.update(900_000, true, true), Manual);
        assert_eq!(view.update(910_000, false, false), Normal);
        assert_eq!(view.update(920_000, true, false), Follow);

        assert!(look_blocks_mouse(Follow as u8));
        assert!(look_blocks_mouse(ReleaseHold as u8));
        assert!(!look_blocks_mouse(Manual as u8));
        assert!(!look_blocks_mouse(Normal as u8));
    }

    #[cfg(windows)]
    #[test]
    fn pc_mouse_never_sends_a_pedal_from_the_driver_mouse() {
        assert_eq!(pc_mouse_mapping(VehicleSeat::Driver, false, false, true, false), (0, 0.0, 0.0));
        assert_eq!(pc_mouse_mapping(VehicleSeat::Driver, false, true, true, false), (RIGHT_SHOULDER, 0.0, 0.0));
        assert_eq!(pc_mouse_mapping(VehicleSeat::Driver, true, true, true, false), (0, 0.0, 0.0));
        assert_eq!(pc_mouse_mapping(VehicleSeat::Passenger, false, true, false, false), (0, 0.0, 1.0));
        assert_eq!(pc_mouse_mapping(VehicleSeat::None, false, false, false, true), (0, 1.0, 1.0));
        assert_eq!(pc_mouse_mapping(VehicleSeat::None, true, true, true, false), (0, 0.0, 0.0));
    }

    #[cfg(windows)]
    #[test]
    fn pc_middle_button_does_not_carry_actions_into_another_context() {
        use MouseAction::{None, Triggers};
        let mut middle = ContextButton::default();
        assert_eq!(middle.update(true, None), (None, true));
        assert_eq!(middle.update(true, Triggers), (None, false));
        assert_eq!(middle.update(false, Triggers), (None, false));
        assert_eq!(middle.update(true, Triggers), (Triggers, true));
        assert_eq!(middle.update(true, None), (None, false));
    }

    #[cfg(windows)]
    #[test]
    fn phone_mouse_buttons_require_release_before_aiming_or_firing() {
        let (left, right, side) = (1 << 1, 1 << 2, 1 << 6);
        let mut held = 0;
        let mut sample = |mouse, phone| mouse_bindings_after_phone(&mut held, mouse, phone);
        assert_eq!(sample(left, false), left);
        assert_eq!(sample(left | right | side, true), left | right | side);
        assert_eq!(sample(left | right | side, true), left | right | side);
        assert_eq!(sample(left | right | side, false), side);
        assert_eq!(sample(right, false), 0);
        assert_eq!(sample(left | right, false), left);
        assert_eq!(sample(left, false), left);
        assert_eq!(sample(left | right, false), left | right);
    }

    #[cfg(windows)]
    #[test]
    fn quick_select_confirmation_keeps_both_wheel_openers_held() {
        let now = |t, game_ms, delivered| WheelStepCtx {
            now_us: t, engine_time_ms: Some(game_ms), pad_delivered_ts: delivered, ..Default::default()
        };
        for opener in [LEFT_SHOULDER, LEFT] {
            let mut confirm = WheelConfirm::default();
            let mut buttons = |active, click, ctx| {
                let pulse = confirm.update(active, click, ctx);
                PadOverlay::default().apply(PadState {
                    buttons: (if active { opener } else { 0 }) | pulse,
                    ..Default::default()
                }).buttons
            };
            assert_eq!(buttons(true, true, now(2, 1, 0)), opener | A);
            assert_eq!(buttons(true, false, now(80_000, 1, 2)), opener | A);
            assert_eq!(buttons(true, false, now(80_001, 2, 2)), opener);
            assert_eq!(buttons(true, true, now(130_001, 3, 80_001)), opener | A);
            assert_eq!(buttons(false, false, now(130_002, 3, 80_001)), 0);
            assert_eq!(buttons(true, false, now(130_003, 3, 80_001)), opener);
        }
    }

    #[cfg(windows)]
    #[test]
    fn quick_select_queues_a_second_tap_until_the_first_tap_is_released() {
        let mut confirm = WheelConfirm::default();
        let ctx = |now_us, engine_ms, pad_delivered_ts| WheelStepCtx {
            now_us, engine_time_ms: Some(engine_ms), pad_delivered_ts, ..Default::default()
        };
        assert_eq!(confirm.update(true, true, ctx(10_000, 1, 0)), A);
        assert_eq!(confirm.update(true, true, ctx(44_000, 1, 10_000)), A);
        assert_eq!(confirm.update(true, false, ctx(82_000, 2, 10_000)), 0);
        assert_eq!(confirm.update(true, false, ctx(105_000, 2, 10_000)), 0);
        assert_eq!(confirm.update(true, false, ctx(145_000, 3, 82_000)), A);
        assert_eq!(confirm.update(true, true, ctx(160_000, 3, 145_000)), A);
        assert_eq!(confirm.update(false, false, ctx(165_000, 3, 145_000)), 0);
        assert_eq!(confirm.update(true, false, ctx(200_000, 4, 165_000)), 0);
    }

    /// The eight entries after the table's first `old_len` (what it had
    /// before they were added) are there, are all different and answer like
    /// the table's unwritten ones: `E_NOTIMPL`, or 0 for a reading's.
    fn assert_room<const N: usize>(table: &super::Table<N>, old_len: usize, reading: bool) {
        assert!(N >= old_len + 8, "{N} entries, {old_len} before");
        let spare = &table.0[old_len..old_len + 8];
        for (i, &entry) in spare.iter().enumerate() {
            assert!(!entry.is_null(), "entry {}", old_len + i);
            assert!(!spare[..i].contains(&entry), "entry {i} repeats");
            if reading {
                type Spare = extern "system" fn(*const std::ffi::c_void) -> usize;
                // SAFETY: a spare entry, which takes the object and returns a value.
                let spare: Spare = unsafe { std::mem::transmute(entry) };
                assert_eq!(spare(std::ptr::null()), 0);
            } else {
                type Spare = extern "system" fn(*const std::ffi::c_void) -> i32;
                // SAFETY: a spare entry, which takes the object and returns a result.
                let spare: Spare = unsafe { std::mem::transmute(entry) };
                assert_eq!(spare(std::ptr::null()), super::E_NOTIMPL);
            }
        }
    }

    #[test]
    fn the_input_table_has_room_after_its_last_method() {
        assert_room(&super::INPUT, 22, false);
    }

    #[test]
    fn the_device_table_has_room_after_its_last_method() {
        // 0xa0 is the last of the table, 21 entries.
        assert_room(&super::DEVICE, 21, false);
    }

    #[test]
    fn the_reading_table_has_room_after_its_last_method() {
        assert_room(&super::READING, 25, true);
    }

    #[derive(Default)]
    struct FakeHost {
        mouse: Option<MouseState>,
        pads: [Option<PadState>; PADS],
        overlay: PadState,
        mapped_keys: Option<PadState>,
        lt_override: Option<f32>,
        rt_override: Option<f32>,
        seat: VehicleSeat,
        keys: Vec<KeyState>,
        rumble: Vec<(usize, u16, u16)>,
    }

    struct Fake(Arc<Mutex<FakeHost>>);

    impl Source for Fake {
        fn mouse(&mut self) -> Option<MouseState> { self.0.lock().unwrap().mouse }
        fn pad_overlay(&mut self) -> PadState {
            self.0.lock().unwrap().overlay
        }
        fn overlay(&mut self, _pads: &[Option<PadState>; PADS], _keys: &[KeyState]) -> PadOverlay {
            let h = self.0.lock().unwrap();
            PadOverlay {
                pad: h.overlay,
                mapped_keys: h.mapped_keys,
                lt_override: h.lt_override,
                rt_override: h.rt_override,
                seat: h.seat,
                ..Default::default()
            }
        }

        fn pad(&mut self, slot: usize) -> Option<PadState> {
            self.0.lock().unwrap().pads[slot]
        }
        fn keys(&mut self) -> Vec<KeyState> {
            self.0.lock().unwrap().keys.clone()
        }
        fn rumble(&mut self, slot: usize, low: u16, high: u16) {
            self.0.lock().unwrap().rumble.push((slot, low, high));
        }
    }

    fn fake() -> (&'static Hub, Arc<Mutex<FakeHost>>) {
        fake_with(false)
    }

    fn fake_with(one_pad: bool) -> (&'static Hub, Arc<Mutex<FakeHost>>) {
        let host = Arc::new(Mutex::new(FakeHost::default()));
        let hub = Hub::new(Box::new(Fake(Arc::clone(&host))), one_pad);
        hub.poll();
        (hub, host)
    }

    fn key(virtual_key: u8) -> KeyState {
        KeyState {
            scan_code: letter_position(virtual_key).unwrap_or(u32::from(virtual_key) + 0x100),
            virtual_key,
            ..Default::default()
        }
    }

    fn slot<F: Copy, T>(object: *const T, offset: usize) -> F {
        // SAFETY: our objects start with their table, which has the slot.
        let f = unsafe { *(*(object as *const *const *const ())).add(offset / 8) };
        // SAFETY: the caller names the slot's signature.
        unsafe { std::mem::transmute_copy(&f) }
    }

    /// Device callbacks seen: device index, current and previous status.
    type Log = Mutex<Vec<(usize, u32, u32)>>;

    extern "system" fn record(
        _token: u64,
        context: *mut c_void,
        device: *const Device,
        _timestamp: u64,
        current: u32,
        previous: u32,
    ) {
        // SAFETY: the test passes its log and one of the hub's devices.
        let (log, index) = unsafe { (&*(context as *const Log), (*device).index) };
        log.lock().unwrap().push((index, current, previous));
    }

    fn register(hub: &Hub, kind: u32, enumeration: u32, log: &Log) -> u64 {
        type Register = extern "system" fn(
            This,
            *const Device,
            u32,
            u32,
            u32,
            *mut c_void,
            Option<DeviceCallback>,
            *mut u64,
        ) -> HRESULT;
        let mut token = 0;
        let context = log as *const Log as *mut c_void;
        let register = slot::<Register, _>(&hub.object, 0x48);
        let hr = register(
            &hub.object,
            std::ptr::null(),
            kind,
            1,
            enumeration,
            context,
            Some(record),
            &mut token,
        );
        assert_eq!(hr, S_OK);
        assert_ne!(token, 0);
        token
    }

    fn result(hr: HRESULT, out: *const c_void) -> Result<*const Reading, HRESULT> {
        if hr == S_OK {
            Ok(out.cast())
        } else {
            assert!(out.is_null());
            Err(hr)
        }
    }

    fn current(hub: &Hub, kind: u32, device: usize) -> Result<*const Reading, HRESULT> {
        type Current = extern "system" fn(This, u32, *const Device, Out) -> HRESULT;
        let mut out = std::ptr::null();
        let hr = slot::<Current, _>(&hub.object, 0x20)(
            &hub.object,
            kind,
            &hub.devices[device],
            &mut out,
        );
        result(hr, out)
    }

    fn walk(hub: &Hub, offset: usize, from: *const Reading) -> Result<*const Reading, HRESULT> {
        type Walk = extern "system" fn(This, *const Reading, u32, *const Device, Out) -> HRESULT;
        let mut out = std::ptr::null();
        let device = reading(from).device;
        let hr =
            slot::<Walk, _>(&hub.object, offset)(&hub.object, from, GAMEPAD_KIND, device, &mut out);
        result(hr, out)
    }

    fn pad(reading: *const Reading) -> PadState {
        let mut state = PadState::default();
        let get =
            slot::<extern "system" fn(*const Reading, *mut PadState) -> bool, _>(reading, 0xb0);
        assert!(get(reading, &mut state));
        state
    }

    #[cfg(windows)]
    #[test]
    fn pc_profile_chords_and_releases_reach_the_titles_gamepad_reading() {
        use super::mnk::InputContext;

        const FIXTURE: &str = "MoveUp=W\nMoveDown=S\nMoveLeft=A\nMoveRight=D\nRT=Mouse1\nLT=Mouse2\n\
            A=Z,Shift,Mouse5\nB=X,Backspace\nX=Space,R\nY=F\nLB=Tab\nRB=Q\nLS=Ctrl\nRS=C\n\
            FocusMode=G\nMenu=Esc\nView=V\nDpadUp=3\nDpadDown=4\n\
            DpadLeft=1,Left\nDpadRight=2,Right\nStickMode=Alt";
        let actual = std::env::var_os("VICTORY_TEST_PC_BINDINGS")
            .map(|path| std::fs::read_to_string(path).expect("read local PC bindings"));
        let profile = actual.as_deref().unwrap_or(FIXTURE);
        let (hub, host) = fake_with(true);
        let rest = PadState::default();
        let foot = InputContext::default();
        let driver = InputContext { seat: VehicleSeat::Driver, ..foot };
        let boat = InputContext { seat: VehicleSeat::BoatDriver, ..foot };
        let bike = InputContext { seat: VehicleSeat::BicycleRider, ..driver };
        let bike_wheel = InputContext { radial: true, ..bike };
        let pilot = InputContext { seat: VehicleSeat::AircraftPilot, ..foot };
        let menu = InputContext { menu: true, ..foot };
        let phone = InputContext { phone: true, ..foot };
        let phone_driver = InputContext { phone: true, ..driver };
        let wheel = InputContext { radial: true, ..driver };
        let (lmb, rmb, side) = (1 << 1, 1 << 2, 1 << 6);
        let buttons = |buttons| PadState { buttons, ..rest };
        let cases: &[(&str, &[u8], u8, InputContext, PadState)] = &[
            ("aim, shoot and move", b"WD", lmb | rmb, foot,
                PadState { left_x: 1.0, left_y: 1.0, left_trigger: 1.0, right_trigger: 1.0, ..rest }),
            ("release only the shot", b"", rmb, foot, PadState { left_trigger: 1.0, ..rest }),
            ("release aim", b"", 0, foot, rest),
            ("sprint", &[0xa0, b'W'], 0, foot, PadState { buttons: A, left_y: 1.0, ..rest }),
            ("jump", b" ", 0, foot, buttons(X)),
            ("interact", b"F", 0, foot, buttons(Y)),
            ("cover", b"Q", 0, foot, buttons(RIGHT_SHOULDER)),
            ("focus", b"G", 0, foot, buttons(LEFT_STICK | RIGHT_STICK)),
            ("focus while accelerating and turning", b"WDG", 0, driver,
                PadState { buttons: LEFT_STICK | RIGHT_STICK, left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("release focus and keep driving", b"WD", 0, driver,
                PadState { left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("focus again while braking", b"SG", 0, driver,
                PadState { buttons: LEFT_STICK | RIGHT_STICK, left_trigger: 1.0, ..rest }),
            ("driving phone ignores focus and keeps the throttle", b"WG", 0, phone_driver,
                PadState { right_trigger: 1.0, ..rest }),
            ("driving wheel ignores focus", b"G", 0, wheel, rest),
            ("accelerate, turn and handbrake", b"WD ", 0, driver,
                PadState { buttons: A, left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("hold 4 to open driving actions while steering", b"WD4", 0, driver,
                PadState { buttons: DOWN, left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("press Space with 4 held while driving", b"WD4 ", 0, driver,
                PadState { buttons: DOWN | X, left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("release Space while keeping the driving action selector held", b"WD4", 0, driver,
                PadState { buttons: DOWN, left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("release the driving action selector and use the handbrake", b"WD ", 0, driver,
                PadState { buttons: A, left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("boat auto-drive uses the X shown by the Space prompt", b" ", 0, boat, buttons(X)),
            ("boat keeps throttle and steering with the configured X alias", b"WDR", 0, boat,
                PadState { buttons: X, left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("release the boat action and keep steering", b"WD", 0, boat,
                PadState { left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("brake and steer", b"SA", rmb, driver, PadState { left_x: -1.0, left_trigger: 1.0, ..rest }),
            ("greet from the car", b"3 ", 0, driver, buttons(UP | X)),
            ("radio and switch tabs", b"1Q", 0, driver, buttons(LEFT | RIGHT_SHOULDER)),
            ("loadout and switch tabs", &[9, b'Q'], 0, wheel, buttons(LEFT_SHOULDER | RIGHT_SHOULDER)),
            ("keep loadout open and confirm", &[9, b'Z'], 0, wheel, buttons(LEFT_SHOULDER | A)),
            ("pedal, steer, keep both wheel keys and confirm with the side button", &[9, b'Q', b'W', b'D'], side, bike_wheel,
                PadState { buttons: LEFT_SHOULDER | RIGHT_SHOULDER | A, left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("release confirm while keeping the wheel and pedals", &[9, b'Q', b'W', b'D'], 0, bike_wheel,
                PadState { buttons: LEFT_SHOULDER | RIGHT_SHOULDER, left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("release wheel opener while riding with the same movement keys", b"WD", 0, bike,
                PadState { left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("pedal, turn and sprint", &[b'W', b'D', 0xa0], 0, bike,
                PadState { buttons: A, left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("pedal and bunny hop", b"W ", 0, bike, PadState { buttons: B, right_trigger: 1.0, ..rest }),
            ("pedal and bunny hop with 4 held", b"W4 ", 0, bike,
                PadState { buttons: B | DOWN, right_trigger: 1.0, ..rest }),
            ("bicycle bell", b"E", 0, bike, buttons(LEFT_STICK)),
            ("bicycle brake", b"S", 0, bike, PadState { left_trigger: 1.0, ..rest }),
            ("dismount with pedal held", b"WF", 0, bike, PadState { buttons: Y, right_trigger: 1.0, ..rest }),
            ("leave bicycle and release pedal", b"W", 0, foot, PadState { left_y: 1.0, ..rest }),
            ("pitch, turn and throttle", b"WD", lmb, pilot,
                PadState { left_x: 1.0, left_y: 1.0, right_trigger: 1.0, ..rest }),
            ("aircraft pitch, roll, opposite shoulder controls and throttle", &[9, b'Q', b'S', b'A'], lmb, pilot,
                PadState { buttons: LEFT_SHOULDER | RIGHT_SHOULDER, left_x: -1.0, left_y: -1.0, right_trigger: 1.0, ..rest }),
            ("release throttle while keeping pitch and shoulder controls", &[9, b'Q', b'S'], 0, pilot,
                PadState { buttons: LEFT_SHOULDER | RIGHT_SHOULDER, left_y: -1.0, ..rest }),
            ("aircraft can deliver independent stick clicks together", &[0xa2, b'C'], 0, pilot,
                buttons(LEFT_STICK | RIGHT_STICK)),
            ("aircraft can release either stick click", b"C", 0, pilot, buttons(RIGHT_STICK)),
            ("the on-foot focus shortcut is inactive in an aircraft", b"G", 0, pilot, rest),
            ("keep movement and triggers independent of face buttons in generic gameplay", b"WD F", lmb | rmb, foot,
                PadState { buttons: X | Y, left_x: 1.0, left_y: 1.0, left_trigger: 1.0, right_trigger: 1.0, ..rest }),
            ("release movement and triggers while keeping the face button", b"F", 0, foot, buttons(Y)),
            ("pause", &[27], 0, foot, buttons(MENU)),
            ("view", b"V", 0, foot, buttons(VIEW)),
            ("menu suppresses aim and fire", b"", lmb | rmb, menu, rest),
            ("menu up and confirm", b"3Z", 0, menu, buttons(UP | A)),
            ("menu down and back", &[b'4', 8], 0, menu, buttons(DOWN | B)),
            ("answer and walk without firing", b"W", side | lmb, phone,
                PadState { buttons: A, left_y: 1.0, ..rest }),
            ("throttle and steering before answering", b"WD", 0, driver,
                PadState { left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("answer, steer and accelerate", b"WD", side, phone_driver,
                PadState { buttons: A, left_x: 1.0, right_trigger: 1.0, ..rest }),
            ("hang up while braking", b"SX", 0, phone_driver,
                PadState { buttons: B, left_trigger: 1.0, ..rest }),
            ("keep braking after the phone closes", b"S", 0, driver,
                PadState { left_trigger: 1.0, ..rest }),
            ("release brakes after the call", b"", 0, driver, rest),
            ("all controls released", b"", 0, foot, rest),
        ];
        for &(name, vks, mouse, context, expected) in cases {
            let keys: Vec<_> = vks.iter().copied().map(key).collect();
            let mapped = super::mnk::test_profile_pad(profile, &keys, mouse, context);
            {
                let mut input = host.lock().unwrap();
                input.keys = keys;
                input.mapped_keys = Some(mapped);
                input.seat = context.seat;
            }
            hub.poll();
            let reading = current(hub, GAMEPAD_KIND, FALLBACK).expect("gamepad reading");
            let delivered = pad(reading);
            release(reading);
            assert_eq!(delivered, expected, "{name}");
        }
    }

    fn stamp(reading: *const Reading) -> (u64, u64) {
        let time = slot::<extern "system" fn(*const Reading) -> u64, _>(reading, 0x28);
        let sequence = slot::<extern "system" fn(*const Reading, u32) -> u64, _>(reading, 0x20);
        (time(reading), sequence(reading, GAMEPAD_KIND))
    }

    fn release(reading: *const Reading) {
        slot::<extern "system" fn(*const Reading) -> u32, _>(reading, 0x10)(reading);
    }

    #[test]
    fn ordinal_one_resolves_to_create() {
        let r = HleResolver::new(HostPolicy::none());
        assert_eq!(
            r.classify("GameInput.dll", &ImportSymbol::Ordinal(1)),
            Some(Provenance::Hle)
        );
        assert_eq!(r.classify("GameInput.dll", &ImportSymbol::Ordinal(2)), None);
    }

    #[test]
    fn mouse_readings_connect_and_disconnect_in_both_pad_modes() {
        for one_pad in [false, true] {
            let (hub, host) = fake_with(one_pad);
            let log = Log::default();
            register(hub, MOUSE_KIND, 2, &log);
            assert!(log.lock().unwrap().is_empty());
            let sample = MouseState { position_x: 30, position_y: -12, buttons: 1, ..Default::default() };
            host.lock().unwrap().mouse = Some(sample);
            hub.poll();
            let r = current(hub, MOUSE_KIND, MOUSE).unwrap();
            let mut got = MouseState::default();
            let get = slot::<extern "system" fn(*const Reading, *mut MouseState) -> bool, _>(r, 0x80);
            assert!(get(r, &mut got));
            assert_eq!(got, sample);
            assert!(!get(r, std::ptr::null_mut()));
            release(r);
            host.lock().unwrap().mouse = None;
            hub.poll();
            assert_eq!(current(hub, MOUSE_KIND, MOUSE), Err(DEVICE_DISCONNECTED));
            assert_eq!(*log.lock().unwrap(), [(MOUSE, STATUS_CONNECTED, 0), (MOUSE, 0, STATUS_CONNECTED)]);
        }
    }

    #[test]
    fn mouse_motion_turns_the_right_stick() {
        let config = LookConfig { on: true, sens: 0.1, floor: 0.25, invert_y: false };
        let mut look = MouseLook::default();
        let at = |x, y, buttons| Some(MouseState { position_x: x, position_y: y, buttons, ..Default::default() });
        // The first sample only sets the reference.
        assert_eq!(look.pad(at(100, 100, 0), &config), PadState::default());
        // Right and up: stick right and up, past the floor; left button: right trigger.
        let p = look.pad(at(120, 90, 0b01), &config);
        assert!(p.right_x > 0.25 && p.right_y > 0.25, "{p:?}");
        assert_eq!((p.right_trigger, p.left_trigger), (1.0, 0.0));
        // The mouse at rest: the stick eases back to the middle.
        for _ in 0..20 { look.pad(at(120, 90, 0), &config); }
        let p = look.pad(at(120, 90, 0b10), &config);
        assert_eq!((p.right_x, p.right_y, p.left_trigger), (0.0, 0.0, 1.0));
        // No mouse (window not focused): nothing, and no jump when it comes back.
        assert_eq!(look.pad(None, &config), PadState::default());
        assert_eq!(look.pad(at(500, 500, 0), &config), PadState::default());
        // Switched off.
        let off = LookConfig { on: false, ..config };
        assert_eq!(MouseLook::default().pad(at(0, 0, 1), &off), PadState::default());
    }

    #[cfg(windows)]
    #[test]
    fn pc_mouse_stick_holds_a_fine_angle_and_clamps_to_the_stick_gate() {
        let mut stick = MouseStick::default();
        stick.push(40, -80);
        assert_eq!((stick.x, stick.y), (0.25, 0.5));
        stick.push(0, 0);
        assert_eq!((stick.x, stick.y), (0.25, 0.5));
        stick.push(160, 0);
        assert!((stick.x.hypot(stick.y) - 1.0).abs() < f32::EPSILON);
        stick.push(-40, 0);
        assert!(stick.x > 0.5 && stick.x < 0.8 && stick.y > 0.0);
    }

    #[test]
    fn mouse_motion_and_buttons_are_suppressed_while_settings_menu_is_open() {
        let mut mouse = MouseState::default();
        let active = apply_mouse_sample(&mut mouse, (12, -5), 0b11, false);
        assert_eq!(active, MouseState { position_x: 12, position_y: -5, buttons: 0b11, ..Default::default() });

        // Opening the F1 menu drops motion deltas and clears buttons while keeping position.
        let paused = apply_mouse_sample(&mut mouse, (40, 25), 0b01, true);
        assert_eq!(paused, MouseState { position_x: 12, position_y: -5, buttons: 0, ..Default::default() });

        // Closing the F1 menu resumes cleanly from the preserved position with no jump.
        let resumed = apply_mouse_sample(&mut mouse, (3, 4), 0b10, false);
        assert_eq!(resumed, MouseState { position_x: 15, position_y: -1, buttons: 0b10, ..Default::default() });
    }

    #[test]
    fn pads_connect_report_and_disconnect() {
        let (hub, host) = fake();
        let log = Log::default();
        register(hub, GAMEPAD_KIND, 2, &log);
        // Blocking enumeration ran before registration returned: with no
        // host pad the keyboard's stand-in is the only one.
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

        host.lock().unwrap().pads[1] = Some(PadState {
            buttons: A,
            left_x: 0.5,
            ..Default::default()
        });
        hub.poll();
        assert_eq!(
            log.lock().unwrap()[1..],
            [(1, STATUS_CONNECTED, 0), (FALLBACK, 0, STATUS_CONNECTED)]
        );

        let first = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(pad(first).buttons, A);
        assert_eq!(pad(first).left_x, 0.5);
        // No change, no new reading.
        hub.poll();
        let again = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(again, first);
        release(again);

        std::thread::sleep(Duration::from_millis(2));
        host.lock().unwrap().pads[1].as_mut().unwrap().buttons = B;
        hub.poll();
        let second = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(pad(second).buttons, B);
        let (t1, s1) = stamp(first);
        let (t2, s2) = stamp(second);
        assert!(t2 > t1 && s2 == s1 + 1);
        assert!(t2 <= now());

        // The title's edge check: previous of current, and back again.
        assert_eq!(walk(hub, 0x30, second), Ok(first));
        assert_eq!(walk(hub, 0x28, first), Ok(second));
        assert_eq!(walk(hub, 0x28, second), Err(READING_NOT_FOUND));
        assert_eq!(walk(hub, 0x30, first), Err(READING_NOT_FOUND));
        for r in [first, first, second, second] {
            release(r);
        }

        host.lock().unwrap().pads[1] = None;
        hub.poll();
        assert_eq!(
            log.lock().unwrap()[3..],
            [(1, 0, STATUS_CONNECTED), (FALLBACK, STATUS_CONNECTED, 0)]
        );
        assert_eq!(current(hub, GAMEPAD_KIND, 1), Err(DEVICE_DISCONNECTED));
        // The stand-in is back, at rest.
        let rest = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        assert_eq!(pad(rest), PadState::default());
        release(rest);
    }

    /// A pad a receiver answers for while it is switched off comes back as a
    /// success and an all-zero state. It is not a device the title can use:
    /// counting it as one takes the keyboard's stand-in pad away, and the
    /// title then waits for input from a pad nobody can press.
    #[test]
    fn an_all_zero_pad_is_not_a_device_the_title_can_use() {
        let (hub, host) = fake();
        let log = Log::default();
        register(hub, GAMEPAD_KIND, 2, &log);
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

        // The receiver answers, the pad is off: still only the stand-in.
        host.lock().unwrap().pads[0] = Some(PadState::default());
        hub.poll();
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

        // Its first input makes it a device.
        host.lock().unwrap().pads[0] = Some(PadState {
            buttons: A,
            ..Default::default()
        });
        hub.poll();
        assert_eq!(
            log.lock().unwrap()[1..],
            [(0, STATUS_CONNECTED, 0), (FALLBACK, 0, STATUS_CONNECTED)]
        );

        // At rest it stays connected: it has shown it is there.
        host.lock().unwrap().pads[0] = Some(PadState::default());
        hub.poll();
        assert_eq!(log.lock().unwrap().len(), 3);

        // The receiver stops answering: it goes, the stand-in returns.
        host.lock().unwrap().pads[0] = None;
        hub.poll();
        assert_eq!(
            log.lock().unwrap()[3..],
            [(0, 0, STATUS_CONNECTED), (FALLBACK, STATUS_CONNECTED, 0)]
        );
    }

    #[cfg(windows)]
    #[test]
    fn controller_prompts_unless_mouse_and_keyboard_is_on() {
        use super::{Controls, pads_only_for};
        assert!(pads_only_for(Controls::Auto, false), "AUTO with MOUSE AND KEYBOARD off");
        assert!(!pads_only_for(Controls::Auto, true), "AUTO with MOUSE AND KEYBOARD on");
        for mnk in [false, true] {
            assert!(pads_only_for(Controls::Gamepad, mnk));
            assert!(pads_only_for(Controls::DualSense, mnk));
            assert!(!pads_only_for(Controls::Keyboard, mnk));
        }
    }

    #[test]
    fn keys_feed_the_keyboard_and_the_stand_in_pad() {
        let (hub, host) = fake();
        let log = Log::default();
        register(hub, KEYBOARD_KIND, 2, &log);
        assert_eq!(*log.lock().unwrap(), [(KEYBOARD, STATUS_CONNECTED, 0)]);

        let keys = vec![key(b'W'), key(0x0D), key(b'L'), key(b'C')];
        host.lock().unwrap().keys = keys.clone();
        hub.poll();
        let r = current(hub, KEYBOARD_KIND, KEYBOARD).unwrap();
        let count = slot::<extern "system" fn(*const Reading) -> u32, _>(r, 0x70);
        let state =
            slot::<extern "system" fn(*const Reading, u32, *mut KeyState) -> u32, _>(r, 0x78);
        assert_eq!(count(r), 4);
        let mut got = [KeyState::default(); 8];
        assert_eq!(state(r, 8, got.as_mut_ptr()), 4);
        assert_eq!(got[..4], keys[..]);
        release(r);

        let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        assert_eq!(
            pad(r),
            PadState {
                buttons: A,
                left_y: 1.0,
                right_x: 1.0,
                right_trigger: 1.0,
                ..Default::default()
            }
        );
        release(r);
        // A keyboard reading is no gamepad reading.
        assert_eq!(current(hub, GAMEPAD_KIND, KEYBOARD), Err(READING_NOT_FOUND));
    }

    /// The platform refuses a reading-callback registration (measured on the
    /// host's GameInput.dll: E_NOTIMPL, the token cleared), so a title that
    /// checks the HRESULT falls back to polling instead of waiting for
    /// callbacks this runtime never calls.
    #[test]
    fn a_reading_callback_registration_is_refused_like_the_platform_does() {
        let (hub, _host) = fake();
        type Register = extern "system" fn(
            This,
            *const c_void,
            u32,
            f32,
            *mut c_void,
            *const c_void,
            *mut u64,
        ) -> HRESULT;
        let register = slot::<Register, _>(&hub.object, 0x40);
        let mut token = 0xdead_beef_u64;
        assert_eq!(
            register(
                &hub.object,
                std::ptr::null(),
                0,
                0.0,
                std::ptr::null_mut(),
                std::ptr::null(),
                &mut token
            ),
            E_NOTIMPL
        );
        assert_eq!(token, 0, "the token is cleared");
    }

    #[test]
    fn the_stand_in_pad_reads_letters_by_their_place() {
        // An AZERTY keyboard: the key above S is marked Z, the one left of S is Q.
        let at = |scan_code, virtual_key| KeyState { scan_code, virtual_key, ..Default::default() };
        let pad = fallback(&[at(0x11, b'Z'), at(0x1E, b'Q')]);
        assert_eq!((pad.left_x, pad.left_y, pad.left_trigger), (-1.0, 1.0, 0.0));
        // Its key marked W is in the bottom row, where the left trigger is; the one marked A is
        // the left shoulder's.
        let pad = fallback(&[at(0x2C, b'W'), at(0x10, b'A')]);
        assert_eq!((pad.left_x, pad.left_y, pad.left_trigger), (0.0, 0.0, 1.0));
        assert_eq!(pad.buttons, LEFT_SHOULDER);
        // A letter in none of the pad's places presses nothing (Dvorak's S, right of L).
        assert_eq!(fallback(&[at(0x27, b'S')]), PadState::default());
        // Keys that are no letters are the same on every layout.
        assert_eq!(fallback(&[at(0x1C, 0x0D)]).buttons, A);
    }

    #[test]
    fn a_host_pad_feeds_the_one_pad_which_never_goes() {
        let (hub, host) = fake_with(true);
        let log = Log::default();
        register(hub, GAMEPAD_KIND, 2, &log);
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);
        let pad = |hub: &Hub| match &hub.state().slots[FALLBACK].history.back().unwrap().value {
            Value::Pad(p) => *p,
            _ => unreachable!(),
        };
        host.lock().unwrap().keys = vec![key(b'D')];
        hub.poll();
        assert_eq!(pad(hub).left_x, 1.0);
        // A pad is switched on, in any slot: its input arrives, beside the
        // keyboard's, and no device comes or goes.
        host.lock().unwrap().pads[2] = Some(PadState { buttons: A, left_y: -0.5, ..Default::default() });
        hub.poll();
        let p = pad(hub);
        assert_eq!((p.buttons, p.left_x, p.left_y), (A, 1.0, -0.5));
        let device: *const Device = &hub.devices[FALLBACK];
        set_rumble(device, &[1.0, 0.0, 0.0, 0.0]);
        assert_eq!(host.lock().unwrap().rumble, [(2, u16::MAX, 0)]);
        // And off again.
        host.lock().unwrap().pads[2] = None;
        host.lock().unwrap().keys.clear();
        hub.poll();
        assert_eq!(pad(hub), PadState::default());
        assert_eq!(log.lock().unwrap().len(), 1);
        assert!(!hub.state().slots[2].connected);
    }

    #[test]
    fn async_enumeration_waits_for_the_poll_and_unregistering_stops_callbacks() {
        let (hub, host) = fake();
        let log = Log::default();
        let token = register(hub, GAMEPAD_KIND, ASYNC_ENUMERATION, &log);
        assert!(log.lock().unwrap().is_empty());
        hub.poll();
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

        let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
        assert!(unregister(&hub.object, token, 5000));
        host.lock().unwrap().pads[0] = Some(PadState::default());
        hub.poll();
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[test]
    fn unregistering_waits_for_a_running_callback() {
        use std::sync::atomic::AtomicBool;
        static INSIDE: AtomicBool = AtomicBool::new(false);
        static LEAVE: AtomicBool = AtomicBool::new(false);
        static FROM_INSIDE: AtomicU32 = AtomicU32::new(0);
        extern "system" fn slow(
            token: u64,
            context: *mut c_void,
            _: *const Device,
            _: u64,
            _: u32,
            _: u32,
        ) {
            // From inside its own callback, unregistering fails at once.
            let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(context, 0x68);
            if !unregister(context.cast(), token, 0) {
                FROM_INSIDE.fetch_add(1, Ordering::SeqCst);
            }
            INSIDE.store(true, Ordering::SeqCst);
            while !LEAVE.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let (hub, host) = fake();
        type Register = extern "system" fn(
            This,
            *const Device,
            u32,
            u32,
            u32,
            *mut c_void,
            Option<DeviceCallback>,
            *mut u64,
        ) -> HRESULT;
        let register = slot::<Register, _>(&hub.object, 0x48);
        let mut token = 0;
        let context = (&raw const hub.object).cast_mut().cast();
        assert_eq!(
            register(&hub.object, std::ptr::null(), GAMEPAD_KIND, 1, 0, context, Some(slow), &mut token),
            S_OK
        );
        // A pad with input is a device: the registration's callback runs
        // when it connects.
        host.lock().unwrap().pads[1] = Some(PadState {
            buttons: A,
            ..Default::default()
        });
        let poller = std::thread::spawn(|| hub.poll());
        while !INSIDE.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
        assert!(!unregister(&hub.object, token, 5000), "times out while it runs");
        let leave = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            LEAVE.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        assert!(unregister(&hub.object, token, u64::MAX), "waits for it");
        assert!(start.elapsed() >= Duration::from_millis(40));
        assert_eq!(FROM_INSIDE.load(Ordering::SeqCst), 1);
        poller.join().unwrap();
        leave.join().unwrap();
    }

    #[test]
    fn devices_are_found_by_id_and_rumble_reaches_the_host() {
        let (hub, host) = fake();
        host.lock().unwrap().pads[2] = Some(PadState::default());
        hub.poll();
        let device = &hub.devices[2] as *const Device;
        let info = slot::<extern "system" fn(*const Device) -> *const u8, _>(device, 0x18);
        // SAFETY: the info has the id at +0x20.
        let id = unsafe { *(info(device).add(0x20) as *const [u8; 32]) };
        assert_ne!(id, [0; 32]);

        type Find = extern "system" fn(This, *const [u8; 32], Out) -> HRESULT;
        let find = slot::<Find, _>(&hub.object, 0x80);
        let mut out = std::ptr::null();
        assert_eq!(find(&hub.object, &id, &mut out), S_OK);
        assert_eq!(out, device.cast());
        assert_eq!(find(&hub.object, &[1; 32], &mut out), DEVICE_NOT_FOUND);
        assert!(out.is_null());

        type Rumble = extern "system" fn(*const Device, *const [f32; 4]);
        let rumble = slot::<Rumble, _>(device, 0x50);
        rumble(device, &[0.5, 1.0, 1.0, 1.0]);
        rumble(&hub.devices[FALLBACK], &[1.0; 4]);
        rumble(device, std::ptr::null());
        assert_eq!(host.lock().unwrap().rumble, [(2, 32767, 65535), (2, 0, 0)]);
    }

    /// RegisterSystemButtonCallback (slot 0x50) takes six arguments: the button
    /// filter comes before the context and the callback. It used to share the
    /// five-argument keyboard-layout handler, so its fifth argument (the
    /// title's callback) was taken for the token out: the token was written
    /// over the title's callback instead of into the title's token.
    #[test]
    fn a_system_button_registration_writes_its_token_and_not_the_callback() {
        let (hub, _host) = fake();
        type Register = extern "system" fn(
            This,
            *const Device,
            u32,
            *mut c_void,
            *const c_void,
            *mut u64,
        ) -> HRESULT;
        let register = slot::<Register, _>(&hub.object, 0x50);
        // What a title's callback code would be: writable, so the old
        // handler's stray write is observable here instead of fatal.
        let callback = [0xa5u8; 8];
        let mut token = 0;
        let hr = register(
            &hub.object,
            std::ptr::null(),
            1,
            std::ptr::null_mut(),
            callback.as_ptr().cast(),
            &mut token,
        );
        assert_eq!(hr, S_OK);
        assert_ne!(token, 0, "the token out is written");
        assert_eq!(callback, [0xa5u8; 8], "the callback is not written over");
    }

    #[test]
    fn shooter_keys_and_overlay_merge_into_pads() {
        let (hub, host) = fake_with(true);
        host.lock().unwrap().keys = vec![key(0x20), key(b'R'), key(0xA0), key(0xA2)];
        host.lock().unwrap().overlay = PadState {
            buttons: RIGHT_STICK,
            left_trigger: 1.0,
            right_trigger: 1.0,
            ..Default::default()
        };
        hub.poll();
        let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        assert_eq!(
            pad(r),
            PadState {
                buttons: A | B | LEFT_STICK | RIGHT_STICK,
                left_trigger: 1.0,
                right_trigger: 1.0,
                ..Default::default()
            }
        );
        release(r);

        // Multi-pad mode also merges overlay onto the active first pad.
        let (hub2, host2) = fake_with(false);
        host2.lock().unwrap().pads[1] = Some(PadState {
            buttons: X,
            ..Default::default()
        });
        host2.lock().unwrap().overlay = PadState {
            right_trigger: 1.0,
            ..Default::default()
        };
        hub2.poll();
        let r2 = current(hub2, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(pad(r2).buttons, X);
        assert_eq!(pad(r2).right_trigger, 1.0);
        release(r2);
    }

    #[test]
    fn mouse_delta_shares_across_blending_cameras_in_same_tick() {
        CAPTURED.store(false, Ordering::SeqCst);
        RAW_DX.store(12, Ordering::SeqCst);
        RAW_DY.store(-7, Ordering::SeqCst);
        assert_eq!(take_mouse_delta_at(0x1000, 10_000), (0, 0));

        CAPTURED.store(true, Ordering::SeqCst);
        RAW_DX.store(24, Ordering::SeqCst);
        RAW_DY.store(-9, Ordering::SeqCst);
        assert_eq!(take_mouse_delta_at(0x1000, 20_000), (24, -9));
        // Second camera blending in the same tick gets the same delta.
        assert_eq!(take_mouse_delta_at(0x2000, 20_500), (24, -9));
        // Next frame for camera 1 consumes fresh delta (now 0).
        assert_eq!(take_mouse_delta_at(0x1000, 36_000), (0, 0));
        CAPTURED.store(false, Ordering::SeqCst);
    }

    #[test]
    fn menu_and_pause_states_release_and_recapture_mouse() {
        assert!(should_capture_mouse(true, true, true, false));
        assert!(!should_capture_mouse(true, true, true, true));
        assert!(!should_capture_mouse(true, true, false, false));
        assert!(!should_capture_mouse(true, false, true, false));
        assert!(!should_capture_mouse(false, true, true, false));
    }

    #[test]
    fn radial_wheel_cursor_selects_sectors_clamps_and_holds_steady() {
        let mut ws = WheelState::default();
        let ctx = |now_us| WheelStepCtx {
            now_us,
            ..Default::default()
        };
        // Opening frame initializes wheel state and ignores pre-open mouse deltas.
        assert_eq!(
            step_radial_wheel(&mut ws, true, 120, -80, 0.008, ctx(1_000)),
            RadialWheelOut::default()
        );
        assert!(ws.active && ws.cursor_initialized);

        // Small tremor inside deadzone stays neutral.
        assert_eq!(
            step_radial_wheel(&mut ws, true, 10, 0, 0.008, ctx(17_000)),
            RadialWheelOut::default()
        );

        // Moving right deflects to >= 0.90 on right_x.
        let out = step_radial_wheel(&mut ws, true, 80, 0, 0.008, ctx(33_000));
        assert!(
            out.right_x >= 0.90
                && out.right_y.abs() < 1e-5
                && out.lt_override.is_none()
                && out.rt_override.is_none(),
            "got {out:?}"
        );

        // Holding mouse still preserves the selected sector.
        let held = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(49_000));
        assert_eq!(held, out);

        // Overshooting far right clamps to unit disk so moving up-left switches without wind-up lag.
        let _ = step_radial_wheel(&mut ws, true, 500, 0, 0.008, ctx(65_000));
        assert!((ws.cx - 1.0).abs() < 1e-5);
        let up_left = step_radial_wheel(&mut ws, true, -160, -160, 0.008, ctx(81_000));
        assert!(
            up_left.right_x < 0.0 && up_left.right_y > 0.7,
            "expected upper-left switch, got {up_left:?}"
        );

        // Closing resets state completely.
        assert_eq!(
            step_radial_wheel(&mut ws, false, 50, 50, 0.008, ctx(97_000)),
            RadialWheelOut::default()
        );
        assert!(!ws.active && !ws.cursor_initialized && ws.cx == 0.0 && ws.cy == 0.0);
    }

    #[test]
    fn radial_wheel_scroll_down_pulses_rt_and_up_pulses_lt_with_invert() {
        let mut ws = WheelState::default();
        let ctx = |now_us| WheelStepCtx {
            now_us,
            ..Default::default()
        };
        let _ = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(10_000));

        // Scroll down (delta < 0) -> RT (1.0), then Gap (0.0), then Idle (None).
        queue_wheel_scroll(&mut ws, -120, false);
        let p1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(20_000));
        assert_eq!((p1.lt_override, p1.rt_override), (None, Some(1.0)));
        assert_eq!(
            step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(50_000)).rt_override,
            Some(1.0)
        );
        // After >= 45ms -> Gap(0.0)
        assert_eq!(
            step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(70_000)).rt_override,
            Some(0.0)
        );
        // After >= 45ms gap -> Idle(None)
        let idle = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(120_000));
        assert_eq!((idle.lt_override, idle.rt_override), (None, None));

        // Scroll up (delta > 0) -> LT (1.0), invertible with invert=true -> RT (1.0).
        queue_wheel_scroll(&mut ws, 120, false);
        let up = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(130_000));
        assert_eq!((up.lt_override, up.rt_override), (Some(1.0), None));
        assert_eq!(
            step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(180_000)).lt_override,
            Some(0.0)
        );
        assert_eq!(
            step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(230_000)).lt_override,
            None
        );

        queue_wheel_scroll(&mut ws, -120, true);
        let inv = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(240_000));
        assert_eq!((inv.lt_override, inv.rt_override), (Some(1.0), None));
    }

    #[test]
    fn radial_wheel_scroll_inserts_pre_release_when_trigger_held_by_throttle() {
        let mut ws = WheelState::default();
        let ctx_held = |now_us, engine_time_ms, pad_delivered_ts| WheelStepCtx {
            now_us,
            engine_time_ms: Some(engine_time_ms),
            pad_delivered_ts,
            base_lt: 0.0,
            base_rt: 1.0, // e.g. W held while driving
            ..Default::default()
        };
        // Idle while W is held: no trigger override, throttle stays untouched.
        let idle = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(10_000, 100, 10_000));
        assert_eq!((idle.lt_override, idle.rt_override), (None, None));

        // Scroll down 2 notches while W is still held: PreRelease(0.0) -> Pulse(1.0) -> Gap(0.0) -> Pulse(1.0) -> Gap(0.0) -> Idle(None).
        queue_wheel_scroll(&mut ws, -240, false);
        let pre = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(20_000, 100, 10_000));
        assert_eq!(pre.rt_override, Some(0.0));
        // Still holding PreRelease until game both reads it and steps sim frame.
        let pre_wait = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(28_000, 100, 20_000));
        assert_eq!(pre_wait.rt_override, Some(0.0));

        // Game read PreRelease (ts=20_000) and sim frame advanced (100 -> 116): Pulse(1.0) begins.
        let pulse1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(36_000, 116, 20_000));
        assert_eq!(pulse1.rt_override, Some(1.0));
        // Before 45ms, even with sim advance + delivery, Pulse holds 1.0.
        let pulse1_early = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(60_000, 133, 36_000));
        assert_eq!(pulse1_early.rt_override, Some(1.0));
        // At 15 FPS (>= 45ms elapsed, e.g. 85ms, but sim frame still 116 or not delivered yet): Pulse STILL holds!
        let pulse1_slow = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(85_000, 116, 36_000));
        assert_eq!(pulse1_slow.rt_override, Some(1.0));
        // Once >= 45ms AND sim frame advanced AND delivered: Gap(0.0).
        let gap1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(90_000, 166, 36_000));
        assert_eq!(gap1.rt_override, Some(0.0));

        // Second notch skips PreRelease because Gap already held RT at 0.0.
        let pulse2 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(140_000, 216, 90_000));
        assert_eq!(pulse2.rt_override, Some(1.0));
        let gap2 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(190_000, 266, 140_000));
        assert_eq!(gap2.rt_override, Some(0.0));
        let done = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(240_000, 316, 190_000));
        assert_eq!(done.rt_override, None);
    }

    #[test]
    fn radial_wheel_scroll_before_first_poll_does_not_pollute_cursor() {
        // Simulates `on_mouse_wheel` firing before first `step_radial_wheel` poll.
        let mut ws = WheelState {
            active: true,
            ..Default::default()
        };
        queue_wheel_scroll(&mut ws, -120, false);

        // Pre-open camera deltas (500, -300) must be discarded while queued scroll still pulses RT.
        let first = step_radial_wheel(
            &mut ws,
            true,
            500,
            -300,
            0.008,
            WheelStepCtx {
                now_us: 10_000,
                ..Default::default()
            },
        );
        assert_eq!(first.right_x, 0.0);
        assert_eq!(first.right_y, 0.0);
        assert_eq!(first.rt_override, Some(1.0));
        assert_eq!((ws.cx, ws.cy), (0.0, 0.0));
        assert!(ws.cursor_initialized);
    }

    #[test]
    fn radio_scroll_pulses_right_stick_and_returns_to_neutral_between_notches() {
        let mut ws = WheelState { active: true, ..Default::default() };
        let ctx = |now_us, radio_opening| WheelStepCtx {
            now_us, radio_opening, base_rt: 1.0, ..Default::default()
        };
        queue_wheel_scroll(&mut ws, -240, false);
        let first = step_radial_wheel(&mut ws, true, 500, -200, 0.008, ctx(10_000, true));
        assert_eq!(first.scroll_stick, Some(Stick::Right(0.0, -1.0)));
        assert_eq!((first.lt_override, first.rt_override), (None, None));
        let gap = step_radial_wheel(&mut ws, true, 50, 60, 0.008, ctx(60_000, false));
        let pad = PadOverlay { stick_override: gap.scroll_stick, ..Default::default() }
            .apply(PadState { right_x: 0.8, right_trigger: 1.0, ..Default::default() });
        assert_eq!((pad.right_x, pad.right_y, pad.right_trigger), (0.0, 0.0, 1.0));
        let second = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(110_000, false));
        assert_eq!(second.scroll_stick, Some(Stick::Right(0.0, -1.0)));
        step_radial_wheel(&mut ws, false, 0, 0, 0.008, ctx(160_000, false));
        step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(210_000, false));
        queue_wheel_scroll(&mut ws, 120, false);
        let loadout = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(260_000, true));
        assert_eq!((loadout.scroll_stick, loadout.lt_override), (None, Some(1.0)));
    }

    #[test]
    fn radial_wheel_keeps_opposite_notches_in_the_order_received() {
        for radio_opening in [false, true] {
            let mut ws = WheelState { active: true, ..Default::default() };
            queue_wheel_scroll(&mut ws, 120, false);
            queue_wheel_scroll(&mut ws, -120, false);
            let mut tick = |now_us| step_radial_wheel(&mut ws, true, 0, 0, 0.008, WheelStepCtx {
                now_us, radio_opening, ..Default::default()
            });
            let first = tick(10_000);
            let gap = tick(60_000);
            let second = tick(110_000);
            if radio_opening {
                assert_eq!(first.scroll_stick, Some(Stick::Right(0.0, 1.0)));
                assert_eq!(gap.scroll_stick, Some(Stick::Right(0.0, 0.0)));
                assert_eq!(second.scroll_stick, Some(Stick::Right(0.0, -1.0)));
            } else {
                assert_eq!(first.lt_override, Some(1.0));
                assert_eq!(gap.lt_override, Some(0.0));
                assert_eq!(second.rt_override, Some(1.0));
            }
            assert_eq!(
                step_radial_wheel(&mut ws, false, 0, 0, 0.008, WheelStepCtx::default()),
                RadialWheelOut::default()
            );
        }
    }

    #[test]
    fn radio_mouse_requires_modifier_and_leaves_vertical_to_scroll() {
        let mut ws = WheelState::default();
        let at = |now_us, radio_mouse_horizontal| WheelStepCtx {
            now_us, radio_opening: true, radio_mouse_horizontal, ..Default::default()
        };
        step_radial_wheel(&mut ws, true, 0, 0, 0.008, at(1, false));
        let idle = step_radial_wheel(&mut ws, true, 200, -200, 0.008, at(2, false));
        assert_eq!(idle, RadialWheelOut::default());
        let vertical_mouse = step_radial_wheel(&mut ws, true, 0, -200, 0.008, at(3, true));
        assert_eq!(vertical_mouse, RadialWheelOut::default());
        let right = step_radial_wheel(&mut ws, true, 200, -200, 0.008, at(4, true));
        assert_eq!((right.right_x, right.right_y), (1.0, 0.0));
        queue_wheel_scroll(&mut ws, 120, false);
        let neutral = step_radial_wheel(&mut ws, true, 0, 0, 0.008, at(5, true));
        assert_eq!(neutral.scroll_stick, Some(Stick::Right(0.0, 0.0)));
        let up = step_radial_wheel(&mut ws, true, 0, 0, 0.008, at(50_005, true));
        assert_eq!(up.scroll_stick, Some(Stick::Right(0.0, 1.0)));
        step_radial_wheel(&mut ws, true, 0, 0, 0.008, at(100_005, true));
        let resumed = step_radial_wheel(&mut ws, true, 0, 0, 0.008, at(150_005, true));
        assert_eq!((resumed.right_x, resumed.right_y), (1.0, 0.0));
        let released = step_radial_wheel(&mut ws, true, -500, 200, 0.008, at(150_006, false));
        assert_eq!(released, RadialWheelOut::default());
        let left = step_radial_wheel(&mut ws, true, -200, 200, 0.008, at(150_007, true));
        assert_eq!((left.right_x, left.right_y), (-1.0, 0.0));
    }

    #[cfg(windows)]
    #[test]
    fn radio_opener_survives_hud_delay_but_a_new_loadout_wins() {
        let mut opener = WheelOpener::default();
        assert!(opener.sample(LEFT, false, 40_000));
        assert!(opener.sample(0, true, 160_000));
        assert!(!opener.sample(0, true, 900_000));
        assert!(opener.sample(LEFT, false, 910_000));
        assert!(!opener.sample(LEFT_SHOULDER, false, 930_000));
        assert!(!opener.sample(0, true, 990_000));
    }

    #[test]
    fn driver_vs_passenger_seat_remaps_throttle_pitch_and_mouse_buttons() {
        let keys = vec![key(b'W'), key(b'F'), key(0x20), key(0xA0), key(0xA2)];
        // On foot / passenger: W drives left_y, LShift/LCtrl press L3/R3.
        let on_foot = fallback_for_seat(&keys, VehicleSeat::None);
        assert_eq!(on_foot.left_y, 1.0);
        assert_eq!(on_foot.right_trigger, 0.0);
        assert_eq!(on_foot.buttons, A | LEFT_STICK | RIGHT_STICK);

        let passenger = fallback_for_seat(&keys, VehicleSeat::Passenger);
        assert_eq!(passenger, on_foot);

        // Driver: W/S -> RT/LT, disconnected from left_y; LShift/LCtrl -> left_y (+1/-1) with L3/R3 suppressed; F -> L3 horn kept.
        let driver = fallback_for_seat(&[key(b'W'), key(b'F'), key(0x20)], VehicleSeat::Driver);
        assert_eq!(driver.right_trigger, 1.0);
        assert_eq!(driver.left_trigger, 0.0);
        assert_eq!(driver.left_y, 0.0);
        assert_eq!(driver.buttons, A | LEFT_STICK);

        let driver_brake = fallback_for_seat(&[key(b'S'), key(0xA2)], VehicleSeat::Driver);
        assert_eq!(driver_brake.left_trigger, 1.0);
        assert_eq!(driver_brake.left_y, -1.0);
        assert_eq!(driver_brake.buttons, 0); // LCtrl -> R3 suppressed

        let driver_pitch = fallback_for_seat(&[key(0xA0), key(0xA1), key(0xA3)], VehicleSeat::Driver);
        assert_eq!(driver_pitch.left_y, 1.0);
        assert_eq!(driver_pitch.buttons, 0); // LShift/RShift -> L3 & RCtrl -> R3 suppressed

        // Driver mouse buttons when wheel closed: RMB -> LB, LMB -> RB, MMB -> R3.
        assert_eq!(
            overlay_mouse_mapping(VehicleSeat::Driver, false, true, true, true),
            (LEFT_SHOULDER | RIGHT_SHOULDER | RIGHT_STICK, 0.0, 0.0)
        );
        // Driver mouse buttons when wheel open: LB/RB and LT/RT stay unmapped.
        assert_eq!(
            overlay_mouse_mapping(VehicleSeat::Driver, true, true, true, false),
            (0, 0.0, 0.0)
        );
        // Passenger / None / AircraftPilot keep RMB -> LT, LMB -> RT.
        assert_eq!(
            overlay_mouse_mapping(VehicleSeat::Passenger, false, true, true, false),
            (0, 1.0, 1.0)
        );
        assert_eq!(
            overlay_mouse_mapping(VehicleSeat::None, false, true, false, true),
            (RIGHT_STICK, 0.0, 1.0)
        );
        assert_eq!(
            overlay_mouse_mapping(VehicleSeat::AircraftPilot, false, true, true, true),
            (RIGHT_STICK, 1.0, 1.0)
        );

        // AircraftPilot keeps stock VIctory flight mapping: W/S -> left_y pitch, Z/C -> LT/RT, Shift/Ctrl -> L3/R3.
        let pilot = fallback_for_seat(&keys, VehicleSeat::AircraftPilot);
        assert_eq!(pilot, on_foot);
        let pilot_pitch_down = fallback_for_seat(
            &[key(b'S'), key(b'Z'), key(b'C')],
            VehicleSeat::AircraftPilot,
        );
        assert_eq!(pilot_pitch_down.left_y, -1.0);
        assert_eq!(pilot_pitch_down.left_trigger, 1.0);
        assert_eq!(pilot_pitch_down.right_trigger, 1.0);
    }

    #[test]
    fn state_poll_applies_trigger_overrides_over_held_throttle() {
        let (hub, host) = fake_with(true);
        {
            let mut h = host.lock().unwrap();
            h.seat = VehicleSeat::Driver;
            h.keys = vec![key(b'W')];
            h.rt_override = Some(0.0);
            h.lt_override = Some(1.0);
        }
        hub.poll();
        let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        let p = pad(r);
        assert_eq!(p.right_trigger, 0.0);
        assert_eq!(p.left_trigger, 1.0);
        assert_eq!(p.left_y, 0.0);
        release(r);
    }

    #[test]
    fn effective_base_triggers_matches_one_pad_and_multi_pad_poll_rules() {
        let keys = vec![key(b'W')];
        let pad0 = PadState::default();
        let pads_with_real = [Some(pad0), None, None, None];
        let no_pads = [None, None, None, None];

        // one_pad=true merges keyboard driver W -> rt=1.0 even with a real pad idle.
        assert_eq!(
            effective_base_triggers(true, &pads_with_real, fallback_for_seat(&keys, VehicleSeat::Driver), 0.0, 0.0),
            (0.0, 1.0)
        );
        // one_pad=false with a real pad uses the real pad (0.0), avoiding false PreRelease stalls.
        assert_eq!(
            effective_base_triggers(false, &pads_with_real, fallback_for_seat(&keys, VehicleSeat::Driver), 0.0, 0.0),
            (0.0, 0.0)
        );
        // one_pad=false with no real pad uses fallback_for_seat (W -> rt=1.0).
        assert_eq!(
            effective_base_triggers(false, &no_pads, fallback_for_seat(&keys, VehicleSeat::Driver), 0.0, 0.0),
            (0.0, 1.0)
        );
    }
}

/// Sizes and offsets as the GDK 2610 headers lay them out (a C++ probe
/// compiled against them).
#[cfg(test)]
mod abi {
    use super::*;

    macro_rules! assert_layout {
        ($ty:ty, $size:expr, { $($field:ident: $offset:expr),* $(,)? }) => {{
            assert_eq!(std::mem::size_of::<$ty>(), $size, "size of {}", stringify!($ty));
            $(
                assert_eq!(
                    std::mem::offset_of!($ty, $field),
                    $offset,
                    "{}.{}",
                    stringify!($ty),
                    stringify!($field),
                );
            )*
        }};
    }

    #[test]
    fn layouts_match_the_gdk() {
        assert_layout!(PadState, 28, {
            buttons: 0, left_trigger: 4, right_trigger: 8, left_x: 12, left_y: 16, right_x: 20,
            right_y: 24,
        });
        assert_layout!(KeyState, 12, { scan_code: 0, code_point: 4, virtual_key: 8, dead_key: 9 });
        assert_layout!(MouseState, 40, {
            buttons: 0, position_x: 8, position_y: 16, wheel_x: 24, wheel_y: 32,
        });
        assert_layout!(BatteryState, 20, {
            charge_rate: 0, max_charge_rate: 4, remaining_capacity: 8, full_charge_capacity: 12,
            status: 16,
        });
        assert_layout!(DeviceInfo, 320, {
            size: 0, vendor: 4, product: 6, revision: 8, interface: 10, collection: 11, usage: 12,
            versions: 16, id: 32, root_id: 64, family: 96, capabilities: 100, supported_input: 104,
            rumble_motors: 108, rest: 112,
        });
    }
}

#[cfg(test)]
mod raw {
    use super::*;

    /// No raw reports: false, and the title's pointer is cleared.
    #[test]
    fn raw_reports_are_absent_and_cleared() {
        let mut report = 0x1234 as *mut c_void;
        assert!(!raw_report(std::ptr::null(), &mut report));
        assert!(report.is_null());
        assert!(!raw_report(std::ptr::null(), std::ptr::null_mut()));
    }
}
