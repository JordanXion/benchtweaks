//! Hotkey input. A WH_KEYBOARD_LL hook (own thread + message loop) records every key-down
//! transition, including very short synthetic SendInput presses that per-frame
//! GetAsyncKeyState sampling misses (Evercold in-process test, 2026-12-07). Auto-repeat is
//! filtered (a key must go up before it counts again) and each key is debounced.
//! Fallback when the hook cannot be installed: GetAsyncKeyState polling that also uses the
//! "pressed since last call" bit.
//! A WH_MOUSE_LL hook (same thread) feeds freecam mouse look with relative deltas
//! (event position minus current cursor position), so the game's cursor warping/recentring
//! cannot fight it. While freecam is on and the game is focused, the hook swallows right
//! button, wheel and (during mouse look) mouse moves, so the game's own right-drag camera
//! never sees them.

use crate::blog;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, SetWindowsHookExW,
    KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};
use windows_sys::Win32::Foundation::POINT;

#[derive(Clone, Copy, Debug)]
pub struct KeyEvent {
    pub vk: u32,
    pub shift: bool,
    pub ctrl: bool,
    pub injected: bool,
}

/// Keys that trigger actions: F4..F11, 0..9 (with Ctrl), PageUp/PageDown/Home, +/- (FOV).
const KEYS: [u32; 7] = [0x21, 0x22, 0x24, 0xBB, 0xBD, 0x6B, 0x6D];
fn interesting(vk: u32) -> bool {
    (0x73..=0x7A).contains(&vk) || (0x30..=0x39).contains(&vk) || KEYS.contains(&vk)
}

const DEBOUNCE: Duration = Duration::from_millis(150);

static DOWN: Mutex<[bool; 256]> = Mutex::new([false; 256]);
static LAST: Mutex<[Option<Instant>; 256]> = Mutex::new([None; 256]);
static QUEUE: Mutex<VecDeque<KeyEvent>> = Mutex::new(VecDeque::new());
static HOOK_OK: AtomicBool = AtomicBool::new(false);

pub fn game_focused() -> bool {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
        pid == GetCurrentProcessId()
    }
}

fn async_down(vk: i32) -> bool {
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

fn push(vk: u32, shift: bool, ctrl: bool, injected: bool) {
    let now = Instant::now();
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = last[vk as usize & 0xFF] {
            if now - l < DEBOUNCE {
                return;
            }
        }
        last[vk as usize & 0xFF] = Some(now);
    }
    let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() < 64 {
        q.push_back(KeyEvent { vk, shift, ctrl, injected });
    }
}

unsafe extern "system" fn ll_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == 0 && lp != 0 {
        let kb = &*(lp as *const KBDLLHOOKSTRUCT);
        let vk = kb.vkCode & 0xFF;
        let msg = wp as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        // keep the lock short: the LL hook has a system timeout
        let (first, shift, ctrl) = {
            let mut d = DOWN.lock().unwrap_or_else(|e| e.into_inner());
            let first = is_down && !d[vk as usize];
            if is_down {
                d[vk as usize] = true;
            } else if is_up {
                d[vk as usize] = false;
            }
            let shift = d[0x10] || d[0xA0] || d[0xA1];
            let ctrl = d[0x11] || d[0xA2] || d[0xA3];
            (first, shift, ctrl)
        };
        if first && interesting(vk) && game_focused() {
            push(vk, shift || async_down(0x10), ctrl || async_down(0x11), kb.flags & LLKHF_INJECTED != 0);
        }
    }
    CallNextHookEx(0, code, wp, lp)
}

// ---- mouse (freecam) ----
static MOUSE_OK: AtomicBool = AtomicBool::new(false);
/// Set by research: freecam is on (hook may swallow right button / wheel).
pub static CAPTURE: AtomicBool = AtomicBool::new(false);
/// Set by research: mouse look currently active (hook swallows moves and accumulates deltas).
pub static LOOKING: AtomicBool = AtomicBool::new(false);
static DX: AtomicI32 = AtomicI32::new(0);
static DY: AtomicI32 = AtomicI32::new(0);
static WHEEL: AtomicI32 = AtomicI32::new(0);
static RMB: AtomicBool = AtomicBool::new(false);
static RMB_SWALLOWED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn ll_mouse(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == 0 && lp != 0 {
        let ms = &*(lp as *const MSLLHOOKSTRUCT);
        let msg = wp as u32;
        let capture = CAPTURE.load(Ordering::Relaxed) && game_focused();
        match msg {
            WM_RBUTTONDOWN => {
                RMB.store(true, Ordering::Relaxed);
                if capture {
                    RMB_SWALLOWED.store(true, Ordering::Relaxed);
                    return 1;
                }
            }
            WM_RBUTTONUP => {
                RMB.store(false, Ordering::Relaxed);
                if RMB_SWALLOWED.swap(false, Ordering::Relaxed) {
                    return 1;
                }
            }
            WM_MOUSEWHEEL if capture => {
                let notches = ((ms.mouseData >> 16) as u16 as i16) as i32;
                WHEEL.fetch_add(notches, Ordering::Relaxed);
                return 1;
            }
            WM_MOUSEMOVE if capture && LOOKING.load(Ordering::Relaxed) => {
                // relative motion = where the cursor would go - where it is now
                let mut cur = POINT { x: 0, y: 0 };
                if GetCursorPos(&mut cur) != 0 {
                    DX.fetch_add(ms.pt.x - cur.x, Ordering::Relaxed);
                    DY.fetch_add(ms.pt.y - cur.y, Ordering::Relaxed);
                }
                return 1; // cursor stays put; the game sees no motion
            }
            _ => {}
        }
    }
    CallNextHookEx(0, code, wp, lp)
}

/// Accumulated mouse-look delta since the last call (pixels/mickeys).
pub fn take_mouse_delta() -> (i32, i32) {
    (DX.swap(0, Ordering::Relaxed), DY.swap(0, Ordering::Relaxed))
}
/// Accumulated wheel delta since the last call, in 1/120 notch units.
pub fn take_wheel() -> i32 {
    WHEEL.swap(0, Ordering::Relaxed)
}
pub fn mouse_hook_ok() -> bool {
    MOUSE_OK.load(Ordering::Relaxed)
}
/// Right mouse button state (tracked by the hook; falls back to GetAsyncKeyState).
pub fn rmb_down() -> bool {
    if MOUSE_OK.load(Ordering::Relaxed) {
        RMB.load(Ordering::Relaxed)
    } else {
        async_down(0x02)
    }
}

/// Start the hook thread (keyboard and/or mouse). Returns immediately.
pub fn start(keyboard: bool, mouse: bool) {
    std::thread::spawn(move || unsafe {
        let hmod = GetModuleHandleW(std::ptr::null());
        if keyboard {
            if SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_proc), hmod, 0) == 0 {
                blog!("input: keyboard hook failed, falling back to GetAsyncKeyState polling");
            } else {
                HOOK_OK.store(true, Ordering::Relaxed);
                blog!("input: low-level keyboard hook active");
            }
        }
        if mouse {
            if SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse), hmod, 0) == 0 {
                blog!("input: mouse hook failed; freecam mouse look uses cursor polling");
            } else {
                MOUSE_OK.store(true, Ordering::Relaxed);
                blog!("input: low-level mouse hook active");
            }
        }
        if !HOOK_OK.load(Ordering::Relaxed) && !MOUSE_OK.load(Ordering::Relaxed) {
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {}
        HOOK_OK.store(false, Ordering::Relaxed);
        MOUSE_OK.store(false, Ordering::Relaxed);
        blog!("input: hook thread ended");
    });
}

/// Polling fallback, call every few ms from the hotkey thread (no-op while the hook works).
pub fn poll_fallback() {
    if HOOK_OK.load(Ordering::Relaxed) || !game_focused() {
        return;
    }
    static PREV: Mutex<[bool; 256]> = Mutex::new([false; 256]);
    let mut prev = PREV.lock().unwrap_or_else(|e| e.into_inner());
    for vk in (0x73..=0x7Au32).chain(0x30..=0x39).chain(KEYS) {
        let s = unsafe { GetAsyncKeyState(vk as i32) } as u16;
        let down = s & 0x8000 != 0;
        // bit 0: pressed since the previous GetAsyncKeyState call (catches short presses)
        let pressed = (down && !prev[vk as usize]) || (!down && s & 1 != 0);
        prev[vk as usize] = down;
        if pressed {
            push(vk, async_down(0x10), async_down(0x11), false);
        }
    }
}

/// True held state for continuous controls (freecam move/look), sampled every frame.
/// Held set from the keyboard hook (set on the first key-down, auto-repeats ignored, cleared on
/// key-up and on focus loss), OR'ed with the GetAsyncKeyState high bit as a fallback.
/// Never driven by key-down events, so Windows auto-repeat timing does not matter.
pub fn held(vk: u32) -> bool {
    let vk = vk & 0xFF;
    if HOOK_OK.load(Ordering::Relaxed) {
        let d = DOWN.lock().unwrap_or_else(|e| e.into_inner());
        let h = match vk {
            0x10 => d[0x10] || d[0xA0] || d[0xA1],
            0x11 => d[0x11] || d[0xA2] || d[0xA3],
            _ => d[vk as usize],
        };
        if h {
            return true;
        }
    }
    async_down(vk as i32)
}

/// Call once per frame with the focus state; clears the held set when focus is lost, so a key
/// released while another window had focus cannot stay "held".
pub fn focus_tick(focused: bool) {
    static WAS: AtomicBool = AtomicBool::new(true);
    if WAS.swap(focused, Ordering::Relaxed) && !focused {
        *DOWN.lock().unwrap_or_else(|e| e.into_inner()) = [false; 256];
    }
}

pub fn take_events() -> Vec<KeyEvent> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect()
}

pub fn key_name(vk: u32) -> String {
    match vk {
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x30..=0x39 => format!("{}", vk - 0x30),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x24 => "Home".into(),
        0xBB | 0x6B => "+".into(),
        0xBD | 0x6D => "-".into(),
        _ => format!("vk{vk:#x}"),
    }
}
