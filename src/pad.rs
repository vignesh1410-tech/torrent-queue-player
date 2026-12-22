//! Media keys (play/pause, next, previous, stop) and a game controller (XInput).
//! One thread reads their state every 20 ms and names what was pressed. Nothing is installed:
//! no keyboard hook and no hotkey is registered. While another program is in front, the keys
//! and the controller are left alone, except media keys when the user switched that on.

use std::sync::atomic::{AtomicBool, Ordering};

/// "Media keys work while another program is in front" (Options, Keyboard shortcuts). Off at first.
pub static GLOBAL_MEDIA: AtomicBool = AtomicBool::new(false);
/// "Use a game controller". On at first.
pub static CONTROLLER: AtomicBool = AtomicBool::new(true);

/// When each media key (next, previous, stop, play/pause) was last pressed, in ms after `epoch`
/// plus one (0 = never). Kept whether or not the press acted, so that the Windows media panel can
/// tell a keyboard press from a press in the panel (smtc.rs).
static PRESSED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];
const MEDIA_VK: [i32; 4] = [0xB0, 0xB1, 0xB2, 0xB3];

fn epoch() -> std::time::Instant {
    static E: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *E.get_or_init(std::time::Instant::now)
}

fn note_press(vk: i32) {
    if let Some(i) = MEDIA_VK.iter().position(|k| *k == vk) {
        PRESSED[i].store(epoch().elapsed().as_millis() as u64 + 1, Ordering::Relaxed);
    }
}

/// True when the media key `vk` was pressed within `within` of now.
pub fn pressed_within(vk: i32, within: std::time::Duration) -> bool {
    let Some(i) = MEDIA_VK.iter().position(|k| *k == vk) else { return false };
    let at = PRESSED[i].load(Ordering::Relaxed);
    at != 0 && (epoch().elapsed().as_millis() as u64 + 1).saturating_sub(at) <= within.as_millis() as u64
}

pub const A: u16 = 0x1000;
pub const LEFT_BUMPER: u16 = 0x0100;
pub const RIGHT_BUMPER: u16 = 0x0200;
pub const DPAD_UP: u16 = 0x0001;
pub const DPAD_DOWN: u16 = 0x0002;
pub const DPAD_LEFT: u16 = 0x0004;
pub const DPAD_RIGHT: u16 = 0x0008;
const TRIGGER_ON: u8 = 60;
const STICK_ON: i16 = 16000;

/// What the controller shows at one moment.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PadInput {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub stick_x: i16,
}

/// Turns controller states into actions: A, the bumpers act once per press; seeking (triggers,
/// stick, D-pad left and right) and volume (D-pad up and down) repeat while held.
#[derive(Default)]
pub struct Pad {
    last: u16,
    /// When seek and volume fire next (ms), 0 = not held.
    seek_at: u64,
    vol_at: u64,
}

impl Pad {
    pub fn step(&mut self, i: PadInput, now_ms: u64) -> Vec<&'static str> {
        let mut out = Vec::new();
        let pressed = i.buttons & !self.last;
        self.last = i.buttons;
        for (bit, name) in [(A, "play-pause"), (LEFT_BUMPER, "prev"), (RIGHT_BUMPER, "next")] {
            if pressed & bit != 0 {
                out.push(name);
            }
        }
        let back = i.left_trigger > TRIGGER_ON || i.stick_x < -STICK_ON || i.buttons & DPAD_LEFT != 0;
        let fwd = i.right_trigger > TRIGGER_ON || i.stick_x > STICK_ON || i.buttons & DPAD_RIGHT != 0;
        let mut held = |on: Option<&'static str>, at: &mut u64, every: u64| match on {
            None => *at = 0,
            Some(name) if *at == 0 || now_ms >= *at => {
                // the first repeat waits longer than the ones after it
                *at = now_ms + if *at == 0 { every * 2 } else { every };
                out.push(name);
            }
            Some(_) => {}
        };
        held(if back == fwd { None } else if back { Some("seek-back") } else { Some("seek-forward") }, &mut self.seek_at, 250);
        let (up, down) = (i.buttons & DPAD_UP != 0, i.buttons & DPAD_DOWN != 0);
        held(if up == down { None } else if up { Some("volume-up") } else { Some("volume-down") }, &mut self.vol_at, 150);
        out
    }
}

/// Starts the thread. `act` gets "play-pause", "next", "prev", "stop", "seek-back",
/// "seek-forward", "volume-up" or "volume-down".
#[cfg(windows)]
pub fn start(act: impl Fn(&'static str) + Send + 'static) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows_sys::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    // VK_MEDIA_NEXT_TRACK, VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP, VK_MEDIA_PLAY_PAUSE
    const MEDIA: [(i32, &str); 4] = [(0xB0, "next"), (0xB1, "prev"), (0xB2, "stop"), (0xB3, "play-pause")];
    let _ = std::thread::Builder::new().name("pad".into()).spawn(move || {
        let started = std::time::Instant::now();
        let mut down = [false; 4];
        let mut pads: [Pad; 4] = Default::default();
        let mut connected = [false; 4];
        let mut tick = 0u64;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(20));
            tick += 1;
            let in_front = unsafe {
                let mut pid = 0u32;
                GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
                pid == std::process::id()
            };
            for (i, (vk, name)) in MEDIA.iter().enumerate() {
                let now = unsafe { GetAsyncKeyState(*vk) } as u16 & 0x8000 != 0;
                if now && !down[i] {
                    note_press(*vk);
                    if in_front || GLOBAL_MEDIA.load(Ordering::Relaxed) {
                        act(name);
                    }
                }
                down[i] = now;
            }
            if !CONTROLLER.load(Ordering::Relaxed) {
                continue;
            }
            for slot in 0..4 {
                // an empty slot is slow to ask: look for a new controller once in 2 s
                if !connected[slot] && tick % 100 != slot as u64 {
                    continue;
                }
                let mut st: XINPUT_STATE = unsafe { std::mem::zeroed() };
                connected[slot] = unsafe { XInputGetState(slot as u32, &mut st) } == 0;
                if !connected[slot] {
                    pads[slot] = Pad::default();
                    continue;
                }
                let g = st.Gamepad;
                let input = PadInput { buttons: g.wButtons, left_trigger: g.bLeftTrigger, right_trigger: g.bRightTrigger, stick_x: g.sThumbLX };
                // state is followed in the background too, so a button held while switching back does nothing
                let names = pads[slot].step(input, started.elapsed().as_millis() as u64);
                if in_front {
                    names.into_iter().for_each(&act);
                }
            }
        }
    });
}

#[cfg(not(windows))]
pub fn start(_act: impl Fn(&'static str) + Send + 'static) {}

#[cfg(test)]
mod tests {
    #[test]
    fn a_key_press_is_remembered_for_a_while() {
        use std::time::Duration;
        assert!(!super::pressed_within(0xB0, Duration::from_millis(700)));
        super::note_press(0xB0);
        assert!(super::pressed_within(0xB0, Duration::from_millis(700)));
        assert!(!super::pressed_within(0xB1, Duration::from_millis(700)));
        assert!(!super::pressed_within(0x41, Duration::from_millis(700)));
    }

    use super::*;

    #[test]
    fn controller_presses_and_repeats() {
        let mut p = Pad::default();
        let b = |buttons: u16| PadInput { buttons, ..Default::default() };
        assert_eq!(p.step(b(A), 0), ["play-pause"]);
        assert!(p.step(b(A), 20).is_empty()); // held: once
        assert!(p.step(b(0), 40).is_empty());
        assert_eq!(p.step(b(A | RIGHT_BUMPER), 60), ["play-pause", "next"]);
        assert_eq!(p.step(b(LEFT_BUMPER), 80), ["prev"]);
        // a trigger seeks at once, again after 500 ms, then every 250 ms
        let mut p = Pad::default();
        let rt = PadInput { right_trigger: 200, ..Default::default() };
        assert_eq!(p.step(rt, 1000), ["seek-forward"]);
        assert!(p.step(rt, 1400).is_empty());
        assert_eq!(p.step(rt, 1500), ["seek-forward"]);
        assert!(p.step(rt, 1700).is_empty());
        assert_eq!(p.step(rt, 1750), ["seek-forward"]);
        assert!(p.step(PadInput::default(), 1760).is_empty());
        assert_eq!(p.step(PadInput { stick_x: -20000, ..Default::default() }, 1780), ["seek-back"]);
        // both directions at once, a light trigger and a resting stick do nothing
        let mut p = Pad::default();
        assert!(p.step(PadInput { left_trigger: 255, right_trigger: 255, ..Default::default() }, 5000).is_empty());
        assert!(p.step(PadInput { left_trigger: 30, stick_x: 9000, ..Default::default() }, 5020).is_empty());
        assert_eq!(p.step(b(DPAD_UP), 5040), ["volume-up"]);
        assert!(p.step(b(0), 5050).is_empty());
        assert_eq!(p.step(b(DPAD_DOWN | DPAD_LEFT), 5060), ["seek-back", "volume-down"]);
    }
}
