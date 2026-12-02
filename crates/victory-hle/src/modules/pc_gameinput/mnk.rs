use super::{
    A, B, DOWN, KeyState, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT,
    RIGHT_SHOULDER, RIGHT_STICK, Stick, UP, VIEW, VehicleSeat, X, Y,
};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use victory_core::pad::{PC_LEFT_LOCK_KEY, PC_REEL_KEY, PC_RIGHT_LOCK_KEY};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    UI::{Input::KeyboardAndMouse::GetAsyncKeyState, WindowsAndMessaging as wm},
};

const BUTTONS: &[(&str, u32)] = &[
    ("A", A),
    ("B", B),
    ("X", X),
    ("Y", Y),
    ("LB", LEFT_SHOULDER),
    ("RB", RIGHT_SHOULDER),
    ("LS", LEFT_STICK),
    ("RS", RIGHT_STICK),
    ("FocusMode", LEFT_STICK | RIGHT_STICK),
    ("Menu", MENU),
    ("View", VIEW),
    ("DpadUp", UP),
    ("DpadDown", DOWN),
    ("DpadLeft", LEFT),
    ("DpadRight", RIGHT),
];
const FOCUS_CLICK: u32 = LEFT_STICK | RIGHT_STICK;
const AXES: [&str; 6] = ["LT", "RT", "MoveLeft", "MoveRight", "MoveDown", "MoveUp"];
const OLD_STICK_KEYS: [&str; 4] = ["RightStickLeft", "RightStickRight", "RightStickDown", "RightStickUp"];
const PHONE_ACTIONS: [&str; 8] = [
    "PhonePreviousApp", "PhoneNextApp", "PhoneUp", "PhoneDown",
    "PhoneStickUp", "PhoneStickDown", "PhoneConfirm", "PhoneBack",
];

/// The mouse wheel as two pseudo virtual keys. Real keyboards have no VK 0x0E or 0x0F (both
/// unassigned, above the mouse buttons 0x01-0x06), so they cannot collide with a key.
const WHEEL_UP: u8 = 0x0E;
const WHEEL_DOWN: u8 = 0x0F;
/// One wheel notch, as `WM_MOUSEWHEEL` counts (`WHEEL_DELTA`).
const WHEEL_DELTA: i32 = 120;
/// A notch presses its pseudo key this long, then lets go for `WHEEL_GAP_MS`: a few polls of
/// a title that reads the pad once a frame, so a press is not missed, and notches queued
/// behind each other are separate presses.
const WHEEL_PULSE_MS: u64 = 70;
const WHEEL_GAP_MS: u64 = 40;
/// Notches waiting to be pressed, at most: a wild spin is not played back for seconds.
const WHEEL_QUEUE_MAX: usize = 16;
// Keep only a brief gesture while the phone changes the visible prompts.
const PHONE_WAIT_NOTCHES: usize = 3;
const PHONE_FIRST_PAGE_MAX_US: u64 = 850_000;

/// Turns wheel deltas into key presses. A wheel has no held state, so each whole notch is one
/// short press of its pseudo key, played one after another.
#[derive(Default)]
struct Wheel<T = ()> {
    /// Delta short of a whole notch (smooth-scroll wheels and touchpads send fractions).
    rest: i32,
    queue: std::collections::VecDeque<(u8, T, u64)>,
    /// The key being pressed, and until when (ms).
    now: Option<(u8, T, u64)>,
    /// No new press before this time (ms).
    free_at: u64,
}

impl<T: Copy> Wheel<T> {
    /// Takes a wheel delta (positive: away from the user, up) and queues the notches it completes.
    /// A turn the other way drops what was left of the first.
    fn scroll_for(&mut self, delta: i32, target: T) {
        self.scroll_at(delta, target, 0);
    }

    fn scroll_at(&mut self, delta: i32, target: T, at_us: u64) {
        if delta != 0 && self.rest != 0 && (delta < 0) != (self.rest < 0) {
            self.rest = 0;
        }
        self.rest = self.rest.saturating_add(delta);
        let key = if self.rest > 0 { WHEEL_UP } else { WHEEL_DOWN };
        let n = (self.rest / WHEEL_DELTA).unsigned_abs() as usize;
        self.rest %= WHEEL_DELTA;
        for _ in 0..n.min(WHEEL_QUEUE_MAX - self.queue.len()) {
            self.queue.push_back((key, target, at_us));
        }
    }

    /// The pseudo key pressed at time `ms` (rising), if any.
    fn poll_for(&mut self, ms: u64) -> Option<(u8, T)> {
        self.poll_ready(ms, None, true)
    }

    fn poll_ready(&mut self, ms: u64, delivered: Option<bool>, start_press: bool) -> Option<(u8, T)> {
        let can_advance = delivered.unwrap_or(true);
        if let Some((key, target, until)) = self.now {
            if ms < until || !can_advance {
                return Some((key, target));
            }
            self.now = None;
            let released_at = if delivered.is_some() { ms } else { until };
            self.free_at = released_at + WHEEL_GAP_MS;
        }
        if start_press && can_advance && ms >= self.free_at
            && let Some((key, target, _)) = self.queue.pop_front()
        {
            self.now = Some((key, target, ms + WHEEL_PULSE_MS));
            return Some((key, target));
        }
        None
    }
}

impl Wheel<()> {
    fn scroll(&mut self, delta: i32) {
        self.scroll_for(delta, ());
    }

    fn poll(&mut self, ms: u64) -> Option<u8> {
        self.poll_for(ms).map(|(key, ())| key)
    }
}

fn wheel() -> std::sync::MutexGuard<'static, Wheel> {
    static WHEEL: OnceLock<Mutex<Wheel>> = OnceLock::new();
    WHEEL
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A `WM_MOUSEWHEEL` delta from the window procedure. Only counted while mouse and keyboard
/// are on, the game window has the focus and F1 is closed.
pub(crate) fn wheel_scroll(hwnd: HWND, delta: i32) {
    if enabled()
        && !victory_gpu::SETTINGS_MENU_OPEN.load(Relaxed)
        && unsafe { wm::GetForegroundWindow() } == hwnd
    {
        wheel().scroll(delta);
    }
}

struct Bindings {
    buttons: Vec<(Chord, u32)>,
    axes: [Vec<Chord>; AXES.len()],
    stick_mode: Vec<Chord>,
    phone: [Vec<Chord>; PHONE_ACTIONS.len()],
    sensitivity: f32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Chord(Vec<u8>);

impl Chord {
    fn parse(value: &str) -> Option<Self> {
        let mut keys = value.split('+').map(key).collect::<Option<Vec<_>>>()?;
        keys.sort_unstable();
        keys.dedup();
        Some(Self(keys))
    }

    fn single(&self) -> Option<u8> {
        match self.0.as_slice() {
            [key] => Some(*key),
            _ => None,
        }
    }
}

fn mapped_pressed<'a>(
    bindings: &'a Bindings, phone: Option<PhonePage>, button_allowed: impl Fn(&Chord, u32) -> bool,
    held: impl Fn(u8) -> bool + 'a,
) -> impl Fn(&Chord) -> bool + 'a {
    let active: Vec<_> = bindings.buttons.iter().filter(|(chord, bit)| button_allowed(chord, *bit))
        .map(|(chord, _)| chord)
        .chain(bindings.axes.iter().flatten())
        .chain(&bindings.stick_mode)
        .chain(bindings.phone.iter().enumerate().filter(|(index, _)| {
            phone.is_some_and(|page| page.allows(*index))
        }).flat_map(|(_, chords)| chords))
        .filter(|chord| chord.0.len() > 1 && chord.0.iter().copied().all(&held))
        .collect();
    move |chord| {
        chord.0.iter().copied().all(&held)
            && !active.iter().any(|other| {
                chord.0.len() < other.0.len() && chord.0.iter().all(|key| other.0.contains(key))
            })
    }
}

fn key(name: &str) -> Option<u8> {
    let name = name.trim().to_ascii_uppercase();
    if name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric() {
        return Some(name.as_bytes()[0]);
    }
    if let Some(hex) = name.strip_prefix("0X") {
        return u8::from_str_radix(hex, 16)
            .ok()
            .filter(|v| *v > 0 && *v < 255);
    }
    Some(match name.as_str() {
        "MOUSE1" => 1,
        "MOUSE2" => 2,
        "MOUSE3" => 4,
        "MOUSE4" => 5,
        "MOUSE5" => 6,
        "WHEELUP" => WHEEL_UP,
        "WHEELDOWN" => WHEEL_DOWN,
        "BACKSPACE" => 8,
        "TAB" => 9,
        "ENTER" => 13,
        "SHIFT" => 16,
        "CTRL" => 17,
        "ALT" => 18,
        "ESC" => 27,
        "SPACE" => 32,
        "LEFT" => 37,
        "UP" => 38,
        "RIGHT" => 39,
        "DOWN" => 40,
        _ => return None,
    })
}

fn parse(file: &str) -> Result<Bindings, String> {
    let mut b = Bindings {
        buttons: Vec::new(),
        axes: Default::default(),
        stick_mode: Vec::new(),
        phone: [
            vec![Chord(vec![WHEEL_UP])], vec![Chord(vec![WHEEL_DOWN])],
            vec![Chord(vec![WHEEL_UP])], vec![Chord(vec![WHEEL_DOWN])],
            vec![Chord(vec![WHEEL_UP])], vec![Chord(vec![WHEEL_DOWN])],
            Vec::new(), Vec::new(),
        ],
        sensitivity: 0.045,
    };
    let mut phone_defined = [false; PHONE_ACTIONS.len()];
    for (i, line) in file.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let err = || format!("Invalid binding on line {}: {}", i + 1, line);
        let (out, input) = line.split_once('=').ok_or_else(err)?;
        let out = out.trim();
        if out.eq_ignore_ascii_case("Sensitivity") {
            b.sensitivity = input
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|s| s.is_finite() && *s > 0.0)
                .ok_or_else(err)?;
            continue;
        }
        // Older local profiles may still contain the four keyboard directions.
        if OLD_STICK_KEYS.iter().any(|name| name.eq_ignore_ascii_case(out)) {
            continue;
        }
        let input = input.trim();
        let keys = input
            .split(',')
            .filter(|_| !input.is_empty())
            .map(|k| Chord::parse(k).ok_or_else(err))
            .collect::<Result<Vec<_>, _>>()?;
        if out.eq_ignore_ascii_case("StickMode") {
            b.stick_mode.extend(keys);
        } else if let Some(index) = PHONE_ACTIONS.iter().position(|name| name.eq_ignore_ascii_case(out)) {
            if !phone_defined[index] {
                b.phone[index].clear();
                phone_defined[index] = true;
            }
            b.phone[index].extend(keys);
        } else if let Some((_, bit)) = BUTTONS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(out))
        {
            b.buttons.extend(keys.into_iter().map(|k| (k, *bit)));
        } else {
            let index = AXES
                .iter()
                .position(|s| s.eq_ignore_ascii_case(out))
                .ok_or_else(err)?;
            b.axes[index].extend(keys);
        }
    }
    Ok(b)
}

fn load() -> Option<Bindings> {
    let file = std::env::var_os("VICTORY_MNK_BINDINGS")?;
    match std::fs::read_to_string(file)
        .map_err(|e| e.to_string())
        .and_then(|s| parse(&s))
    {
        Ok(b) => Some(b),
        Err(e) => {
            eprintln!("Mouse and keyboard disabled: {e}");
            None
        }
    }
}

/// The bindings, read again each time F1's KEY BINDINGS wrote the file
/// (`victory_gpu::MNK_BINDINGS_CHANGED`); a file that no longer reads keeps the last ones.
fn config() -> Option<Arc<Bindings>> {
    static CONFIG: Mutex<(u32, Option<Option<Arc<Bindings>>>)> = Mutex::new((0, None));
    let changed = crate::modules::lifecycle::MNK_BINDINGS_CHANGED.load(Relaxed);
    let mut c = CONFIG.lock().unwrap_or_else(|e| e.into_inner());
    let before = c.1.as_ref().and_then(Option::as_ref).map(|b| b.sensitivity);
    let bindings = refresh(&mut c, changed, load);
    if let Some(bindings) = &bindings
        && before != Some(bindings.sensitivity)
        && super::pc_input_profile()
    {
        super::set_pc_mouse_sensitivity(bindings.sensitivity);
    }
    bindings
}

/// [`config`]'s rule: `state` is the write count last read at and what was read (`None`: not
/// yet). The file is read the first time, then again whenever the count moved since, also
/// after a file that did not read: a typo in `bindings.ini` turned mouse and keyboard off at
/// the start, and KEY BINDINGS, which writes the line picked over it ("USED AT ONCE"), was
/// never read again until a restart. A file that no longer reads keeps the last bindings.
fn refresh<B>(state: &mut (u32, Option<Option<Arc<B>>>), changed: u32, load: impl FnOnce() -> Option<B>) -> Option<Arc<B>> {
    match &state.1 {
        None => *state = (changed, Some(load().map(Arc::new))),
        Some(_) if state.0 != changed => {
            state.0 = changed;
            if let Some(b) = load() {
                state.1 = Some(Some(Arc::new(b)));
            }
        }
        _ => {}
    }
    state.1.clone().flatten()
}

pub(crate) fn enabled() -> bool {
    config().is_some()
}

pub(super) fn key_is_down(keys: &[KeyState], key: u8) -> bool {
    let pair = match key {
        16 => Some((0xa0, 0xa1)),
        17 => Some((0xa2, 0xa3)),
        18 => Some((0xa4, 0xa5)),
        _ => None,
    };
    keys.iter().any(|state| state.virtual_key == key
        || pair.is_some_and(|(first, last)| (first..=last).contains(&state.virtual_key)))
}

#[derive(Clone, Copy, Default)]
pub(super) struct InputContext {
    pub(super) seat: VehicleSeat,
    pub(super) classic_bicycle: bool,
    pub(super) menu: bool,
    pub(super) radial: bool,
    pub(super) allow_stick_mode: bool,
    pub(super) phone: bool,
    pub(super) phone_page: PhonePage,
    pub(super) phone_wheel: Option<u8>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum PhonePage {
    #[default]
    Home,
    App,
}

impl PhonePage {
    fn allows(self, index: usize) -> bool {
        index >= 6 || (index < 2) == (self == Self::Home)
    }
}

#[derive(Default)]
pub(super) struct PhoneNavigation {
    open: bool,
    held: u32,
    pub(super) page: PhonePage,
    wheel_page: Option<PhonePage>,
}

impl PhoneNavigation {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    /// In the confirmed mode a control edge invalidates the old page before
    /// the next wheel sample. It does not predict what page will open.
    pub(super) fn context_changed(&mut self, open: bool, buttons: u32) -> bool {
        let changed = self.open != open || open && (buttons & !self.held) & (A | B) != 0;
        self.open = open;
        self.held = buttons;
        if changed {
            self.wheel_page = None;
            if !open {
                self.page = PhonePage::Home;
            }
        }
        changed
    }

    /// Use the HUD classifier when enabled, or track Confirm/Back edges with
    /// the original input mode.
    pub(super) fn observe(&mut self, open: bool, buttons: u32, recognized: Option<PhonePage>) -> bool {
        let before = self.page;
        let pressed = buttons & !self.held;
        if !open {
            self.page = PhonePage::Home;
        } else if let Some(page) = recognized {
            self.page = page;
        } else if self.open {
            self.page = match self.page {
                PhonePage::Home if pressed & A != 0 && pressed & B == 0 => PhonePage::App,
                PhonePage::App if pressed & B != 0 && pressed & A == 0 => PhonePage::Home,
                page => page,
            };
        }
        self.open = open;
        self.held = buttons;
        self.page != before
    }

    /// Preserve the direction of a notch until the title has seen its release.
    pub(super) fn wheel_page(&mut self, pulse: Option<u8>) -> PhonePage {
        self.wheel_page = pulse.map(|_| self.wheel_page.unwrap_or(self.page));
        self.wheel_page.unwrap_or(self.page)
    }
}

pub(super) struct NativeInput {
    pub(super) pad: PadState,
    pub(super) vehicle_look_button: bool,
    pub(super) middle_bound: bool,
    pub(super) manual_sticks: bool,
    pub(super) stick_modifier: bool,
}

pub(super) fn native_input(keys: &[KeyState], mouse: u8, mut context: InputContext) -> Option<NativeInput> {
    static CLASSIC: OnceLock<bool> = OnceLock::new();
    context.classic_bicycle = context.seat == VehicleSeat::BicycleRider
        && *CLASSIC.get_or_init(|| std::env::var_os("VICTORY_BICYCLE_CLASSIC").is_some_and(|v| v == "1"));
    let b = config()?;
    Some(map_input(&b, keys, mouse, context))
}

#[cfg(test)]
pub(super) fn test_profile_pad(file: &str, keys: &[KeyState], mouse: u8, context: InputContext) -> PadState {
    map_input(&parse(file).expect("valid PC profile"), keys, mouse, context).pad
}

fn map_input(b: &Bindings, keys: &[KeyState], mouse: u8, context: InputContext) -> NativeInput {
    let held = |vk| {
        match vk {
            WHEEL_UP | WHEEL_DOWN => context.phone && context.phone_wheel == Some(vk),
            1..=7 => mouse & (1u8 << vk) != 0,
            _ => key_is_down(keys, vk),
        }
    };
    let hud_navigation = context.menu || context.phone;
    let driving_controls = context.seat.uses_driving_controls();
    let boat = context.seat == VehicleSeat::BoatDriver;
    let bicycle = context.seat == VehicleSeat::BicycleRider;
    let classic_bicycle = bicycle && context.classic_bicycle;
    let focus_allowed = !hud_navigation && !context.radial
        && matches!(context.seat, VehicleSeat::None | VehicleSeat::Passenger | VehicleSeat::Driver | VehicleSeat::BoatDriver);
    let button_allowed = |chord: &Chord, bit| {
        (bit != FOCUS_CLICK || focus_allowed)
            && !(hud_navigation && bit == LEFT_STICK && matches!(chord.single(), Some(17 | 0xa2 | 0xa3)))
    };
    let pressed = mapped_pressed(b, context.phone.then_some(context.phone_page), button_allowed, held);
    let axes = b.axes.each_ref().map(|axis| u8::from(axis.iter().any(&pressed)) as f32);
    let stick_modifier = b.stick_mode.iter().any(&pressed);
    let manual_sticks = context.allow_stick_mode && stick_modifier;
    let trigger = |axis: usize| {
        if (hud_navigation && !manual_sticks) || context.radial { 0.0 } else { axes[axis] }
    };
    let mut pad = PadState {
        left_trigger: trigger(0),
        right_trigger: trigger(1),
        left_x: axes[3] - axes[2],
        left_y: axes[5] - axes[4],
        ..Default::default()
    };
    let mut focus_pressed = false;
    for (chord, bit) in &b.buttons {
        if button_allowed(chord, *bit) && pressed(chord) {
            if *bit == FOCUS_CLICK {
                focus_pressed = true;
            } else {
                pad.buttons |= *bit;
            }
        }
    }
    if focus_allowed && !driving_controls && !focus_pressed && pad.buttons & FOCUS_CLICK == FOCUS_CLICK
        && b.buttons.iter().any(|(_, bit)| *bit == FOCUS_CLICK)
    {
        pad.buttons &= !RIGHT_STICK;
    }
    // D-pad Up focuses a conversation, D-pad Down exposes driving actions,
    // and LB opens Quick Select. Keep their configured face buttons as the HUD opens.
    let interaction_dpad = if bicycle { UP } else { UP | DOWN };
    let driver_interaction = driving_controls && !hud_navigation && !manual_sticks
        && (context.radial || pad.buttons & (interaction_dpad | LEFT_SHOULDER) != 0);
    if context.phone {
        // Retain phone face buttons while allowing the same W/S pedals as in driving.
        if driving_controls && !context.menu {
            pad.left_trigger = axes[4];
            pad.right_trigger = if classic_bicycle { 0.0 } else { axes[5] };
            pad.left_y = 0.0;
        }
        let actions: [bool; 8] = std::array::from_fn(|index| {
            context.phone_page.allows(index) && b.phone[index].iter().any(&pressed)
        });
        for (active, bit) in actions[..4].iter().copied().zip([LEFT, RIGHT, UP, DOWN]) {
            if active {
                pad.buttons |= bit;
            }
        }
        pad.right_y = f32::from(u8::from(actions[4])) - f32::from(u8::from(actions[5]));
        if actions[6] { pad.buttons |= A; }
        if actions[7] { pad.buttons |= B; }
    } else if driving_controls && !context.menu && (!manual_sticks || bicycle) {
        pad.left_trigger = axes[4];
        // The right trigger on the Classic bicycle is its front brake.
        pad.right_trigger = if classic_bicycle { 0.0 } else { axes[5] };
        if !manual_sticks {
            pad.left_y = f32::from(u8::from(!bicycle && held(16))) - f32::from(u8::from(held(17)));
        }
        if !driver_interaction {
            // Preserve the land driver's configured horn and nitrous click.
            if context.seat != VehicleSeat::Driver {
                pad.buttons &= !LEFT_STICK;
            }
            if !boat {
                pad.buttons &= !X;
            }
            if !bicycle || classic_bicycle {
                pad.buttons &= !A;
            }
            if pad.buttons & LEFT == 0 {
                pad.buttons &= !RIGHT_SHOULDER;
            }
            if !boat && held(b' ') {
                pad.buttons |= if classic_bicycle { X } else if bicycle { B } else { A };
            }
            // The Classic game uses the same face button to pedal and to
            // sprint. Keep it out of UI confirm and respect the rear brake.
            if classic_bicycle && axes[4] == 0.0 && (axes[5] > 0.0 || held(16)) {
                pad.buttons |= A;
            }
        }
        for (vk, bit) in [(b'H', X), (b'E', LEFT_STICK)] {
            if held(vk) && !(classic_bicycle && bit == X) {
                pad.buttons |= bit;
            }
        }
        if !context.radial && axes[1] > 0.0 {
            pad.buttons |= RIGHT_SHOULDER;
        }
    }
    if manual_sticks && !context.phone {
        let scale = pad.left_x.hypot(pad.left_y).max(1.0);
        pad.left_x /= scale;
        pad.left_y /= scale;
    }
    if context.radial || driver_interaction {
        let confirm = b.buttons.iter().any(|(chord, bit)| {
            *bit == A && !matches!(chord.single(), Some(16..=18 | 0xa0..=0xa5)) && pressed(chord)
        });
        pad.buttons = (pad.buttons & !A) | if confirm { A } else { 0 };
    }
    let middle_bound = b.buttons.iter().any(|(chord, _)| chord.0.contains(&4))
        || b.axes.iter().flatten().any(|chord| chord.0.contains(&4));
    let vehicle_look_button = pad.buttons & (RIGHT_STICK | RIGHT_SHOULDER) != 0;
    // Focus is one action. Driving remaps individual stick clicks for the horn and camera.
    if focus_pressed {
        pad.buttons |= FOCUS_CLICK;
    }
    NativeInput { pad, vehicle_look_button, middle_bound, manual_sticks, stick_modifier }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HoldMotion {
    Reel,
    RightLock,
    LeftLock,
}

/// Reeling needs continuous rotation. A lock needs a direction held long
/// enough to register, so scan the stick gate in small steps with a dwell.
#[derive(Default)]
pub(super) struct StickHold {
    motion: Option<HoldMotion>,
    turns: f32,
    dwell_ms: u32,
    last_ms: u32,
    last_read: u64,
}

impl StickHold {
    pub(super) fn sample(
        &mut self, now_ms: u32, pad_read: u64, keys: &[KeyState],
        allow_reel: bool, allow_locks: bool,
    ) -> Option<Stick> {
        use HoldMotion::*;
        let mut held = [(PC_REEL_KEY, Reel), (PC_RIGHT_LOCK_KEY, RightLock), (PC_LEFT_LOCK_KEY, LeftLock)].into_iter()
            .filter_map(|(key, motion)| {
                let allowed = if motion == Reel { allow_reel } else { allow_locks };
                (allowed && key_is_down(keys, key)).then_some(motion)
            });
        let motion = match (held.next(), held.next()) {
            (Some(one), None) => Some(one),
            (Some(RightLock), Some(LeftLock)) => self.motion.filter(|motion| *motion != Reel),
            _ => None,
        };
        let Some(motion) = motion else {
            *self = Self::default();
            return None;
        };
        if self.motion != Some(motion) {
            *self = Self { motion: Some(motion), last_ms: now_ms, last_read: pad_read, ..Default::default() };
        } else if pad_read != self.last_read {
            let elapsed_ms = now_ms.wrapping_sub(self.last_ms).min(60);
            self.last_ms = now_ms;
            self.last_read = pad_read;
            if motion == Reel {
                self.turns = (self.turns + elapsed_ms as f32 / 800.0).fract();
            } else {
                self.dwell_ms += elapsed_ms;
                if self.dwell_ms >= 3200 {
                    self.turns = (self.turns + 1.0 / 16.0).fract();
                    self.dwell_ms = 0;
                }
            }
        }
        let (x, y) = (self.turns * std::f32::consts::TAU).sin_cos();
        Some(match motion {
            Reel | RightLock => Stick::Right(x, y),
            LeftLock => Stick::Left(x, y),
        })
    }
}

pub(super) fn prompt_key(control: victory_core::pad::PadControl) -> Option<u8> {
    static SAFE: OnceLock<bool> = OnceLock::new();
    let safe = *SAFE.get_or_init(|| std::env::var_os("VICTORY_PROMPT_KEYS_SAFE").is_some_and(|v| v == "1"));
    prompt_binding(config()?.as_ref(), control, safe)
}

pub(super) fn prompt_trigger_keys(control: victory_core::pad::PadControl) -> Option<victory_core::pad::TriggerPromptKeys> {
    trigger_bindings(config()?.as_ref(), control)
}

fn trigger_bindings(b: &Bindings, control: victory_core::pad::PadControl) -> Option<victory_core::pad::TriggerPromptKeys> {
    use victory_core::pad::{PadControl, TriggerPromptKeys, key_label};
    let axis = match control {
        PadControl::LeftTrigger => 0,
        PadControl::RightTrigger => 1,
        _ => return None,
    };
    let key_for = |index: usize, seat| {
        let context = InputContext { seat, allow_stick_mode: true, ..Default::default() };
        b.axes[index].iter().filter_map(Chord::single).find(|&vk| {
            // A generic modifier label promises that either side works. Resolve
            // chords and the seat's overrides exactly as the input sampler does.
            let physical = match vk {
                16 => 0xa0..=0xa1,
                17 => 0xa2..=0xa3,
                _ => vk..=vk,
            };
            key_label(vk).is_some() && physical.into_iter().all(|key| {
                let state = KeyState { virtual_key: key, ..Default::default() };
                let mouse = if (1..=7).contains(&key) { 1 << key } else { 0 };
                let pad = map_input(b, &[state], mouse, context).pad;
                let triggers = [pad.left_trigger, pad.right_trigger];
                triggers[axis] > 0.0 && triggers[1 - axis] == 0.0
            })
        })
    };
    Some(TriggerPromptKeys {
        primary: key_for(axis, VehicleSeat::None),
        pedal: key_for(4 + axis, VehicleSeat::Driver),
    })
}

fn prompt_binding(b: &Bindings, control: victory_core::pad::PadControl, safe: bool) -> Option<u8> {
    use victory_core::pad::PadControl as C;
    use victory_core::pad::key_label;
    // The HUD loads one trigger icon for all uses. Pedals, mouse buttons and
    // map zoom can each supply those axes, depending on the active action.
    if safe && matches!(control, C::LeftTrigger | C::RightTrigger) {
        return None;
    }
    let named_single = |chord: &Chord| chord.single().filter(|&key| key_label(key).is_some());
    let axis_key = |index: usize| {
        let axes = &b.axes[index];
        if safe { axes.iter().find_map(named_single) } else { axes.first().and_then(Chord::single) }
    };
    let bit = match control {
        C::LeftTrigger => return axis_key(0),
        C::RightTrigger => return axis_key(1),
        C::LeftStickLeft => return axis_key(2),
        C::LeftStickRight => return axis_key(3),
        C::LeftStickDown => return axis_key(4),
        C::LeftStickUp => return axis_key(5),
        C::RightStickLeft | C::RightStickRight | C::RightStickUp | C::RightStickDown => return None,
        C::A => A,
        C::B => B,
        C::X => X,
        C::Y => Y,
        C::LeftShoulder => LEFT_SHOULDER,
        C::RightShoulder => RIGHT_SHOULDER,
        C::LeftStick => LEFT_STICK,
        C::RightStick => RIGHT_STICK,
        C::Menu => MENU,
        C::View => VIEW,
        C::Up => UP,
        C::Down => DOWN,
        C::Left => LEFT,
        C::Right => RIGHT,
    };
    let mut chords = b.buttons.iter().filter_map(|(chord, bound)| (*bound == bit).then_some(chord));
    if safe { chords.find_map(named_single) } else { chords.next().and_then(Chord::single) }
}

#[cfg(test)]
mod prompt_tests {
    use super::{parse, prompt_binding, trigger_bindings};
    use victory_core::pad::PadControl as C;

    #[test]
    fn shared_triggers_and_unnameable_bindings_do_not_promise_a_key() {
        let bindings = parse("LT=Mouse2\nRT=Mouse1\nA=Ctrl+Z,0x70,X\nB=Ctrl+R\nMoveUp=Shift+W,I").unwrap();
        assert_eq!(prompt_binding(&bindings, C::LeftTrigger, false), Some(2));
        assert_eq!(prompt_binding(&bindings, C::RightTrigger, false), Some(1));
        assert_eq!(prompt_binding(&bindings, C::LeftTrigger, true), None);
        assert_eq!(prompt_binding(&bindings, C::RightTrigger, true), None);
        assert_eq!(prompt_binding(&bindings, C::A, false), None);
        assert_eq!(prompt_binding(&bindings, C::A, true), Some(b'X'));
        assert_eq!(prompt_binding(&bindings, C::B, true), None);
        assert_eq!(prompt_binding(&bindings, C::LeftStickUp, true), Some(b'I'));
    }

    #[test]
    fn trigger_caps_follow_mouse_and_pedal_bindings_independently() {
        let original = parse("LT=Mouse2\nRT=Mouse1\nMoveDown=S\nMoveUp=W").unwrap();
        let keys = |b, c| trigger_bindings(b, c).map(|keys| (keys.primary, keys.pedal));
        assert_eq!(keys(&original, C::RightTrigger), Some((Some(1), Some(b'W'))));
        assert_eq!(keys(&original, C::LeftTrigger), Some((Some(2), Some(b'S'))));
        assert_eq!(keys(&original, C::A), None);
        let custom = parse("RT=Ctrl+Mouse1,0x70,Mouse4\nLT=Shift+Q\nMoveUp=Ctrl+W,I\nMoveDown=K").unwrap();
        assert_eq!(keys(&custom, C::RightTrigger), Some((Some(5), Some(b'I'))));
        assert_eq!(keys(&custom, C::LeftTrigger), Some((None, Some(b'K'))));
    }

    #[test]
    fn trigger_caps_skip_suppressed_modifiers_conflicting_pedals_and_stick_mode() {
        let binds = parse("A=Ctrl+0xa2\nRT=Ctrl,Mouse1\nMoveUp=W,J,I\nMoveDown=W,S\nStickMode=J").unwrap();
        let right = trigger_bindings(&binds, C::RightTrigger).unwrap();
        // Left Ctrl also holds the longer A chord; W applies both pedals;
        // J activates manual sticks, so its MoveUp no longer supplies RT.
        assert_eq!((right.primary, right.pedal), (Some(1), Some(b'I')));
        assert_eq!(trigger_bindings(&binds, C::LeftTrigger).unwrap().pedal, Some(b'S'));
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ScrollTarget {
    #[default]
    None,
    Dpad,
    MenuList,
    Phone,
    MapZoom,
    MapList,
    AimZoom,
}

impl ScrollTarget {
    fn is_map(self) -> bool {
        matches!(self, Self::MapZoom | Self::MapList)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct ScrollContext {
    pub(super) in_menu: bool,
    pub(super) map_open: bool,
    pub(super) radial: bool,
    pub(super) aiming: bool,
    pub(super) alt: bool,
    pub(super) phone: bool,
    pub(super) confirmed_page: Option<PhonePage>,
    pub(super) phone_page_pending: bool,
}

fn scroll_target(ctx: ScrollContext) -> ScrollTarget {
    if ctx.in_menu {
        match (ctx.map_open, ctx.alt) {
            (true, true) => ScrollTarget::MapList,
            (true, false) => ScrollTarget::MapZoom,
            (false, _) => ScrollTarget::MenuList,
        }
    } else if ctx.phone {
        ScrollTarget::Phone
    } else if ctx.radial {
        ScrollTarget::None
    } else if ctx.aiming {
        ScrollTarget::AimZoom
    } else {
        ScrollTarget::Dpad
    }
}

#[derive(Default)]
struct NativeScroll {
    target: ScrollTarget,
    wheel: Wheel<ScrollTarget>,
    changed_at: Option<u64>,
    last_phone_page: Option<PhonePage>,
    phone_waiting: bool,
    phone_rest_us: u64,
    first_phone_page: bool,
}

static NATIVE_SCROLL: std::sync::LazyLock<Mutex<NativeScroll>> =
    std::sync::LazyLock::new(Mutex::default);

impl NativeScroll {
    fn select(&mut self, target: ScrollTarget) {
        if target != self.target {
            if target != ScrollTarget::Phone {
                self.first_phone_page = false;
            }
            self.last_phone_page = None;
            self.phone_waiting = false;
            if target.is_map() && self.target.is_map() {
                self.wheel.rest = 0;
            } else {
                self.wheel = Wheel::default();
                self.changed_at = None;
            }
            self.target = target;
        }
    }

    fn queue_scroll(&mut self, target: ScrollTarget, delta: i32) {
        self.select(target);
        if target != ScrollTarget::None {
            self.wheel.scroll_for(delta, target);
        }
    }

    fn release_phone(&mut self, now_us: u64) {
        if self.wheel.now.take().is_some() {
            self.wheel.free_at = now_us / 1000 + WHEEL_GAP_MS;
            self.changed_at = Some(now_us);
        }
    }

    fn clear_phone_page(&mut self, now_us: u64) {
        self.release_phone(now_us);
        self.wheel.queue.clear();
        self.wheel.rest = 0;
        self.last_phone_page = None;
        self.phone_waiting = true;
    }

    fn phone_transition(&mut self, open: bool, first_open: bool, now_us: u64) {
        self.first_phone_page = open && first_open && direct_app_detection();
        if self.target == ScrollTarget::Phone {
            if !open {
                self.select(ScrollTarget::None);
            } else if !first_open || self.last_phone_page.is_some() {
                self.clear_phone_page(now_us);
            }
            // A WM_MOUSEWHEEL may see the phone before the input poll sees it
            // open. Its first notch is already in the new session's queue.
        }
    }

    fn trim_waiting_phone(&mut self, now_us: u64) {
        let age_limit = if self.first_phone_page { PHONE_FIRST_PAGE_MAX_US } else { super::WHEEL_STALL_CAP_US };
        while self.wheel.queue.front().is_some_and(|&(_, _, at)| {
            now_us.saturating_sub(at) >= age_limit
        }) || self.wheel.queue.len() > PHONE_WAIT_NOTCHES {
            self.wheel.queue.pop_front();
        }
        if now_us.saturating_sub(self.phone_rest_us) >= age_limit {
            self.wheel.rest = 0;
        }
    }

    fn queue_confirmed(&mut self, target: ScrollTarget, delta: i32, now_us: u64) {
        if target != ScrollTarget::Phone {
            self.queue_scroll(target, delta);
            return;
        }
        self.select(target);
        let waiting = self.last_phone_page.is_none() || self.phone_waiting;
        if waiting {
            self.trim_waiting_phone(now_us);
        }
        self.wheel.scroll_at(delta, target, now_us);
        self.phone_rest_us = now_us;
        if waiting {
            self.trim_waiting_phone(now_us);
        }
    }

    fn poll_confirmed(
        &mut self, target: ScrollTarget, now_us: u64, delivered_us: u64, page: Option<PhonePage>,
    ) -> (PadState, Option<u8>) {
        if target != ScrollTarget::Phone {
            return self.poll(target, now_us, delivered_us, false);
        }
        self.select(target);
        if self.last_phone_page.is_none() || self.phone_waiting || page.is_none() {
            self.trim_waiting_phone(now_us);
        }
        let Some(page) = page else {
            self.phone_waiting = true;
            self.release_phone(now_us);
            return (PadState::default(), None);
        };
        // An unannounced page change can turn a horizontal notch into a
        // vertical one. Only explicit navigation starts an unassigned queue.
        if self.last_phone_page.is_some_and(|previous| previous != page) {
            self.clear_phone_page(now_us);
        }
        self.last_phone_page = Some(page);
        self.phone_waiting = false;
        self.first_phone_page = false;
        self.poll(target, now_us, delivered_us, false)
    }

    fn poll(
        &mut self, target: ScrollTarget, now_us: u64, delivered_us: u64, phone_page_pending: bool,
    ) -> (PadState, Option<u8>) {
        // Use Alt as it was when the wheel moved. Releasing it between the
        // window message and the next input read keeps the last notch intact.
        if !(target.is_map() && self.target.is_map()) {
            self.select(target);
        }
        // The title can poll the pad much more slowly than our input thread.
        // Wait for it to read both the press and the neutral gap.
        let ready = self.changed_at.is_none_or(|changed| {
            delivered_us >= changed || now_us.saturating_sub(changed) >= super::WHEEL_STALL_CAP_US
        });
        let before = self.wheel.now;
        let start_press = target != ScrollTarget::Phone || !phone_page_pending;
        let pulse = self.wheel.poll_ready(now_us / 1000, Some(ready), start_press);
        if before != self.wheel.now {
            self.changed_at = Some(now_us);
        }
        let mut pad = PadState::default();
        match pulse {
            Some((WHEEL_UP, ScrollTarget::MapZoom)) => pad.right_trigger = 1.0,
            Some((WHEEL_DOWN, ScrollTarget::MapZoom)) => pad.left_trigger = 1.0,
            Some((key, ScrollTarget::Phone)) => return (pad, Some(key)),
            Some((WHEEL_UP, _)) => pad.buttons = UP,
            Some((WHEEL_DOWN, _)) => pad.buttons = DOWN,
            _ => {}
        }
        (pad, None)
    }
}

pub(super) fn clear_native_scroll() {
    super::lock(&NATIVE_SCROLL).select(ScrollTarget::None);
}

pub(super) fn contextual_phone_wheel() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        cfg!(feature = "diagnostics")
            && std::env::var_os("VICTORY_PHONE_HUD").is_some_and(|v| v == "1")
            && std::env::var_os("VICTORY_PHONE_WHEEL_CONTEXT").is_some_and(|v| v == "1")
    })
}

pub(super) fn direct_app_detection() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PHONE_DIRECT_APP").is_some_and(|v| v == "1"))
}

pub(super) fn phone_scroll_transition(open: bool, first_open: bool) {
    super::lock(&NATIVE_SCROLL).phone_transition(open, first_open, super::now());
}

pub(crate) fn native_wheel_scroll(hwnd: HWND, delta: i16) -> bool {
    if victory_gpu::SETTINGS_MENU_OPEN.load(Relaxed)
        || crate::modules::lifecycle::key_panel_open()
        || unsafe { wm::GetForegroundWindow() } != hwnd
    {
        return false;
    }
    // SAFETY: VK_RBUTTON and VK_MENU query only the current key state.
    let (aim, alt) = unsafe { (GetAsyncKeyState(2) < 0, GetAsyncKeyState(0x12) < 0) };
    let in_menu = crate::mousehook::is_menu_or_paused();
    let phone = !in_menu && crate::mousehook::is_phone_active();
    let captured = super::mouse_captured();
    if !in_menu && !phone && captured && crate::mousehook::is_radial_wheel_active() {
        super::on_mouse_wheel(delta);
        return true;
    }
    let mode = scroll_target(ScrollContext {
        in_menu,
        map_open: in_menu && crate::mousehook::is_map_active(),
        aiming: captured && aim && !crate::mousehook::vehicle_seat().uses_driving_controls(),
        alt,
        phone,
        ..Default::default()
    });
    let mut scroll = super::lock(&NATIVE_SCROLL);
    if contextual_phone_wheel() {
        scroll.queue_confirmed(mode, i32::from(delta), super::now());
    } else {
        scroll.queue_scroll(mode, i32::from(delta));
    }
    mode != ScrollTarget::None
}

pub(super) fn native_scroll_pad(context: ScrollContext) -> (PadState, Option<u8>) {
    if !super::pc_input_profile() {
        return (PadState::default(), None);
    }
    let mut scroll = super::lock(&NATIVE_SCROLL);
    let target = scroll_target(context);
    let now = super::now();
    let delivered = super::PAD_DELIVERED_TS.load(Relaxed);
    if contextual_phone_wheel() {
        scroll.poll_confirmed(target, now, delivered, context.confirmed_page)
    } else {
        scroll.poll(target, now, delivered, context.phone_page_pending)
    }
}

#[derive(Default)]
struct Mouse {
    window: usize,
    velocity: [f32; 2],
    stick: [f32; 2],
    last: Option<Instant>,
    last_motion: Option<Instant>,
    centered: bool,
}
fn mouse() -> std::sync::MutexGuard<'static, Mouse> {
    static STATE: OnceLock<Mutex<Mouse>> = OnceLock::new();
    STATE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

// Sample cursor displacement on the input polling thread, independently of frame delivery.
fn recenter(hwnd: HWND, centered: bool) -> Option<[i32; 2]> {
    if crate::modules::lifecycle::mouse_dragging() {
        return None;
    }
    let mut rect = RECT::default();
    let mut cursor = POINT::default();
    unsafe {
        if wm::GetClientRect(hwnd, &mut rect) == 0 || rect.right <= 0 || rect.bottom <= 0 {
            return None;
        }
        let mut top_left = POINT { x: 0, y: 0 };
        let mut bottom_right = POINT {
            x: rect.right,
            y: rect.bottom,
        };
        if windows_sys::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut top_left) == 0
            || windows_sys::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut bottom_right) == 0
            || wm::GetCursorPos(&mut cursor) == 0
            || wm::GetForegroundWindow() != hwnd
        {
            return None;
        }
        // Do not pull the cursor from the title bar or outside the client area
        // before mouse look is already centered.
        if !centered
            && (cursor.x < top_left.x
                || cursor.x >= bottom_right.x
                || cursor.y < top_left.y
                || cursor.y >= bottom_right.y)
        {
            return None;
        }
        let center = POINT {
            x: top_left.x + (bottom_right.x - top_left.x) / 2,
            y: top_left.y + (bottom_right.y - top_left.y) / 2,
        };
        let delta = [cursor.x - center.x, cursor.y - center.y];
        if delta != [0, 0] && wm::SetCursorPos(center.x, center.y) == 0 {
            return None;
        }
        Some(delta)
    }
}

impl Mouse {
    fn update_look(&mut self, delta: [i32; 2], now: Instant, elapsed: Duration, sensitivity: f32) {
        if delta != [0, 0] {
            self.last_motion = Some(now);
        }
        if self
            .last_motion
            .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(40))
        {
            self.velocity = [0.0; 2];
            self.stick = [0.0; 2];
            return;
        }
        let seconds = elapsed.as_secs_f32();
        let weight = 1.0 - (-seconds / 0.020).exp();
        // Filter velocity before limiting it. Clamping bursts first loses motion at low FPS.
        for (v, d) in self
            .velocity
            .iter_mut()
            .zip([delta[0] as f32, -(delta[1] as f32)])
        {
            let target = d * sensitivity * 0.008 / seconds;
            *v += weight * (target - *v);
        }
        let length = self.velocity[0].hypot(self.velocity[1]);
        if length <= 0.001 {
            self.stick = [0.0; 2];
        } else {
            // Map small movements beyond the controller dead zone, retaining direction.
            let gain = (0.24 + 0.76 * length.min(1.0)) / length;
            self.stick = self.velocity.map(|v| v * gain);
        }
    }
}
pub(super) fn sample() -> Option<PadState> {
    let b = config()?;
    let mut m = mouse();
    // F1 open or window being dragged/resized: leave the cursor free.
    if victory_gpu::SETTINGS_MENU_OPEN.load(Relaxed) || crate::modules::lifecycle::mouse_dragging() {
        *m = Mouse::default();
        *wheel() = Wheel::default();
        return Some(PadState::default());
    }
    let hwnd = unsafe { wm::GetForegroundWindow() };
    let mut pid = 0;
    unsafe { wm::GetWindowThreadProcessId(hwnd, &mut pid) };
    if hwnd.is_null() || pid != std::process::id() {
        *m = Mouse::default();
        *wheel() = Wheel::default();
        return Some(PadState::default());
    }
    if m.window != hwnd as usize {
        *m = Mouse {
            window: hwnd as usize,
            ..Default::default()
        };
    }
    let now = Instant::now();
    let elapsed = m
        .last
        .map_or(Duration::from_millis(8), |last| now.duration_since(last));
    if elapsed >= Duration::from_millis(8) {
        let displacement = recenter(hwnd, m.centered);
        let delta = if m.centered {
            displacement.unwrap_or_default()
        } else {
            [0, 0]
        };
        m.centered = displacement.is_some();
        m.update_look(delta, now, elapsed, b.sensitivity);
        m.last = Some(now);
    }
    static START: OnceLock<Instant> = OnceLock::new();
    let ms = now.duration_since(*START.get_or_init(|| now)).as_millis() as u64;
    let wheel_key = wheel().poll(ms);
    let held = |vk: u8| match vk {
        WHEEL_UP | WHEEL_DOWN => wheel_key == Some(vk),
        _ => (unsafe { GetAsyncKeyState(vk.into()) }) < 0,
    };
    let pressed = mapped_pressed(&b, None, |_, _| true, held);
    let axes = b
        .axes
        .each_ref()
        .map(|keys| u8::from(keys.iter().any(&pressed)) as f32);
    Some(PadState {
        buttons: b
            .buttons
            .iter()
            .filter(|(chord, _)| pressed(chord))
            .fold(0, |v, (_, bit)| v | bit),
        left_trigger: axes[0],
        right_trigger: axes[1],
        left_x: axes[3] - axes[2],
        left_y: axes[5] - axes[4],
        right_x: m.stick[0],
        right_y: m.stick[1],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pc_vehicle_controls_use_keyboard_pedals_and_keep_menu_confirm() {
        let b = parse("MoveUp=W\nMoveDown=S\nMoveLeft=A\nMoveRight=D\nRT=Mouse1\nLT=Mouse2\nA=Z,Shift,Mouse5\nB=X\nX=Space,R\nY=F\nLB=Tab\nRB=Q\nLS=Ctrl\nDpadUp=1,Up\nDpadDown=2,Down\nDpadLeft=3,Left\nDpadRight=4,Right").unwrap();
        let keys = |vks: &[u8]| {
            vks.iter().map(|&virtual_key| KeyState { virtual_key, ..Default::default() }).collect::<Vec<_>>()
        };
        let map = |vks: &[u8], mouse, seat, menu| {
            map_input(&b, &keys(vks), mouse, InputContext {
                seat, menu, allow_stick_mode: true, ..Default::default()
            }).pad
        };
        let driver = |vks: &[u8]| map(vks, 0, VehicleSeat::Driver, false);
        let gas = map(&[b'W', b'D'], (1 << 1) | (1 << 2), VehicleSeat::Driver, false);
        assert_eq!((gas.left_trigger, gas.right_trigger, gas.left_x, gas.left_y), (0.0, 1.0, 1.0, 0.0));
        assert_eq!(gas.buttons, RIGHT_SHOULDER);
        let right_mouse = 1 << 2;
        assert_eq!(map(&[], right_mouse, VehicleSeat::Driver, false), PadState::default());
        assert_eq!(map(&[9], right_mouse, VehicleSeat::Driver, false).buttons, LEFT_SHOULDER);
        assert_eq!(map(&[], right_mouse, VehicleSeat::None, false).left_trigger, 1.0);
        let brake = driver(&[b'S', b'A']);
        assert_eq!((brake.left_trigger, brake.right_trigger, brake.left_x), (1.0, 0.0, -1.0));
        let buttons = driver(&[b' ', b'F', b'E', b'H', b'Q', b'Z']);
        assert_eq!(buttons.buttons, A | Y | LEFT_STICK | X);
        // The configured LS key and the driving horn key feed the same
        // click, and must both work while a pedal and steering are held.
        for horn in [0xa2, b'E'] {
            let drive = driver(&[b'W', b'D', horn]);
            assert_eq!((drive.buttons, drive.right_trigger, drive.left_x), (LEFT_STICK, 1.0, 1.0));
            assert_eq!(driver(b"WD").buttons, 0);
        }
        assert_eq!(driver(b" ").buttons, A);
        assert_eq!(driver(b"R").buttons, 0);
        assert_eq!(driver(&[b'Q']).buttons, 0);
        assert_eq!(driver(&[9, b'Q']).buttons, LEFT_SHOULDER | RIGHT_SHOULDER);
        assert_eq!(driver(&[b'3', b'Q']).buttons, LEFT | RIGHT_SHOULDER);
        assert_eq!(driver(b"1 ").buttons, UP | X);
        assert_eq!(driver(&[38, b'R']).buttons, UP | X);
        assert_eq!(driver(b"1X").buttons, UP | B);
        assert_eq!(driver(b"1Z").buttons, UP | A);
        assert_eq!(driver(b"1 E").buttons, UP | X | LEFT_STICK);
        assert_eq!(driver(&[b'1', 0xa0]).buttons, UP);
        assert_eq!(map(b"1", 1 << 6, VehicleSeat::Driver, false).buttons, UP | A);
        assert_eq!(driver(&[9, b' ']).buttons, LEFT_SHOULDER | X);
        let greeting = driver(b"1 WD");
        assert_eq!((greeting.buttons, greeting.right_trigger, greeting.left_x), (UP | X, 1.0, 1.0));
        let radial = InputContext { seat: VehicleSeat::Driver, radial: true, ..Default::default() };
        for (number, direction, action) in [(b'2', DOWN, X), (b'3', LEFT, A), (b'4', RIGHT, A)] {
            let held = [number, b' '];
            assert_eq!(driver(&held).buttons, direction | action);
            assert_eq!(map_input(&b, &keys(&held), 0, radial).pad.buttons, direction | X);
        }
        let page = map_input(&b, &keys(&[b'Q']), 1 << 1, radial).pad;
        assert_eq!((page.buttons, page.right_trigger), (RIGHT_SHOULDER, 0.0));
        assert_eq!(map_input(&b, &keys(&[b'Z', b'3']), 0, radial).pad.buttons, A | LEFT);
        assert_eq!(map_input(&b, &keys(&[b' ', 0xa0]), 0, radial).pad.buttons, X);
        let pause = map(&[b'Z', 0xa2], 0, VehicleSeat::Driver, true);
        assert_eq!(pause.buttons, A);
        let on_foot = map(&[b'W', 0xa0], 0, VehicleSeat::None, false);
        assert_eq!((on_foot.buttons, on_foot.left_y, on_foot.right_trigger), (A, 1.0, 0.0));
    }

    #[test]
    fn pc_bicycle_uses_pedals_steering_and_bicycle_face_buttons() {
        let b = parse("MoveUp=W\nMoveDown=S\nMoveLeft=A\nMoveRight=D\nRT=Mouse1\nLT=Mouse2\nA=Shift,Z\nB=X\nX=Space,R\nY=F\nDpadUp=1\nStickMode=Alt").unwrap();
        let sample = |vks: &[u8], mouse, context| {
            let keys: Vec<_> = vks.iter().map(|&virtual_key| KeyState { virtual_key, ..Default::default() }).collect();
            map_input(&b, &keys, mouse, context).pad
        };
        let rider = InputContext { seat: VehicleSeat::BicycleRider, ..Default::default() };
        let moving = sample(b"WD", 0, rider);
        assert_eq!((moving.right_trigger, moving.left_x, moving.left_y, moving.buttons), (1.0, 1.0, 0.0, 0));
        let looking = InputContext { allow_stick_mode: true, ..rider };
        let looking_and_pedaling = sample(&[0xa4, b'W', b'D'], 0, looking);
        let diagonal = std::f32::consts::FRAC_1_SQRT_2;
        assert_eq!(looking_and_pedaling, PadState { left_x: diagonal, left_y: diagonal, ..moving });
        assert_eq!(sample(b"WD", 0, looking), moving);
        let braking = sample(b"SA", 0, rider);
        assert_eq!((braking.left_trigger, braking.left_x, braking.right_trigger), (1.0, -1.0, 0.0));
        let sprint = sample(&[b'W', 0xa0], 0, rider);
        assert_eq!((sprint.right_trigger, sprint.buttons, sprint.left_y), (1.0, A, 0.0));
        assert_eq!(sample(b" ", 0, rider).buttons, B);
        assert_eq!(sample(b"F", 0, rider).buttons, Y);
        assert_eq!(sample(b"E", 0, rider).buttons, LEFT_STICK);
        assert_eq!(sample(b"1 ", 0, rider).buttons, UP | X);
        assert_eq!(sample(&[], (1 << 1) | (1 << 2), rider).right_trigger, 0.0);
        assert_eq!(sample(&[], 0, rider), PadState::default());
        assert_eq!(sample(b"W", 0, InputContext::default()).right_trigger, 0.0);
        let pilot = InputContext { seat: VehicleSeat::AircraftPilot, ..rider };
        let pitch = sample(b"W", 1 << 1, pilot);
        assert_eq!((pitch.left_y, pitch.right_trigger), (1.0, 1.0));
    }

    #[test]
    fn pc_classic_bicycle_pedals_without_applying_its_front_brake() {
        let b = parse("MoveUp=W\nMoveDown=S\nMoveLeft=A\nMoveRight=D\nRT=Mouse1\nA=Shift,Z,Mouse5\nX=Space,R\nY=F\nStickMode=Alt").unwrap();
        let sample = |vks: &[u8], context| {
            let keys: Vec<_> = vks.iter().map(|&virtual_key| KeyState { virtual_key, ..Default::default() }).collect();
            map_input(&b, &keys, 0, context).pad
        };
        let rider = InputContext { seat: VehicleSeat::BicycleRider, classic_bicycle: true, ..Default::default() };
        let moving = sample(b"WD", rider);
        assert_eq!((moving.buttons, moving.left_x, moving.left_y, moving.right_trigger), (A, 1.0, 0.0, 0.0));
        assert_eq!(sample(b"W ", rider).buttons, A | X);
        assert_eq!(sample(b"WF", rider).buttons, A | Y);
        assert_eq!(sample(b"E", rider).buttons, LEFT_STICK);
        assert_eq!(sample(b"ZH", rider).buttons, 0);
        let braking = sample(b"WS", rider);
        assert_eq!((braking.buttons, braking.left_trigger, braking.right_trigger), (0, 1.0, 0.0));
        let looking = InputContext { allow_stick_mode: true, ..rider };
        assert_eq!(sample(&[0xa4, b'W'], looking), PadState { buttons: A, left_y: 1.0, ..Default::default() });
        assert_eq!(
            sample(&[0xa4, b'S'], looking),
            PadState { left_y: -1.0, left_trigger: 1.0, ..Default::default() },
        );
        assert_eq!(sample(b"WD", looking), moving);
        let radial = InputContext { radial: true, ..rider };
        assert_eq!(sample(b"W", radial), PadState::default());
        assert_eq!(sample(b"WZ", radial).buttons, A);
        let phone = InputContext { phone: true, ..rider };
        assert_eq!(sample(b"W", phone), PadState::default());
        let driver = InputContext { seat: VehicleSeat::Driver, ..rider };
        assert_eq!(sample(b"W", driver).right_trigger, 1.0);
    }

    #[test]
    fn pc_inputs_bind_either_side_button_and_number_or_arrow_directions() {
        let b = parse("A=Z,Mouse4,Shift\nB=\nRT=Mouse5\nLT=Mouse2\nDpadUp=1,Up\nDpadDown=2,Down\nDpadLeft=3,Left\nDpadRight=4,Right").unwrap();
        let context = InputContext {
            allow_stick_mode: true, ..Default::default()
        };
        let keys = |v: u8| [KeyState { virtual_key: v, ..Default::default() }];
        for context in [context, InputContext { menu: true, ..context }, InputContext { seat: VehicleSeat::Driver, radial: true, ..context }] {
            let side = map_input(&b, &[], 1 << 5, context);
            let z = map_input(&b, &keys(b'Z'), 0, context);
            assert_eq!(side.pad, z.pad);
            assert_eq!(side.pad.buttons & A, A);
            if context.radial {
                assert_eq!(map_input(&b, &keys(0xa0), 0, context).pad.buttons & A, 0);
            }
            for (number, arrow, direction) in [(b'1', 38, UP), (b'2', 40, DOWN), (b'3', 37, LEFT), (b'4', 39, RIGHT)] {
                assert_eq!(map_input(&b, &keys(number), 0, context).pad.buttons, direction);
                assert_eq!(map_input(&b, &keys(arrow), 0, context).pad.buttons, direction);
            }
        }
        assert_eq!(map_input(&b, &[], 1 << 1, context).pad.right_trigger, 0.0);
        assert_eq!(map_input(&b, &[], 1 << 6, context).pad.right_trigger, 1.0);
        assert_eq!(map_input(&b, &keys(0x68), 0, context).pad.buttons, 0);
    }

    #[test]
    fn pc_chords_take_priority_over_their_component_bindings() {
        let bindings = parse("A=Z,Mouse4\nLS=Ctrl\nB=Ctrl+Mouse4\nDpadUp=1").unwrap();
        let ctrl = KeyState { virtual_key: 0xa2, ..Default::default() };
        let up = KeyState { virtual_key: b'1', ..Default::default() };
        let context = InputContext {
            allow_stick_mode: true, ..Default::default()
        };
        for context in [context, InputContext { menu: true, ..context }] {
            let chord = map_input(&bindings, &[ctrl, up], 1 << 5, context);
            assert_eq!(chord.pad.buttons, B | UP);
            assert_eq!(map_input(&bindings, &[], 1 << 5, context).pad.buttons & A, A);
        }
        assert!(parse("A=Ctrl+").is_err());
    }

    #[test]
    fn inactive_focus_chord_does_not_steal_movement_or_throttle() {
        let bindings = parse("FocusMode=Ctrl+W\nMoveUp=W").unwrap();
        let keys = [0xa2, b'W'].map(|virtual_key| KeyState { virtual_key, ..Default::default() });
        let foot = InputContext::default();
        let driver = InputContext { seat: VehicleSeat::Driver, ..foot };
        let open_phone = InputContext { phone: true, ..foot };
        let phone_driver = InputContext { phone: true, ..driver };
        let gameplay = map_input(&bindings, &keys, 0, foot).pad;
        assert_eq!((gameplay.buttons, gameplay.left_y), (FOCUS_CLICK, 0.0));
        assert_eq!(map_input(&bindings, &keys, 0, open_phone).pad.left_y, 1.0);
        let driving = map_input(&bindings, &keys, 0, driver).pad;
        assert_eq!((driving.buttons, driving.right_trigger), (FOCUS_CLICK, 0.0));
        assert_eq!(map_input(&bindings, &keys, 0, phone_driver).pad.right_trigger, 1.0);
    }

    #[test]
    fn pc_trigger_release_keeps_aim_held() {
        let bindings = parse("LT=Mouse2\nRT=Mouse1").unwrap();
        let context = InputContext::default();
        let aim = 1 << 2;
        for (mouse, expected_rt) in [(aim, 0.0), (aim | (1 << 1), 1.0), (aim, 0.0), (aim, 0.0)] {
            let pad = map_input(&bindings, &[], mouse, context).pad;
            assert_eq!((pad.left_trigger, pad.right_trigger), (1.0, expected_rt));
        }
    }

    #[test]
    fn pc_focus_clicks_both_sticks_with_one_key() {
        let bindings = parse("LS=Ctrl\nRS=C\nFocusMode=G").unwrap();
        let key = |virtual_key| KeyState { virtual_key, ..Default::default() };
        let context = InputContext::default();
        assert_eq!(map_input(&bindings, &[key(b'G')], 0, context).pad.buttons, FOCUS_CLICK);
        assert_eq!(map_input(&bindings, &[key(0xa2), key(b'C')], 0, context).pad.buttons, LEFT_STICK);
        assert_eq!(map_input(&bindings, &[key(b'C')], 0, context).pad.buttons, RIGHT_STICK);
        assert_eq!(map_input(&bindings, &[key(b'G')], 0, InputContext { menu: true, ..context }).pad.buttons, 0);
        let driver = InputContext { seat: VehicleSeat::Driver, ..context };
        let focus = map_input(&bindings, &[key(b'G')], 0, driver);
        assert_eq!(focus.pad.buttons, FOCUS_CLICK);
        assert!(!focus.vehicle_look_button);
        let focus_and_look = map_input(&bindings, &[key(b'G'), key(b'C')], 0, driver);
        assert_eq!(focus_and_look.pad.buttons, FOCUS_CLICK);
        assert!(focus_and_look.vehicle_look_button);
    }

    #[test]
    fn pc_minigame_delivers_both_sticks_in_a_vehicle_and_in_a_modal() {
        let bindings = parse(
            "StickMode=Alt\nMoveUp=W\nMoveRight=D\nRightStickUp=I\nRightStickLeft=J\nRT=Mouse1",
        ).unwrap();
        let keys = [0xa4, b'W', b'D', b'I', b'J'].map(|virtual_key| KeyState {
            virtual_key, ..Default::default()
        });
        let driver = InputContext {
            seat: VehicleSeat::Driver, allow_stick_mode: true, ..Default::default()
        };
        let diagonal = std::f32::consts::FRAC_1_SQRT_2;
        for context in [driver, InputContext { menu: true, ..driver }] {
            let right_mouse = 1 << 2;
            assert!(map_input(&bindings, &keys, 0, context).manual_sticks);
            assert!(!map_input(&bindings, &keys[1..], right_mouse, context).manual_sticks);
            let manual = map_input(&bindings, &keys, right_mouse, context);
            assert!(manual.manual_sticks);
            assert_eq!((manual.pad.left_x, manual.pad.left_y), (diagonal, diagonal));
            assert_eq!((manual.pad.right_x, manual.pad.right_y), (0.0, 0.0));
            assert_eq!(manual.pad.right_trigger, 0.0);
            assert_eq!(map_input(&bindings, &keys, right_mouse | (1 << 1), context).pad.right_trigger, 1.0);
        }
        let in_phone = InputContext { menu: true, allow_stick_mode: false, phone: true, ..driver };
        assert!(!map_input(&bindings, &keys, 1 << 1, in_phone).manual_sticks);
        let radial = InputContext { radial: true, allow_stick_mode: false, ..driver };
        let alt = map_input(&bindings, &keys, 0, radial);
        assert!(alt.stick_modifier && !alt.manual_sticks);
        assert!(!map_input(&bindings, &keys[1..], 0, radial).stick_modifier);
        assert_eq!(map_input(&bindings, &keys[1..], 0, driver).pad.right_trigger, 1.0);
    }

    #[test]
    fn pc_stick_mode_respects_an_explicit_mouse_button_chord() {
        let bindings = parse("StickMode=Alt+Mouse2").unwrap();
        let alt = [KeyState { virtual_key: 0xa4, ..Default::default() }];
        let can_use = InputContext { allow_stick_mode: true, ..Default::default() };
        assert!(!map_input(&bindings, &alt, 0, can_use).manual_sticks);
        assert!(!map_input(&bindings, &[], 1 << 2, can_use).manual_sticks);
        assert!(map_input(&bindings, &alt, 1 << 2, can_use).manual_sticks);
        assert!(!map_input(&bindings, &alt, 1 << 2, InputContext::default()).manual_sticks);
    }

    #[test]
    fn pc_activity_can_hold_both_sticks_and_each_trigger_then_return_to_menu_input() {
        use super::super::{MouseStick, PadOverlay};
        let bindings = parse("StickMode=Alt\nMoveUp=W\nMoveRight=D\nLT=Mouse2\nRT=Mouse1\nB=X").unwrap();
        let keys = [0xa4, b'W', b'D'].map(|virtual_key| KeyState { virtual_key, ..Default::default() });
        let context = InputContext { menu: true, allow_stick_mode: true, ..Default::default() };
        let mut mouse_stick = MouseStick::default();
        mouse_stick.push(80, -40);
        let sample = |keys: &[KeyState], mouse| {
            let mut input = map_input(&bindings, keys, mouse, context);
            if input.manual_sticks {
                (input.pad.right_x, input.pad.right_y) = (mouse_stick.x, mouse_stick.y);
            }
            PadOverlay { mapped_keys: Some(input.pad), manual_sticks: input.manual_sticks, ..Default::default() }
                .apply(input.pad)
        };
        let diag = std::f32::consts::FRAC_1_SQRT_2;
        let both = sample(&keys, (1 << 1) | (1 << 2));
        assert_eq!((both.left_x, both.left_y, both.right_x, both.right_y), (diag, diag, 0.5, 0.25));
        assert_eq!((both.left_trigger, both.right_trigger), (1.0, 1.0));
        let left_only = sample(&keys, 1 << 2);
        assert_eq!((left_only.left_trigger, left_only.right_trigger, left_only.right_x), (1.0, 0.0, 0.5));
        let alt_only = sample(&keys, 0);
        assert_eq!((alt_only.left_trigger, alt_only.right_trigger, alt_only.right_x), (0.0, 0.0, 0.5));
        let back = [KeyState { virtual_key: b'X', ..Default::default() }];
        assert_eq!(sample(&back, 1 << 2), PadState { buttons: B, ..Default::default() });
    }

    #[test]
    fn pc_phone_wheel_routes_to_the_visible_page() {
        let bindings = parse("A=Z,Mouse4\nPhoneBack=Mouse5").unwrap();
        let phone = InputContext { seat: VehicleSeat::Driver, phone: true, ..Default::default() };
        for (wheel, home, app, y) in [(WHEEL_UP, LEFT, UP, 1.0), (WHEEL_DOWN, RIGHT, DOWN, -1.0)] {
            let context = InputContext { phone_wheel: Some(wheel), ..phone };
            let home_pad = map_input(&bindings, &[], 1 << 5, context).pad;
            assert_eq!((home_pad.buttons, home_pad.right_y), (home | A, 0.0));
            let app_pad = map_input(&bindings, &[], 1 << 5, InputContext {
                phone_page: PhonePage::App, ..context
            }).pad;
            assert_eq!((app_pad.buttons, app_pad.right_y), (app | A, y));
            let outside = map_input(&bindings, &[], 0, InputContext { phone: false, ..context }).pad;
            assert_eq!((outside.buttons, outside.right_y), (0, 0.0));
        }
        let remapped = parse("PhonePreviousApp=\nPhoneUp=U\nPhoneBack=Mouse5").unwrap();
        let context = InputContext { phone_page: PhonePage::App, phone_wheel: Some(WHEEL_UP), ..phone };
        let pad = map_input(&remapped, &[], 1 << 6, context).pad;
        assert_eq!((pad.buttons, pad.right_y), (B, 1.0));
        let key = KeyState { virtual_key: b'U', ..Default::default() };
        assert_eq!(map_input(&remapped, &[key], 0, context).pad.buttons, UP);
        assert_eq!(map_input(&bindings, &[], 0, phone).pad.right_y, 0.0);
    }

    #[test]
    fn phone_page_tracks_confirm_and_back_edges_while_the_hud_is_open() {
        let mut phone = PhoneNavigation::default();
        assert!(!phone.observe(true, A, None));
        assert_eq!(phone.page, PhonePage::Home);
        assert!(!phone.observe(true, A, None));
        assert!(!phone.observe(true, 0, None));
        assert!(phone.observe(true, A, None));
        assert_eq!(phone.page, PhonePage::App);
        assert!(!phone.observe(true, A, None));
        assert!(!phone.observe(true, 0, None));
        assert!(phone.observe(true, B, None));
        assert_eq!(phone.page, PhonePage::Home);
        assert!(!phone.observe(false, B, None));
        assert!(!phone.observe(true, 0, None));
    }

    #[test]
    fn phone_page_follows_hud_during_nested_back_and_direct_app_open() {
        let mut phone = PhoneNavigation::default();
        assert!(phone.observe(true, 0, Some(PhonePage::App)));
        assert!(!phone.observe(true, B, Some(PhonePage::App)));
        assert_eq!(phone.page, PhonePage::App);
        assert!(!phone.observe(true, 0, Some(PhonePage::App)));
        assert!(phone.observe(true, 0, Some(PhonePage::Home)));
        assert!(!phone.observe(true, A, Some(PhonePage::Home)));
        assert_eq!(phone.page, PhonePage::Home);
    }

    #[test]
    fn pc_stick_rotation_covers_every_quadrant_and_leaves_room_for_slow_frames() {
        let key = |virtual_key| KeyState { virtual_key, ..Default::default() };
        let mut hold = StickHold::default();
        let reel = [key(b'E')];
        assert_eq!(hold.sample(0, 0, &reel, true, true), Some(Stick::Right(0.0, 1.0)));
        for (phase, expected) in [(1, (1.0, 0.0)), (2, (0.0, -1.0)), (3, (-1.0, 0.0)), (4, (0.0, 1.0))] {
            for sample in 1..=5 {
                let ms = ((phase - 1) * 5 + sample) * 40;
                let Some(Stick::Right(x, y)) = hold.sample(ms, u64::from(ms), &reel, true, true) else {
                    panic!("reel must move the right stick");
                };
                if sample == 5 {
                    assert!((x - expected.0).abs() < 1e-5 && (y - expected.1).abs() < 1e-5);
                }
            }
        }
        assert_eq!(hold.sample(810, 810, &reel, false, true), None);
        assert_eq!(hold.sample(1000, 1, &reel, true, true), Some(Stick::Right(0.0, 1.0)));
        assert_eq!(hold.sample(2000, 1, &reel, true, true), Some(Stick::Right(0.0, 1.0)));
        let Some(Stick::Right(x, y)) = hold.sample(3000, 2, &reel, true, true) else {
            panic!("reel must resume on the next read");
        };
        assert!((0.0..0.5).contains(&x) && y > 0.8);
        assert_eq!(hold.sample(3016, 3, &[key(b'E'), key(PC_RIGHT_LOCK_KEY)], true, true), None);
        assert_eq!(hold.sample(3032, 4, &[], true, true), None);
    }

    #[test]
    fn pc_lock_hold_lingers_at_each_angle_and_selects_the_requested_stick() {
        let key = |virtual_key| KeyState { virtual_key, ..Default::default() };
        let mut hold = StickHold::default();
        let right_lock = [key(PC_RIGHT_LOCK_KEY)];
        assert_eq!(hold.sample(0, 0, &right_lock, false, true), Some(Stick::Right(0.0, 1.0)));
        for tick in 1..80 {
            assert_eq!(hold.sample(tick * 40, u64::from(tick), &right_lock, false, true), Some(Stick::Right(0.0, 1.0)));
        }
        let Some(Stick::Right(x, y)) = hold.sample(3200, 80, &right_lock, false, true) else {
            panic!("right lock must remain on the right stick");
        };
        assert!(x > 0.3 && y > 0.9);
        assert_eq!(hold.sample(3240, 81, &[key(b'T')], false, true), Some(Stick::Left(0.0, 1.0)));
        assert_eq!(hold.sample(3280, 82, &[], false, true), None);
    }

    #[test]
    fn overlapping_lock_keys_do_not_cancel_the_active_stick() {
        let key = |virtual_key| KeyState { virtual_key, ..Default::default() };
        let mut hold = StickHold::default();
        let right = key(PC_RIGHT_LOCK_KEY);
        let left = key(PC_LEFT_LOCK_KEY);
        let right_up = Some(Stick::Right(0.0, 1.0));
        let left_up = Some(Stick::Left(0.0, 1.0));
        assert_eq!(hold.sample(0, 0, &[right], false, true), right_up);
        assert_eq!(hold.sample(60, 1, &[right, left], false, true), right_up);
        assert_eq!(hold.sample(120, 2, &[left], false, true), left_up);
        assert_eq!(hold.sample(180, 3, &[left, right], false, true), left_up);
        assert_eq!(hold.sample(240, 4, &[right], false, true), right_up);
        assert_eq!(hold.sample(300, 5, &[], false, true), None);
    }

    #[test]
    fn pc_scroll_follows_the_active_context_and_clears_stale_presses() {
        let game = ScrollContext::default();
        let menu = ScrollContext { in_menu: true, ..game };
        let map = ScrollContext { map_open: true, ..menu };
        let aim = ScrollContext { aiming: true, ..game };
        assert_eq!(scroll_target(game), ScrollTarget::Dpad);
        assert_eq!(scroll_target(menu), ScrollTarget::MenuList);
        assert_eq!(scroll_target(ScrollContext { alt: true, ..menu }), ScrollTarget::MenuList);
        assert_eq!(scroll_target(map), ScrollTarget::MapZoom);
        assert_eq!(scroll_target(ScrollContext { alt: true, ..map }), ScrollTarget::MapList);
        assert_eq!(scroll_target(ScrollContext { alt: true, phone: true, ..game }), ScrollTarget::Phone);
        assert_eq!(scroll_target(ScrollContext { phone: true, radial: true, ..map }), ScrollTarget::MapZoom);
        assert_eq!(scroll_target(ScrollContext { phone: true, radial: true, ..game }), ScrollTarget::Phone);
        assert_eq!(scroll_target(aim), ScrollTarget::AimZoom);
        assert_eq!(scroll_target(ScrollContext { radial: true, ..aim }), ScrollTarget::None);
        let mut scroll = NativeScroll::default();
        scroll.queue_scroll(ScrollTarget::Dpad, -120);
        assert_eq!(scroll.poll(ScrollTarget::Dpad, 1_000, u64::MAX, false).0.buttons, DOWN);
        scroll.queue_scroll(ScrollTarget::MenuList, 240);
        assert_eq!(scroll.poll(ScrollTarget::MenuList, 100_000, u64::MAX, false).0.buttons, UP);
        assert_eq!(scroll.poll(ScrollTarget::MapZoom, 101_000, u64::MAX, false).0, PadState::default());
        scroll.queue_scroll(ScrollTarget::MapZoom, 120);
        assert_eq!(scroll.poll(ScrollTarget::MapZoom, 102_000, u64::MAX, false).0.right_trigger, 1.0);
        scroll.queue_scroll(ScrollTarget::MapList, -120);
        assert_eq!(scroll.poll(ScrollTarget::MapZoom, 172_000, u64::MAX, false).0, PadState::default());
        let (pad, _) = scroll.poll(ScrollTarget::MapZoom, 212_000, u64::MAX, false);
        assert_eq!((pad.buttons, pad.left_trigger, pad.right_trigger), (DOWN, 0.0, 0.0));
        assert_eq!(scroll.poll(ScrollTarget::MenuList, 213_000, u64::MAX, false).0, PadState::default());
        scroll.queue_scroll(ScrollTarget::MapZoom, -120);
        assert_eq!(scroll.poll(ScrollTarget::MapZoom, 214_000, u64::MAX, false).0.left_trigger, 1.0);

        scroll.queue_scroll(ScrollTarget::Phone, 240);
        assert_eq!(scroll.poll(ScrollTarget::Phone, 215_000, u64::MAX, false), (PadState::default(), Some(WHEEL_UP)));
        assert_eq!(scroll.poll(ScrollTarget::MapZoom, 216_000, u64::MAX, false), (PadState::default(), None));
        scroll.queue_scroll(ScrollTarget::MapList, -240);
        let (pad, phone_wheel) = scroll.poll(ScrollTarget::MapZoom, 217_000, u64::MAX, false);
        assert_eq!((pad.buttons, pad.left_trigger, pad.right_trigger, phone_wheel), (DOWN, 0.0, 0.0, None));
        assert_eq!(scroll.poll(ScrollTarget::Phone, 218_000, u64::MAX, false), (PadState::default(), None));
        assert_eq!(scroll.poll(ScrollTarget::Phone, 500_000, u64::MAX, false), (PadState::default(), None));
    }

    #[test]
    fn map_notches_keep_their_routes_when_alt_changes_before_polling() {
        let mut scroll = NativeScroll::default();
        scroll.queue_scroll(ScrollTarget::MapList, -120);
        scroll.queue_scroll(ScrollTarget::MapZoom, 120);
        let (first, _) = scroll.poll(ScrollTarget::MapZoom, 1_000, u64::MAX, false);
        assert_eq!((first.buttons, first.right_trigger), (DOWN, 0.0));
        assert_eq!(scroll.poll(ScrollTarget::MapZoom, 71_000, u64::MAX, false).0, PadState::default());
        assert_eq!(scroll.poll(ScrollTarget::MapZoom, 111_000, u64::MAX, false).0.right_trigger, 1.0);
        scroll.queue_scroll(ScrollTarget::MapZoom, 60);
        scroll.queue_scroll(ScrollTarget::MapList, 60);
        assert_eq!(scroll.poll(ScrollTarget::MapList, 221_000, u64::MAX, false).0, PadState::default());
    }

    #[test]
    fn phone_scroll_waits_for_the_title_to_read_the_press_and_release() {
        let mut scroll = NativeScroll::default();
        scroll.queue_scroll(ScrollTarget::Phone, 240);
        assert_eq!(scroll.poll(ScrollTarget::Phone, 1_000, 0, false).1, Some(WHEEL_UP));
        assert_eq!(scroll.poll(ScrollTarget::Phone, 130_000, 0, false).1, Some(WHEEL_UP));
        assert_eq!(scroll.poll(ScrollTarget::Phone, 131_000, 130_000, false).1, None);
        assert_eq!(scroll.poll(ScrollTarget::Phone, 220_000, 130_000, false).1, None);
        assert_eq!(scroll.poll(ScrollTarget::Phone, 221_000, 220_000, false).1, Some(WHEEL_UP));
    }

    #[test]
    fn confirmed_phone_wheel_preserves_the_first_notch_on_home_and_direct_app_entry() {
        let bindings = parse("").unwrap();
        let target = ScrollTarget::Phone;
        for (page, direction, stick) in [(PhonePage::Home, LEFT, 0.0), (PhonePage::App, UP, 1.0)] {
            let mut scroll = NativeScroll::default();
            scroll.queue_confirmed(target, 60, 1_000);
            scroll.phone_transition(true, true, 2_000);
            assert_eq!(scroll.poll_confirmed(target, 3_000, u64::MAX, None).1, None);
            scroll.queue_confirmed(target, 60, 20_000);
            let pulse = scroll.poll_confirmed(target, 140_000, u64::MAX, Some(page)).1;
            let input = InputContext { phone: true, phone_page: page, phone_wheel: pulse, ..Default::default() };
            let pad = map_input(&bindings, &[], 0, input).pad;
            assert_eq!((pad.buttons, pad.right_y), (direction, stick));
            assert_eq!(scroll.poll_confirmed(target, 250_000, 0, Some(page)).1, pulse);
            assert_eq!(scroll.poll_confirmed(target, 251_000, 250_000, Some(page)).1, None);
            assert_eq!(scroll.poll_confirmed(target, 300_000, u64::MAX, Some(page)).1, None);
        }
    }

    #[test]
    fn direct_app_first_notch_survives_delayed_hud_recognition() {
        let mut scroll = NativeScroll { first_phone_page: true, ..Default::default() };
        let target = ScrollTarget::Phone;
        scroll.queue_confirmed(target, -WHEEL_DELTA, 1_000);
        assert_eq!(scroll.poll_confirmed(target, 650_000, u64::MAX, None).1, None);
        let pulse = scroll.poll_confirmed(target, 740_000, u64::MAX, Some(PhonePage::App)).1;
        let input = InputContext { phone: true, phone_page: PhonePage::App, phone_wheel: pulse, ..Default::default() };
        let pad = map_input(&parse("").unwrap(), &[], 0, input).pad;
        assert_eq!((pad.buttons, pad.right_y), (DOWN, -1.0));
        assert!(!scroll.first_phone_page);
    }

    #[test]
    fn confirmed_phone_wheel_discards_old_page_work_but_keeps_post_button_input() {
        let target = ScrollTarget::Phone;
        let mut scroll = NativeScroll::default();
        scroll.queue_confirmed(target, 2 * WHEEL_DELTA + 60, 1_000);
        assert_eq!(scroll.poll_confirmed(target, 2_000, u64::MAX, Some(PhonePage::Home)).1, Some(WHEEL_UP));
        scroll.phone_transition(true, false, 3_000);
        assert_eq!(scroll.poll_confirmed(target, 4_000, u64::MAX, None).1, None);
        scroll.queue_confirmed(target, 60, 10_000);
        assert_eq!(scroll.poll_confirmed(target, 45_000, u64::MAX, Some(PhonePage::App)).1, None);
        scroll.queue_confirmed(target, 60, 46_000);
        assert_eq!(scroll.poll_confirmed(target, 47_000, u64::MAX, Some(PhonePage::App)).1, Some(WHEEL_UP));
        scroll.phone_transition(true, false, 50_000);
        scroll.queue_confirmed(target, -WHEEL_DELTA, 51_000);
        assert_eq!(scroll.poll_confirmed(target, 52_000, u64::MAX, None).1, None);
        // Back from a nested app can stay in an app.
        assert_eq!(scroll.poll_confirmed(target, 120_000, u64::MAX, Some(PhonePage::App)).1, Some(WHEEL_DOWN));
        assert_eq!(scroll.poll_confirmed(target, 190_000, u64::MAX, Some(PhonePage::App)).1, None);
        assert_eq!(scroll.poll_confirmed(target, 240_000, u64::MAX, Some(PhonePage::App)).1, None);
    }

    #[test]
    fn confirmed_phone_wheel_does_not_replay_on_an_unannounced_page_or_after_closing() {
        let mut scroll = NativeScroll::default();
        let target = ScrollTarget::Phone;
        scroll.poll_confirmed(target, 1_000, u64::MAX, Some(PhonePage::Home));
        scroll.poll_confirmed(target, 2_000, u64::MAX, None);
        scroll.queue_confirmed(target, WHEEL_DELTA + 60, 3_000);
        assert_eq!(scroll.poll_confirmed(target, 4_000, u64::MAX, Some(PhonePage::App)).1, None);
        scroll.queue_confirmed(target, 60, 5_000);
        assert_eq!(scroll.poll_confirmed(target, 6_000, u64::MAX, Some(PhonePage::App)).1, None);
        scroll.queue_confirmed(target, WHEEL_DELTA, 7_000);
        scroll.phone_transition(false, false, 8_000);
        assert_eq!(scroll.poll_confirmed(ScrollTarget::Dpad, 9_000, u64::MAX, None).0.buttons, 0);
        assert_eq!(scroll.poll_confirmed(target, 10_000, u64::MAX, Some(PhonePage::Home)).1, None);
    }

    #[test]
    fn confirmed_phone_wheel_resumes_on_the_same_app_after_a_brief_miss() {
        let mut scroll = NativeScroll::default();
        let target = ScrollTarget::Phone;
        let app = Some(PhonePage::App);
        scroll.poll_confirmed(target, 1_000, u64::MAX, app);
        scroll.poll_confirmed(target, 2_000, u64::MAX, None);
        scroll.queue_confirmed(target, -60, 3_000);
        scroll.queue_confirmed(target, -60, 8_000);
        assert_eq!(scroll.poll_confirmed(target, 9_000, u64::MAX, None).1, None);
        let pulse = scroll.poll_confirmed(target, 75_000, u64::MAX, app).1;
        let context = InputContext { phone: true, phone_page: PhonePage::App, phone_wheel: pulse, ..Default::default() };
        let pad = map_input(&parse("").unwrap(), &[], 0, context).pad;
        assert_eq!((pad.buttons, pad.right_y), (DOWN, -1.0));
        assert_eq!(scroll.poll_confirmed(target, 145_000, u64::MAX, app).1, None);
        assert_eq!(scroll.poll_confirmed(target, 190_000, u64::MAX, app).1, None);
    }

    #[test]
    fn confirmed_phone_wheel_bounds_waiting_input_and_expires_individual_notches() {
        let target = ScrollTarget::Phone;
        let mut scroll = NativeScroll::default();
        scroll.queue_confirmed(target, WHEEL_DELTA * 12, 0);
        assert_eq!(scroll.wheel.queue.len(), PHONE_WAIT_NOTCHES);
        scroll.queue_confirmed(target, -WHEEL_DELTA, 400_000);
        assert_eq!(scroll.poll_confirmed(target, 550_000, u64::MAX, Some(PhonePage::Home)).1, Some(WHEEL_DOWN));
        assert!(scroll.wheel.queue.is_empty());
        scroll.phone_transition(true, false, 570_000);
        scroll.queue_confirmed(target, 60, 580_000);
        scroll.queue_confirmed(target, 60, 1_100_000);
        assert_eq!(scroll.poll_confirmed(target, 1_101_000, u64::MAX, Some(PhonePage::Home)).1, None);
    }

    #[test]
    fn phone_scroll_keeps_notches_and_pulse_direction_during_page_changes() {
        let bindings = parse("").unwrap();
        let mut scroll = NativeScroll::default();
        let mut phone = PhoneNavigation::default();
        scroll.queue_scroll(ScrollTarget::Phone, 120);
        scroll.queue_scroll(ScrollTarget::Phone, -120);
        let mut sample = |ms: u64, waiting, page| {
            phone.observe(true, 0, Some(page));
            let (_, wheel) = scroll.poll(ScrollTarget::Phone, ms * 1000, u64::MAX, waiting);
            let phone_page = phone.wheel_page(wheel);
            let pad = map_input(&bindings, &[], 0, InputContext {
                phone: true, phone_page, phone_wheel: wheel, ..Default::default()
            }).pad;
            (pad.buttons, pad.right_y)
        };
        assert_eq!(sample(1, true, PhonePage::App), (0, 0.0));
        assert_eq!(sample(10, false, PhonePage::Home), (LEFT, 0.0));
        assert_eq!(sample(24, true, PhonePage::App), (LEFT, 0.0));
        assert_eq!(sample(81, true, PhonePage::Home), (0, 0.0));
        assert_eq!(sample(130, true, PhonePage::Home), (0, 0.0));
        assert_eq!(sample(150, false, PhonePage::Home), (RIGHT, 0.0));
        assert_eq!(sample(220, false, PhonePage::Home), (0, 0.0));
        assert_eq!(sample(260, false, PhonePage::Home), (0, 0.0));
    }

    #[test]
    fn losing_focus_clears_running_and_pending_phone_wheel_pulses() {
        let mut scroll = NativeScroll::default();
        scroll.queue_scroll(ScrollTarget::Phone, 240);
        assert_eq!(scroll.poll(ScrollTarget::Phone, 10_000, u64::MAX, false).1, Some(WHEEL_UP));
        scroll.select(ScrollTarget::None);
        assert_eq!(scroll.poll(ScrollTarget::Phone, 12_000, u64::MAX, false), (PadState::default(), None));
        assert_eq!(scroll.poll(ScrollTarget::Phone, 150_000, u64::MAX, false), (PadState::default(), None));
    }

    #[test]
    fn continuous_motion_and_release() {
        let mut m = Mouse::default();
        let start = Instant::now();
        let dt = Duration::from_millis(8);
        m.update_look([1, 0], start, dt, 0.135);
        assert!(m.stick[0] > 0.24);
        for i in 1..12 {
            m.update_look([20, -20], start + dt * i, dt, 0.135);
        }
        assert!((m.stick[0] - m.stick[1]).abs() < 0.001);
        assert!((m.stick[0].hypot(m.stick[1]) - 1.0).abs() < 0.001);
        m.update_look([0, 0], start + dt * 12, dt, 0.135);
        assert!(m.stick[0] > 0.0);
        m.update_look([0, 0], start + dt * 17, dt, 0.135);
        assert_eq!(m.stick, [0.0; 2]);
    }

    #[test]
    fn shipped_profile_maps_triggers_and_vehicle() {
        let b = parse(include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bindings.ini"))).unwrap();
        assert_eq!(b.axes[1], [Chord(vec![1])]);
        assert_eq!(b.axes[0], [Chord(vec![2])]);
        assert!(b.buttons.contains(&(Chord(vec![b'F']), Y)));
        assert!(parse("RT=NotAKey").is_err());
    }

    /// A file that did not read at the start is read again once KEY BINDINGS wrote it, not
    /// only one that did; without a write it is not read again, and a write that no longer
    /// reads keeps the last bindings.
    #[test]
    fn bindings_are_read_again_after_a_write_even_after_a_file_that_did_not_read() {
        let mut state = (0, None);
        assert!(refresh(&mut state, 0, || parse("RT = LeftClick").ok()).is_none(), "a typo: off");
        assert!(refresh(&mut state, 0, || -> Option<Bindings> { panic!("read again with no write") }).is_none());
        // KEY BINDINGS set the line: read again, and in use at once
        let fixed = refresh(&mut state, 1, || parse("RT = Mouse1").ok()).expect("read again after the write");
        assert_eq!(fixed.axes[1], [Chord(vec![1])]);
        // a later write that does not read keeps them
        let kept = refresh(&mut state, 2, || parse("RT = LeftClick").ok()).expect("the last bindings kept");
        assert_eq!(kept.axes[1], [Chord(vec![1])]);
        assert!(refresh(&mut state, 2, || -> Option<Bindings> { panic!("read again with no write") }).is_some());
    }

    #[test]
    fn wheel_names_parse_and_bind() {
        let b = parse(
            "DpadUp = Up, WheelUp
DpadDown = wheeldown",
        )
        .unwrap();
        assert!(b.buttons.contains(&(Chord(vec![WHEEL_UP]), UP)));
        assert!(b.buttons.contains(&(Chord(vec![WHEEL_DOWN]), DOWN)));
        assert!(b.buttons.contains(&(Chord(vec![38]), UP)));
        // No real key is 0x0E or 0x0F.
        assert!(key("0x0E").is_some_and(|v| v == WHEEL_UP));
    }

    #[test]
    fn wheel_notch_is_one_pulse_then_gap() {
        let mut w = Wheel::default();
        w.scroll(120);
        assert_eq!(w.poll(1000), Some(WHEEL_UP));
        assert_eq!(w.poll(1069), Some(WHEEL_UP));
        assert_eq!(w.poll(1070), None);
        w.scroll(-240);
        // Two queued notches are two presses, with a gap between.
        assert_eq!(w.poll(1080), None);
        assert_eq!(w.poll(1110), Some(WHEEL_DOWN));
        assert_eq!(w.poll(1179), Some(WHEEL_DOWN));
        assert_eq!(w.poll(1180), None);
        assert_eq!(w.poll(1219), None);
        assert_eq!(w.poll(1220), Some(WHEEL_DOWN));
        assert_eq!(w.poll(1290), None);
        assert_eq!(w.poll(2000), None);
    }

    #[test]
    fn wheel_fractions_add_up_and_reversal_drops_them() {
        let mut w = Wheel::default();
        w.scroll(60);
        assert_eq!(w.poll(0), None);
        w.scroll(60);
        assert_eq!(w.poll(0), Some(WHEEL_UP));
        let mut w = Wheel::default();
        w.scroll(100);
        w.scroll(-100);
        assert_eq!(w.poll(0), None);
        let mut w = Wheel::default();
        w.scroll(120 * 100);
        assert_eq!(w.queue.len(), WHEEL_QUEUE_MAX);
    }
}
