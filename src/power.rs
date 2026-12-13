//! Pauses playback when the laptop lid closes, the screen goes off or Windows is about to sleep.
//!
//! The app only listens: a hidden window gets the power notices of Windows. It never asks
//! Windows to sleep, shut down or stay awake, and it changes no power setting.

use std::sync::atomic::{AtomicBool, Ordering};

/// "Pause when the lid closes or the screen goes off". On at first.
pub static PAUSE_ON_LID: AtomicBool = AtomicBool::new(true);

const WM_POWERBROADCAST: u32 = 0x0218;
const PBT_APMSUSPEND: usize = 0x0004;
const PBT_POWERSETTINGCHANGE: usize = 0x8013;

/// GUID_LIDSWITCH_STATE_CHANGE: data 0 = closed, 1 = open.
const LID: (u32, u16, u16, [u8; 8]) = (0xBA3E0F4D, 0xB817, 0x4094, [0xA2, 0xD1, 0xD5, 0x63, 0x79, 0xE6, 0xA0, 0xF3]);
/// GUID_CONSOLE_DISPLAY_STATE: data 0 = off, 1 = on, 2 = dimmed.
const DISPLAY: (u32, u16, u16, [u8; 8]) = (0x6FE69556, 0x704A, 0x47A0, [0x8F, 0x24, 0xC2, 0x8D, 0x93, 0x6F, 0xDA, 0x47]);

/// True for the notices that mean nobody is watching: lid closed, screen off, going to sleep.
/// `setting` is the changed power setting and its value, for PBT_POWERSETTINGCHANGE.
fn wants_pause(wparam: usize, setting: Option<((u32, u16, u16, [u8; 8]), u32)>) -> bool {
    match (wparam, setting) {
        (PBT_APMSUSPEND, _) => true,
        (PBT_POWERSETTINGCHANGE, Some((guid, value))) => (guid == LID || guid == DISPLAY) && value == 0,
        _ => false,
    }
}

/// Starts the thread. `act` gets "pause".
#[cfg(windows)]
pub fn start(act: impl Fn(&'static str) + Send + Sync + 'static) {
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, RegisterClassW, WNDCLASSW};
    use windows_sys::core::GUID;

    #[repr(C)]
    struct Setting {
        guid: GUID,
        len: u32,
        data: [u8; 4],
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterPowerSettingNotification(recipient: *mut c_void, setting: *const GUID, flags: u32) -> *mut c_void;
    }
    static ACT: OnceLock<Box<dyn Fn(&'static str) + Send + Sync>> = OnceLock::new();

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == WM_POWERBROADCAST {
            let setting = (wparam == PBT_POWERSETTINGCHANGE && lparam != 0).then(|| {
                let s = unsafe { &*(lparam as *const Setting) };
                let value = if s.len >= 4 { u32::from_le_bytes(s.data) } else { u32::MAX };
                ((s.guid.data1, s.guid.data2, s.guid.data3, s.guid.data4), value)
            });
            if wants_pause(wparam, setting) && PAUSE_ON_LID.load(Ordering::Relaxed) {
                if let Some(act) = ACT.get() {
                    act("pause");
                }
            }
            return 1;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    if ACT.set(Box::new(act)).is_err() {
        return;
    }
    let _ = std::thread::Builder::new().name("power".into()).spawn(move || unsafe {
        let class: Vec<u16> = "TqpPowerNotice\0".encode_utf16().collect();
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(proc);
        wc.lpszClassName = class.as_ptr();
        if RegisterClassW(&wc) == 0 {
            return;
        }
        // an ordinary window that is never shown: it has no taskbar entry and takes no input
        let hwnd = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
        if hwnd.is_null() {
            return;
        }
        for (data1, data2, data3, data4) in [LID, DISPLAY] {
            let guid = GUID { data1, data2, data3, data4 };
            // 0 = DEVICE_NOTIFY_WINDOW_HANDLE
            RegisterPowerSettingNotification(hwnd, &guid, 0);
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
    });
}

#[cfg(not(windows))]
pub fn start(_act: impl Fn(&'static str) + Send + Sync + 'static) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lid_screen_and_sleep_pause_only_when_going_away() {
        assert!(wants_pause(PBT_POWERSETTINGCHANGE, Some((LID, 0))));
        assert!(!wants_pause(PBT_POWERSETTINGCHANGE, Some((LID, 1))));
        assert!(wants_pause(PBT_POWERSETTINGCHANGE, Some((DISPLAY, 0))));
        assert!(!wants_pause(PBT_POWERSETTINGCHANGE, Some((DISPLAY, 1))));
        // dimmed is not off
        assert!(!wants_pause(PBT_POWERSETTINGCHANGE, Some((DISPLAY, 2))));
        assert!(wants_pause(PBT_APMSUSPEND, None));
        // resume notices (PBT_APMRESUMEAUTOMATIC = 0x12) and unknown settings do nothing
        assert!(!wants_pause(0x12, None));
        assert!(!wants_pause(PBT_POWERSETTINGCHANGE, Some(((1, 2, 3, [0; 8]), 0))));
        assert!(!wants_pause(PBT_POWERSETTINGCHANGE, None));
    }
}
