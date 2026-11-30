//! A second way to see the save hotkey: Raw Input.
//!
//! RegisterHotKey stops firing while some games are in front (League of
//! Legends is one): a game that registers its keyboard with RIDEV_NOHOTKEYS
//! turns off every app's hotkeys while it has focus. Raw Input with
//! RIDEV_INPUTSINK still hands us each key press in the background. It only
//! reads the key stream Windows already makes, the same way Discord's
//! push-to-talk does: no hook, nothing loaded into the game.
//!
//! Both paths stay on. RegisterHotKey still keeps the key from reaching
//! other apps, and `trigger` drops the second of two presses that arrive
//! together.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Input::*;

use crate::user_settings::{self, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};

/// The hotkey's main key is down (so auto-repeat doesn't save again).
static KEY_DOWN: AtomicBool = AtomicBool::new(false);
/// GetTickCount64 of the last accepted press.
static LAST_PRESS: AtomicU64 = AtomicU64::new(0);

/// Two presses closer than this are the same press seen by both paths.
const SAME_PRESS_MS: u64 = 400;

/// Starts raw keyboard input to `hwnd`, in the background too.
pub fn register(hwnd: HWND) -> bool {
    let dev = RAWINPUTDEVICE {
        usUsagePage: 0x01, // generic desktop
        usUsage: 0x06,     // keyboard
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    match unsafe { RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32) } {
        Ok(()) => true,
        Err(e) => {
            log!("Raw keyboard input unavailable: {e}");
            false
        }
    }
}

/// Accepts one hotkey press from either path. False if it's the same press
/// the other path already reported.
pub fn trigger() -> bool {
    let now = unsafe { GetTickCount64() };
    let last = LAST_PRESS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < SAME_PRESS_MS {
        return false;
    }
    LAST_PRESS.store(now, Ordering::Relaxed);
    true
}

/// Handles WM_INPUT. True when it was a hotkey press (already passed
/// through `trigger`). The caller still passes WM_INPUT to DefWindowProc.
pub fn on_input(lp: LPARAM) -> bool {
    let mut raw = RAWINPUT::default();
    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
    let got = unsafe {
        GetRawInputData(
            HRAWINPUT(lp.0 as *mut _),
            RID_INPUT,
            Some(&mut raw as *mut RAWINPUT as *mut _),
            &mut size,
            std::mem::size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if got == u32::MAX || got == 0 || raw.header.dwType != RIM_TYPEKEYBOARD.0 {
        return false;
    }
    let kb = unsafe { raw.data.keyboard };
    let up = kb.Flags & 1 != 0; // RI_KEY_BREAK
    let vk = kb.VKey as u32;

    let hk = user_settings::current().hotkey;
    if vk != hk.vk {
        return false;
    }
    if up {
        KEY_DOWN.store(false, Ordering::Relaxed);
        return false;
    }
    if KEY_DOWN.swap(true, Ordering::Relaxed) {
        return false; // auto-repeat
    }
    held_mods() == hk.mods && trigger()
}

/// Modifier keys held right now, as MOD_* bits.
fn held_mods() -> u32 {
    let down = |vk: u16| unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0;
    let mut m = 0;
    if down(0x10) {
        m |= MOD_SHIFT;
    }
    if down(0x11) {
        m |= MOD_CONTROL;
    }
    if down(0x12) {
        m |= MOD_ALT;
    }
    if down(0x5B) || down(0x5C) {
        m |= MOD_WIN;
    }
    m
}
