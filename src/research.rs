//! EXPERIMENTAL / UNTESTED on the Evercold benchmark.
//! Pause / slow-motion, freecam, window-title info, hotkeys.
//! Offsets come from FFXIVClientStructs (retail 7.x) and may have shifted in the
//! benchmark build; every one is overridable via `[offsets]` in benchtweaks.toml.
//! All memory reads that do not come straight from a game callback go through
//! ReadProcessMemory, so a wrong offset yields "n/a" instead of a crash.

use crate::{blog, log, sig, Config};
use retour::static_detour;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, POINT};
use windows_sys::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetCursorPos, GetWindowThreadProcessId, IsWindowVisible, SetWindowTextW,
};

// ---------------------------------------------------------------------------
// offsets
// ---------------------------------------------------------------------------

static OFFSETS: OnceLock<HashMap<String, usize>> = OnceLock::new();

fn off(name: &str, default: usize) -> usize {
    OFFSETS.get().and_then(|m| m.get(name).copied()).unwrap_or(default)
}

// Framework (CS Framework.cs)
fn fw_real_dt() -> usize { off("Framework.RealFrameDeltaTime", 0x16C4) }
fn fw_dt_factor() -> usize { off("Framework.FrameDeltaFactor", 0x16CC) }
fn fw_pause_ticks() -> usize { off("Framework.PauseFrameTicksCounter", 0x17D0) }
// Graphics::Scene::CameraManager / Camera (CS)
fn cm_index() -> usize { off("SceneCameraManager.CameraIndex", 0x50) }
fn cm_cameras() -> usize { off("SceneCameraManager.Cameras", 0x58) }
fn cam_view() -> usize { off("SceneCamera.ViewMatrix", 0xA0) }
fn cam_render() -> usize { off("SceneCamera.RenderCamera", 0xE0) }
fn rcam_view() -> usize { off("RenderCamera.ViewMatrix", 0x10) }
// Scheduler (CS ScheduleManagement.cs / CutSceneController.cs)
fn sm_cutscene() -> usize { off("ScheduleManagement.CutSceneController", 0x38) }
fn csc_id() -> usize { off("CutSceneController.CutsceneId", 0x1E8) }

// ---------------------------------------------------------------------------
// safe memory access
// ---------------------------------------------------------------------------

fn read<T: Copy + Default>(addr: usize) -> Option<T> {
    if addr < 0x10000 {
        return None;
    }
    let mut v = T::default();
    let mut n = 0usize;
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            addr as *const _,
            &mut v as *mut T as *mut _,
            std::mem::size_of::<T>(),
            &mut n,
        )
    };
    (ok != 0 && n == std::mem::size_of::<T>()).then_some(v)
}

fn write<T: Copy>(addr: usize, v: T) -> bool {
    if addr < 0x10000 {
        return false;
    }
    let mut n = 0usize;
    unsafe {
        WriteProcessMemory(
            GetCurrentProcess(),
            addr as *const _,
            &v as *const T as *const _,
            std::mem::size_of::<T>(),
            &mut n,
        ) != 0
    }
}

// ---------------------------------------------------------------------------
// statics resolved from signatures
// ---------------------------------------------------------------------------

static FRAMEWORK_PP: AtomicUsize = AtomicUsize::new(0); // address of Framework* variable
static CAMMGR_PP: AtomicUsize = AtomicUsize::new(0); // address of Scene::CameraManager* variable
static SCHED_PP: AtomicUsize = AtomicUsize::new(0); // address of ScheduleManagement* variable

fn framework() -> Option<usize> {
    read::<usize>(FRAMEWORK_PP.load(Ordering::Relaxed)).filter(|&p| p != 0)
}


fn cutscene_id() -> Option<u32> {
    let sm = read::<usize>(SCHED_PP.load(Ordering::Relaxed)).filter(|&p| p != 0)?;
    let csc = read::<usize>(sm + sm_cutscene()).filter(|&p| p != 0)?;
    read::<u32>(csc + csc_id())
}

// ---------------------------------------------------------------------------
// pause / slow motion
// ---------------------------------------------------------------------------

const SPEEDS: [f32; 5] = [1.0, 0.5, 0.25, 0.1, 0.02];
static SPEED_IDX: AtomicUsize = AtomicUsize::new(0);
static PAUSED: AtomicBool = AtomicBool::new(false);
static CUSTOM_SPEED: AtomicU32 = AtomicU32::new(0); // f32 bits, 0 = use SPEEDS[SPEED_IDX]
static FFWD: AtomicU32 = AtomicU32::new(0); // f32 bits, 0 = off; scene skip fast-forward

fn current_speed() -> f32 {
    match CUSTOM_SPEED.load(Ordering::Relaxed) {
        0 => SPEEDS[SPEED_IDX.load(Ordering::Relaxed)],
        b => f32::from_bits(b),
    }
}

fn ffwd() -> f32 {
    f32::from_bits(FFWD.load(Ordering::Relaxed))
}

/// Current playback time scale (0 while paused; fast-forward overrides pause/speed).
pub fn time_scale() -> f32 {
    let f = ffwd();
    if f > 0.0 {
        f
    } else if PAUSED.load(Ordering::Relaxed) {
        0.0
    } else {
        current_speed()
    }
}

/// Scene-skip fast-forward (0 = off). Applied by the research thread within ~15 ms.
pub fn set_ffwd(x: f32) {
    if FFWD.swap(x.max(0.0).to_bits(), Ordering::Relaxed) != x.max(0.0).to_bits() {
        blog!("fast-forward -> {x}");
    }
}

/// Pause / unpause (same as F5). Takes effect on the next hotkey-thread tick (needs hotkeys = true).
pub fn set_paused(p: bool) {
    if PAUSED.swap(p, Ordering::Relaxed) != p {
        blog!("pause -> {p}");
    }
}
static ORIG_FACTOR: Mutex<Option<f32>> = Mutex::new(None);

fn framework_sane(fw: usize) -> bool {
    match read::<f32>(fw + fw_real_dt()) {
        Some(dt) if dt > 0.0 && dt < 1.0 => true,
        v => {
            blog!("pause: Framework sanity check failed (RealFrameDeltaTime={v:?}); fix [offsets]");
            false
        }
    }
}

/// Called periodically from the hotkey thread; (re)applies the desired time factor.
fn apply_time(method_ticks: bool) {
    let Some(fw) = framework() else { return };
    let ff = ffwd();
    let paused = PAUSED.load(Ordering::Relaxed) && ff <= 0.0;
    let speed = if ff > 0.0 { ff } else { current_speed() };
    let mut orig = ORIG_FACTOR.lock().unwrap_or_else(|e| e.into_inner());
    let active = paused || speed != 1.0;
    if !active {
        if let Some(o) = orig.take() {
            write(fw + fw_dt_factor(), o);
            if method_ticks {
                write(fw + fw_pause_ticks(), 0i32);
            }
        }
        return;
    }
    if orig.is_none() {
        if !framework_sane(fw) {
            PAUSED.store(false, Ordering::Relaxed);
            SPEED_IDX.store(0, Ordering::Relaxed);
            return;
        }
        *orig = read::<f32>(fw + fw_dt_factor());
    }
    if paused && method_ticks {
        write(fw + fw_pause_ticks(), 1_000_000i32);
    } else {
        // 0 means "factor disabled" in the engine, so use a tiny value for pause
        write(fw + fw_dt_factor(), if paused { 1e-6f32 } else { speed });
    }
}

// ---------------------------------------------------------------------------
// freecam (hook on Scene::Camera view-matrix calc, technique from Ktisis WorkCamera)
// ---------------------------------------------------------------------------

static_detour! {
    static CalcViewMatrix: unsafe extern "system" fn(usize) -> usize;
}
type CalcViewFn = unsafe extern "system" fn(usize) -> usize;
type LoadMatrixFn = unsafe extern "system" fn(usize, *const [f32; 16]) -> usize;
static LOAD_MATRIX: OnceLock<LoadMatrixFn> = OnceLock::new();

static FREECAM_ON: AtomicBool = AtomicBool::new(false);
static FREECAM_ALLOWED: AtomicBool = AtomicBool::new(false);

#[derive(Default, Clone, Copy)]
struct FreeCam {
    init: bool,
    pos: [f32; 3],
    yaw: f32,
    pitch: f32,
    last: Option<Instant>,
    cursor: Option<(i32, i32)>,
    vel: [f32; 3],
}
static FREECAM: Mutex<FreeCam> = Mutex::new(FreeCam {
    init: false,
    pos: [0.0; 3],
    yaw: 0.0,
    pitch: 0.0,
    last: None,
    cursor: None,
    vel: [0.0; 3],
});

// freecam field of view (vertical, degrees) and base speed (world units / s)
static FOV_DEG: AtomicU32 = AtomicU32::new(0);
static FOV_DEFAULT: AtomicU32 = AtomicU32::new(0);
static FC_SPEED: AtomicU32 = AtomicU32::new(0);
// render camera FoV before our override, restored once when freecam turns off
static FOV_RESTORE: Mutex<Option<(usize, f32)>> = Mutex::new(None);
fn rcam_fov() -> usize { off("RenderCamera.FoV", 0x1E8) }

fn fov_deg() -> f32 {
    f32::from_bits(FOV_DEG.load(Ordering::Relaxed))
}
fn set_fov(d: f32) -> f32 {
    let d = d.clamp(5.0, 150.0);
    FOV_DEG.store(d.to_bits(), Ordering::Relaxed);
    d
}

// mouse look: 0 off, 1 hold right mouse button, 2 toggle (F4)
static MOUSE_MODE: AtomicUsize = AtomicUsize::new(1);
static MOUSE_TOGGLED: AtomicBool = AtomicBool::new(false);
static MOUSE_SENS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static MOUSE_INVERT: AtomicBool = AtomicBool::new(false);

fn mouse_look_active() -> bool {
    match MOUSE_MODE.load(Ordering::Relaxed) {
        1 => crate::input::rmb_down(),
        2 => MOUSE_TOGGLED.load(Ordering::Relaxed),
        _ => false,
    }
}
static LAST_CAM_POS: Mutex<Option<[f32; 3]>> = Mutex::new(None);


use crate::input::game_focused;

/// Held state for continuous freecam controls (see input::held).
fn held(vk: u32) -> bool {
    crate::input::held(vk)
}

/// Move the freecam in camera space (right, up, forward), world units.
fn freecam_move(r: f32, u: f32, f: f32) -> Result<String, String> {
    if !FREECAM_ON.load(Ordering::Relaxed) {
        return Err("freecam is off".into());
    }
    let mut fc = FREECAM.lock().unwrap_or_else(|e| e.into_inner());
    if !fc.init {
        return Err("freecam not initialised yet (no frame rendered)".into());
    }
    // same convention as the keys: forward = -f, right = +s
    let fwd = [fc.yaw.sin() * fc.pitch.cos(), fc.pitch.sin(), fc.yaw.cos() * fc.pitch.cos()];
    let right = [fc.yaw.cos(), 0.0, -fc.yaw.sin()];
    for i in 0..3 {
        fc.pos[i] += right[i] * r - fwd[i] * f;
    }
    fc.pos[1] += u;
    Ok(format!("pos {:.2},{:.2},{:.2}", fc.pos[0], fc.pos[1], fc.pos[2]))
}

/// Turn the freecam: +yaw = turn right, +pitch = look up (degrees).
fn freecam_look(yaw_deg: f32, pitch_deg: f32) -> Result<String, String> {
    if !FREECAM_ON.load(Ordering::Relaxed) {
        return Err("freecam is off".into());
    }
    let mut fc = FREECAM.lock().unwrap_or_else(|e| e.into_inner());
    if !fc.init {
        return Err("freecam not initialised yet (no frame rendered)".into());
    }
    fc.yaw -= yaw_deg.to_radians();
    fc.pitch = (fc.pitch - pitch_deg.to_radians()).clamp(-1.55, 1.55);
    Ok(format!("yaw {:.1} pitch {:.1} (internal deg)", fc.yaw.to_degrees(), fc.pitch.to_degrees()))
}

fn freecam_set_pos(p: [f32; 3]) -> Result<String, String> {
    if !FREECAM_ON.load(Ordering::Relaxed) {
        return Err("freecam is off".into());
    }
    let mut fc = FREECAM.lock().unwrap_or_else(|e| e.into_inner());
    if !fc.init {
        return Err("freecam not initialised yet (no frame rendered)".into());
    }
    fc.pos = p;
    Ok(format!("pos {:.2},{:.2},{:.2}", p[0], p[1], p[2]))
}

/// Camera position from a row-major view matrix built like Ktisis' CalculateViewMatrix.
fn view_to_pos_dir(m: &[f32; 16]) -> ([f32; 3], [f32; 3]) {
    let s = [m[0], m[4], m[8]];
    let u = [m[1], m[5], m[9]];
    let f = [m[2], m[6], m[10]];
    let p = [m[12], m[13], m[14]];
    let pos = [
        -(p[0] * s[0] + p[1] * u[0] + p[2] * f[0]),
        -(p[0] * s[1] + p[1] * u[1] + p[2] * f[1]),
        -(p[0] * s[2] + p[1] * u[2] + p[2] * f[2]),
    ];
    (pos, f)
}

fn build_view(pos: [f32; 3], yaw: f32, pitch: f32) -> [f32; 16] {
    let f = [yaw.sin() * pitch.cos(), pitch.sin(), yaw.cos() * pitch.cos()];
    let up = [0.0f32, 1.0, 0.0];
    let cross = |a: [f32; 3], b: [f32; 3]| [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
    let norm = |a: [f32; 3]| {
        let l = (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt().max(1e-6);
        [a[0] / l, a[1] / l, a[2] / l]
    };
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let s = norm(cross(up, f));
    let u = cross(f, s);
    [
        s[0], u[0], f[0], 0.0, //
        s[1], u[1], f[1], 0.0, //
        s[2], u[2], f[2], 0.0, //
        -dot(pos, s), -dot(pos, u), -dot(pos, f), 1.0,
    ]
}

/// Active scene camera read directly from the game (called on the game thread, no syscalls).
/// Cutscenes switch cameras on every cut, so this must be exact per frame.
unsafe fn scene_camera_direct() -> usize {
    let pp = CAMMGR_PP.load(Ordering::Relaxed);
    if pp == 0 {
        return 0;
    }
    let mgr = std::ptr::read_unaligned(pp as *const usize);
    if mgr == 0 {
        return 0;
    }
    let idx = std::ptr::read_unaligned((mgr + cm_index()) as *const i32);
    if !(0..14).contains(&idx) {
        return 0;
    }
    std::ptr::read_unaligned((mgr + cm_cameras() + idx as usize * 8) as *const usize)
}

fn calc_view_matrix_detour(cam: usize) -> usize {
    let r = unsafe { CalcViewMatrix.call(cam) };
    if cam == 0 || unsafe { scene_camera_direct() } != cam {
        return r;
    }
    let vm = (cam + cam_view()) as *mut [f32; 16];
    let cur = unsafe { std::ptr::read_unaligned(vm) };
    let on = FREECAM_ON.load(Ordering::Relaxed);
    crate::input::CAPTURE.store(on, Ordering::Relaxed);

    if !on {
        crate::input::LOOKING.store(false, Ordering::Relaxed);
        let (pos, _) = view_to_pos_dir(&cur);
        *LAST_CAM_POS.lock().unwrap_or_else(|e| e.into_inner()) = Some(pos);
        FREECAM.lock().unwrap_or_else(|e| e.into_inner()).init = false;
        // put the game's FoV back once (only if it still holds our value)
        if let Some((rc, orig)) = FOV_RESTORE.lock().unwrap_or_else(|e| e.into_inner()).take() {
            unsafe {
                let p = (rc + rcam_fov()) as *mut f32;
                if rc != 0 && (std::ptr::read_unaligned(p) - fov_deg().to_radians()).abs() < 1e-4 {
                    std::ptr::write_unaligned(p, orig);
                    std::ptr::write_unaligned(p.add(1), orig);
                }
            }
        }
        return r;
    }
    let mut fc = FREECAM.lock().unwrap_or_else(|e| e.into_inner());
    if !fc.init {
        let (p, f) = view_to_pos_dir(&cur);
        fc.pos = p;
        fc.yaw = f[0].atan2(f[2]);
        fc.pitch = f[1].clamp(-1.0, 1.0).asin();
        fc.vel = [0.0; 3];
        fc.init = true;
        fc.last = Some(Instant::now());
        crate::input::take_mouse_delta();
        crate::input::take_wheel();
    }
    // real (wall-clock) frame time: independent of pause / slow motion / fast-forward
    let now = Instant::now();
    let dt = fc.last.map(|l| (now - l).as_secs_f32()).unwrap_or(0.0).min(0.1);
    fc.last = Some(now);
    let focused = game_focused();
    crate::input::focus_tick(focused);
    let looking = focused && mouse_look_active();
    crate::input::LOOKING.store(looking, Ordering::Relaxed);
    // wheel: FOV, 2 degrees per notch (wheel up = zoom in)
    let wheel = crate::input::take_wheel();
    if wheel != 0 {
        set_fov(fov_deg() - wheel as f32 / 120.0 * 2.0);
    }
    let mut want = [0.0f32; 3];
    if focused {
        let rot = 1.6 * dt;
        // camera looks along -f (f = back vector, same convention as Ktisis WorkCamera)
        if held(0x25) { fc.yaw += rot; } // left arrow: turn left
        if held(0x27) { fc.yaw -= rot; } // right arrow: turn right
        if held(0x26) { fc.pitch = (fc.pitch - rot).max(-1.55); } // up arrow: look up
        if held(0x28) { fc.pitch = (fc.pitch + rot).min(1.55); } // down arrow: look down
        if looking {
            let sens = f32::from_bits(MOUSE_SENS.load(Ordering::Relaxed));
            let inv = if MOUSE_INVERT.load(Ordering::Relaxed) { -1.0 } else { 1.0 };
            let (dx, dy) = if crate::input::mouse_hook_ok() {
                crate::input::take_mouse_delta()
            } else {
                // fallback: cursor polling (unreliable if the game warps the cursor)
                let mut p = POINT { x: 0, y: 0 };
                let mut d = (0, 0);
                if unsafe { GetCursorPos(&mut p) } != 0 {
                    if let Some((lx, ly)) = fc.cursor {
                        d = (p.x - lx, p.y - ly);
                    }
                    fc.cursor = Some((p.x, p.y));
                }
                d
            };
            // Ktisis: Rotation.X -= dx; Rotation.Y += dy (mouse down = look down)
            fc.yaw -= dx as f32 * sens;
            fc.pitch = (fc.pitch + dy as f32 * sens * inv).clamp(-1.55, 1.55);
        } else {
            fc.cursor = None;
            crate::input::take_mouse_delta();
        }
        // movement: held state sampled every frame (smooth), speed in world units per second
        let fwd = [fc.yaw.sin() * fc.pitch.cos(), fc.pitch.sin(), fc.yaw.cos() * fc.pitch.cos()];
        let right = [fc.yaw.cos(), 0.0, -fc.yaw.sin()];
        let mut add = |d: [f32; 3], k: f32| {
            for i in 0..3 {
                want[i] += d[i] * k;
            }
        };
        if held(0x57) { add(fwd, -1.0); } // W forward (= -f)
        if held(0x53) { add(fwd, 1.0); } // S back
        if held(0x44) { add(right, 1.0); } // D right (= +s)
        if held(0x41) { add(right, -1.0); } // A left
        if held(0x45) { add([0.0, 1.0, 0.0], 1.0); } // E up
        if held(0x51) { add([0.0, 1.0, 0.0], -1.0); } // Q down
        let len = (want[0] * want[0] + want[1] * want[1] + want[2] * want[2]).sqrt();
        if len > 1e-6 {
            let mult = if held(0x10) { 5.0 } else if held(0x11) { 0.2 } else { 1.0 };
            let sp = f32::from_bits(FC_SPEED.load(Ordering::Relaxed)) * mult / len;
            for w in want.iter_mut() {
                *w *= sp;
            }
        }
    }
    // smooth acceleration / braking (time constant ~0.08 s), frame-rate independent
    let k = 1.0 - (-dt / 0.08).exp();
    for i in 0..3 {
        fc.vel[i] += (want[i] - fc.vel[i]) * k;
        fc.pos[i] += fc.vel[i] * dt;
    }
    let m = build_view(fc.pos, fc.yaw, fc.pitch);
    // title / F8 show the rendered (freecam) position while freecam is on
    *LAST_CAM_POS.lock().unwrap_or_else(|e| e.into_inner()) = Some(fc.pos);
    drop(fc);
    unsafe {
        std::ptr::write_unaligned(vm, m);
        let rc = std::ptr::read_unaligned((cam + cam_render()) as *const usize);
        if rc != 0 {
            // FoV: RenderCamera.LoadMatrix rebuilds the projection from [rc+0x1E8]
            // (verified in the Evercold exe, LoadMatrix 0x269c70 reads 0x1E8, 0x1F0..0x1F8)
            let fp = (rc + rcam_fov()) as *mut f32;
            let want_fov = fov_deg().to_radians();
            let cur_fov = std::ptr::read_unaligned(fp);
            {
                let mut g = FOV_RESTORE.lock().unwrap_or_else(|e| e.into_inner());
                if (cur_fov - want_fov).abs() > 1e-4 && cur_fov > 0.01 && cur_fov < 3.0 {
                    *g = Some((rc, cur_fov)); // the game (re)wrote its own FoV
                }
            }
            std::ptr::write_unaligned(fp, want_fov);
            std::ptr::write_unaligned(fp.add(1), want_fov);
            match LOAD_MATRIX.get() {
                Some(lm) => {
                    lm(rc, vm as *const [f32; 16]);
                }
                None => {
                    write((rc + rcam_view()) as usize, m);
                }
            }
        }
    }
    r
}

// ---------------------------------------------------------------------------
// window title / info
// ---------------------------------------------------------------------------

unsafe extern "system" fn enum_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == GetCurrentProcessId() && IsWindowVisible(hwnd) != 0 {
        *(lp as *mut HWND) = hwnd;
        return 0;
    }
    1
}

fn main_window() -> HWND {
    let mut h: HWND = 0;
    unsafe { EnumWindows(Some(enum_cb), &mut h as *mut HWND as LPARAM) };
    h
}

fn info_string() -> String {
    let pos = *LAST_CAM_POS.lock().unwrap_or_else(|e| e.into_inner());
    let pos = pos.map(|p| format!("{:.2},{:.2},{:.2}", p[0], p[1], p[2])).unwrap_or_else(|| "n/a".into());
    let cs = cutscene_id().map(|c| c.to_string()).unwrap_or_else(|| "-".into());
    let (lvb, cut) = log::last_scene();
    let t = if ffwd() > 0.0 {
        format!("FFWD x{}", ffwd())
    } else if PAUSED.load(Ordering::Relaxed) {
        "PAUSED".to_string()
    } else {
        format!("x{}", current_speed())
    };
    let sc = match crate::scenes::seq_scene_info() {
        Some((n, c)) => format!("{n}/{}", c.saturating_sub(1)),
        None => crate::scenes::current_scene().to_string(),
    };
    let lp = if crate::scenes::LOOP_CURRENT.load(Ordering::Relaxed) { " LOOP" } else { "" };
    format!(
        "[bt] {t}{}{lp} scene=#{sc} cam=({pos}) cs={cs} lvb={lvb} cut={cut}",
        if FREECAM_ON.load(Ordering::Relaxed) { format!(" FREECAM fov={:.0}", fov_deg()) } else { String::new() }
    )
}

// ---------------------------------------------------------------------------
// setup + hotkey thread
// ---------------------------------------------------------------------------

pub unsafe fn install(cfg: &Config, scenes_on: bool) {
    // Framework offsets: config override > operand extracted from the tick code > CS default
    let mut offs = cfg.offsets.clone();
    let want_time = cfg.hotkeys || scenes_on || cfg.commands.unwrap_or(cfg.hotkeys);
    if want_time {
        let mut ext = |key: &str, name: &str, cands: &[sig::Cand], off: usize| {
            if !offs.contains_key(key) {
                if let Some(v) = sig::find_operand(name, cands, off, 4) {
                    if (0x1000..0x4000).contains(&v) {
                        blog!("offset {key} = {v:#x} (extracted)");
                        offs.insert(key.to_string(), v as usize);
                    }
                }
            }
        };
        ext("Framework.PauseFrameTicksCounter", "Framework.TickCode.PauseTicks", sig::FW_PAUSE_TICKS, 6);
        ext("Framework.FrameDeltaFactor", "Framework.TickCode.DeltaFactor", sig::FW_DELTA_FACTOR, 7);
        ext("Framework.RealFrameDeltaTime", "Framework.TickCode.RealDelta", sig::FW_REAL_DT, 4);
    }
    OFFSETS.set(offs).ok();
    MOUSE_MODE.store(
        match cfg.mouse_look.as_deref() {
            Some("off") => 0,
            Some("toggle") => 2,
            _ => 1,
        },
        Ordering::Relaxed,
    );
    MOUSE_SENS.store(cfg.mouse_sensitivity.unwrap_or(0.003).to_bits(), Ordering::Relaxed);
    MOUSE_INVERT.store(cfg.invert_mouse_y, Ordering::Relaxed);
    let want_cam = cfg.freecam || cfg.title_info || cfg.hotkeys;

    if want_time {
        if let Some(a) = sig::find("Framework.Instance", sig::FRAMEWORK_INSTANCE) {
            FRAMEWORK_PP.store(a, Ordering::Relaxed);
        }
    }
    if want_cam {
        if let Some(a) = sig::find("SceneCameraManager.Instance", sig::SCENE_CAMERA_MANAGER) {
            CAMMGR_PP.store(a, Ordering::Relaxed);
        }
        if let Some(a) = sig::find("ScheduleManagement.Instance", sig::SCHEDULE_MANAGEMENT) {
            SCHED_PP.store(a, Ordering::Relaxed);
        }
        // CalcViewMatrix hook also feeds camera position to title/info; it is a passthrough
        // unless freecam is toggled on.
        if CAMMGR_PP.load(Ordering::Relaxed) != 0 {
            if let Some(a) = sig::find("SceneCamera.CalcViewMatrix", sig::CALC_VIEW_MATRIX) {
                if let Some(lm) = sig::find("RenderCamera.LoadMatrix", sig::LOAD_MATRIX) {
                    LOAD_MATRIX.set(std::mem::transmute::<usize, LoadMatrixFn>(lm)).ok();
                }
                let r: anyhow::Result<()> = (|| {
                    CalcViewMatrix.initialize(std::mem::transmute::<usize, CalcViewFn>(a), calc_view_matrix_detour)?;
                    CalcViewMatrix.enable()?;
                    Ok(())
                })();
                if let Err(e) = r {
                    blog!("hook CalcViewMatrix failed: {e:?}");
                }
            }
        }
    }

    FREECAM_ALLOWED.store(cfg.freecam && CalcViewMatrix.is_enabled(), Ordering::Relaxed);
    SCENES_ON.store(scenes_on, Ordering::Relaxed);
    let commands = cfg.commands.unwrap_or(cfg.hotkeys);
    let fov = cfg.freecam_fov.unwrap_or(60.0);
    set_fov(fov);
    FOV_DEFAULT.store(fov.clamp(5.0, 150.0).to_bits(), Ordering::Relaxed);
    FC_SPEED.store(cfg.freecam_speed.unwrap_or(20.0).max(0.1).to_bits(), Ordering::Relaxed);
    let mouse_hook = FREECAM_ALLOWED.load(Ordering::Relaxed) && MOUSE_MODE.load(Ordering::Relaxed) != 0;
    let kb_hook = cfg.hotkeys || FREECAM_ALLOWED.load(Ordering::Relaxed);
    if kb_hook || mouse_hook {
        crate::input::start(kb_hook, mouse_hook);
    }
    if cfg.title_info {
        std::thread::spawn(title_thread);
    }
    if !(cfg.hotkeys || commands || scenes_on || cfg.freecam) {
        return;
    }
    let hotkeys = cfg.hotkeys;
    let ticks = cfg.pause_method.as_deref() == Some("ticks");
    let cmd_path = log::exe_dir().join("benchtweaks-cmd.txt");
    if commands {
        blog!("commands: polling {} every 250 ms", cmd_path.display());
    }
    std::thread::spawn(move || {
        // give the game time to create its window and singletons
        std::thread::sleep(Duration::from_secs(3));
        let mut last_cmd = Instant::now();
        loop {
            if hotkeys {
                crate::input::poll_fallback();
                for ev in crate::input::take_events() {
                    let name = format!(
                        "{}{}{}{}",
                        if ev.ctrl { "Ctrl+" } else { "" },
                        if ev.shift { "Shift+" } else { "" },
                        crate::input::key_name(ev.vk),
                        if ev.injected { " (injected)" } else { "" }
                    );
                    match key_action(ev) {
                        Some(act) => {
                            let r = execute(&act);
                            log_result(&format!("key {name} -> {act:?}"), &r);
                        }
                        None => blog!("key {name}: no action"),
                    }
                }
            }
            if commands && last_cmd.elapsed() >= Duration::from_millis(250) {
                last_cmd = Instant::now();
                poll_commands(&cmd_path);
            }
            apply_time(ticks);
            std::thread::sleep(Duration::from_millis(15));
        }
    });
}

static SCENES_ON: AtomicBool = AtomicBool::new(false);

fn title_thread() {
    std::thread::sleep(Duration::from_secs(3));
    let mut hwnd: HWND = 0;
    let mut last = String::new();
    loop {
        std::thread::sleep(Duration::from_millis(250));
        if hwnd == 0 {
            hwnd = main_window();
            continue;
        }
        let s = info_string();
        if s != last {
            // SetWindowTextW blocks until the game's UI thread handles WM_SETTEXT; this runs on
            // its own thread so a busy game thread never stalls hotkeys, commands or pause.
            let w: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe { SetWindowTextW(hwnd, w.as_ptr()) };
            last = s;
        }
    }
}

#[derive(Debug, Clone)]
enum Action {
    Pause(Option<bool>),
    SpeedCycle,
    Speed(f32),
    Freecam(Option<bool>),
    MouseLook(Option<bool>),
    CamMove(f32, f32, f32),
    CamLook(f32, f32),
    CamPos([f32; 3]),
    Fov(f32),
    FovStep(f32),
    FovReset,
    CamSpeed(f32),
    Loop(Option<bool>),
    Restart,
    Next,
    Prev,
    Goto(u32),
    Dump,
}

fn key_action(ev: crate::input::KeyEvent) -> Option<Action> {
    let scenes = SCENES_ON.load(Ordering::Relaxed);
    Some(match ev.vk {
        0x73 => Action::MouseLook(None),
        0x74 => Action::Pause(None),
        0x75 => Action::SpeedCycle,
        0x76 => Action::Freecam(None),
        0x77 => Action::Dump,
        0x78 if scenes => Action::Loop(None),
        0x79 if scenes && ev.shift => Action::Prev,
        0x79 if scenes => Action::Restart,
        0x7A if scenes => Action::Next,
        0x21 => Action::FovStep(-5.0),        // PageUp: zoom in
        0x22 => Action::FovStep(5.0),         // PageDown: zoom out
        0xBB | 0x6B => Action::FovStep(-1.0), // +: zoom in
        0xBD | 0x6D => Action::FovStep(1.0),  // -: zoom out
        0x24 => Action::FovReset,             // Home
        0x30..=0x39 if scenes && ev.ctrl => Action::Goto(if ev.vk == 0x30 { 10 } else { ev.vk - 0x30 }),
        _ => return None,
    })
}

fn on_off(v: Option<bool>, cur: bool) -> bool {
    v.unwrap_or(!cur)
}

fn execute(a: &Action) -> Result<String, String> {
    let scenes = SCENES_ON.load(Ordering::Relaxed);
    let need_scenes = || if scenes { Ok(()) } else { Err("scene_control is off or failed".to_string()) };
    match *a {
        Action::Pause(v) => {
            let p = on_off(v, PAUSED.load(Ordering::Relaxed));
            PAUSED.store(p, Ordering::Relaxed);
            if framework().is_none() {
                return Err(format!("pause -> {p}, but Framework not found"));
            }
            Ok(format!("pause -> {p}"))
        }
        Action::SpeedCycle => {
            let i = if CUSTOM_SPEED.swap(0, Ordering::Relaxed) != 0 {
                0
            } else {
                (SPEED_IDX.load(Ordering::Relaxed) + 1) % SPEEDS.len()
            };
            SPEED_IDX.store(i, Ordering::Relaxed);
            Ok(format!("speed -> {}", SPEEDS[i]))
        }
        Action::Speed(x) => {
            if !(x > 0.0 && x <= 32.0) {
                return Err(format!("speed {x} out of range (0, 32]"));
            }
            CUSTOM_SPEED.store(if x == 1.0 { 0 } else { x.to_bits() }, Ordering::Relaxed);
            SPEED_IDX.store(0, Ordering::Relaxed);
            Ok(format!("speed -> {x}"))
        }
        Action::Freecam(v) => {
            if !FREECAM_ALLOWED.load(Ordering::Relaxed) {
                return Err("freecam unavailable (freecam=false or hook missing)".into());
            }
            let f = on_off(v, FREECAM_ON.load(Ordering::Relaxed));
            FREECAM_ON.store(f, Ordering::Relaxed);
            Ok(format!("freecam -> {f}"))
        }
        Action::MouseLook(v) => {
            let m = on_off(v, MOUSE_TOGGLED.load(Ordering::Relaxed));
            MOUSE_TOGGLED.store(m, Ordering::Relaxed);
            let note = if MOUSE_MODE.load(Ordering::Relaxed) == 2 { "" } else { " (only used with mouse_look = \"toggle\")" };
            Ok(format!("mouse look toggle -> {m}{note}"))
        }
        Action::CamMove(r, u, f) => freecam_move(r, u, f),
        Action::CamLook(y, p) => freecam_look(y, p),
        Action::CamPos(p) => freecam_set_pos(p),
        Action::Fov(d) => Ok(format!("fov -> {:.1} deg", set_fov(d))),
        Action::FovStep(d) => {
            if !FREECAM_ON.load(Ordering::Relaxed) {
                return Err("fov keys only act while freecam is on".into());
            }
            Ok(format!("fov -> {:.1} deg", set_fov(fov_deg() + d)))
        }
        Action::FovReset => Ok(format!("fov -> {:.1} deg", set_fov(f32::from_bits(FOV_DEFAULT.load(Ordering::Relaxed)))))
            .and_then(|m| if FREECAM_ON.load(Ordering::Relaxed) { Ok(m) } else { Err(format!("freecam off ({m})")) }),
        Action::CamSpeed(v) => {
            if !(v > 0.0) {
                return Err("speed must be > 0".into());
            }
            FC_SPEED.store(v.to_bits(), Ordering::Relaxed);
            Ok(format!("freecam speed -> {v} units/s"))
        }
        Action::Loop(v) => {
            need_scenes()?;
            crate::scenes::set_loop(v)
        }
        Action::Restart => {
            need_scenes()?;
            crate::scenes::request_restart()
        }
        Action::Next => {
            need_scenes()?;
            crate::scenes::request_next()
        }
        Action::Prev => {
            need_scenes()?;
            crate::scenes::request_prev()
        }
        Action::Goto(n) => {
            need_scenes()?;
            crate::scenes::request_goto(n)
        }
        Action::Dump => Ok(format!("info: {}", info_string())),
    }
}

fn log_result(what: &str, r: &Result<String, String>) {
    match r {
        Ok(m) => blog!("{what}: ok: {m}"),
        Err(e) => blog!("{what}: FAILED: {e}"),
    }
}

/// Parse one automation command. See README "Automation".
fn parse_command(line: &str) -> Result<Action, String> {
    let w: Vec<String> = line.split_whitespace().map(|x| x.to_ascii_lowercase()).collect();
    let w: Vec<&str> = w.iter().map(|x| x.as_str()).collect();
    let f = |i: usize| -> Result<f32, String> {
        w.get(i).ok_or_else(|| format!("missing number #{i}"))?.parse::<f32>().map_err(|e| format!("bad number: {e}"))
    };
    let tog = |i: usize| -> Result<Option<bool>, String> {
        match w.get(i).copied() {
            None | Some("toggle") => Ok(None),
            Some("on") | Some("true") | Some("1") => Ok(Some(true)),
            Some("off") | Some("false") | Some("0") => Ok(Some(false)),
            Some(x) => Err(format!("expected on/off/toggle, got {x}")),
        }
    };
    Ok(match w.as_slice() {
        ["pause"] => Action::Pause(Some(true)),
        ["resume"] | ["unpause"] => Action::Pause(Some(false)),
        ["pause", ..] => Action::Pause(tog(1)?),
        ["speed", "cycle"] => Action::SpeedCycle,
        ["speed", ..] => Action::Speed(f(1)?),
        ["freecam", ..] => Action::Freecam(tog(1)?),
        ["mouselook", ..] => Action::MouseLook(tog(1)?),
        ["cam", "move", ..] => Action::CamMove(f(2)?, f(3)?, f(4)?),
        ["cam", "look", ..] => Action::CamLook(f(2)?, f(3)?),
        ["cam", "pos", ..] => Action::CamPos([f(2)?, f(3)?, f(4)?]),
        ["cam", "fov", ..] => Action::Fov(f(2)?),
        ["cam", "speed", ..] => Action::CamSpeed(f(2)?),
        ["scene", "next"] => Action::Next,
        ["scene", "prev"] | ["scene", "previous"] => Action::Prev,
        ["scene", "restart"] => Action::Restart,
        ["scene", "goto", n] => Action::Goto(n.parse().map_err(|e| format!("bad scene number: {e}"))?),
        ["scene", "loop", ..] => Action::Loop(tog(2)?),
        ["dump"] | ["status"] => Action::Dump,
        _ => return Err("unknown command".into()),
    })
}

/// benchtweaks-cmd.txt next to the exe: renamed away (so a writer can create the next one at
/// once), read, deleted; each line is executed once and logged as "cmd: <line> -> ...".
fn poll_commands(path: &std::path::Path) {
    if !path.exists() {
        return;
    }
    let work = path.with_extension("txt.work");
    let _ = std::fs::remove_file(&work);
    if let Err(e) = std::fs::rename(path, &work) {
        blog!("cmd: cannot take {}: {e} (retrying)", path.display());
        return;
    }
    let text = std::fs::read_to_string(&work).unwrap_or_default();
    let _ = std::fs::remove_file(&work);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let r = parse_command(line).and_then(|a| execute(&a));
        log_result(&format!("cmd: {line}"), &r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn commands_parse() {
        assert!(matches!(parse_command("pause"), Ok(Action::Pause(Some(true)))));
        assert!(matches!(parse_command("Resume"), Ok(Action::Pause(Some(false)))));
        assert!(matches!(parse_command("speed 0.5"), Ok(Action::Speed(x)) if x == 0.5));
        assert!(matches!(parse_command("freecam on"), Ok(Action::Freecam(Some(true)))));
        assert!(matches!(parse_command("cam move 1 0 -2"), Ok(Action::CamMove(a, b, c)) if a == 1.0 && b == 0.0 && c == -2.0));
        assert!(matches!(parse_command("cam look 15 -5"), Ok(Action::CamLook(..))));
        assert!(matches!(parse_command("scene goto 3"), Ok(Action::Goto(3))));
        assert!(matches!(parse_command("cam fov 70"), Ok(Action::Fov(x)) if x == 70.0));
        assert!(matches!(parse_command("cam speed 30"), Ok(Action::CamSpeed(x)) if x == 30.0));
        assert!(matches!(parse_command("scene loop off"), Ok(Action::Loop(Some(false)))));
        assert!(matches!(parse_command("scene next"), Ok(Action::Next)));
        assert!(matches!(parse_command("dump"), Ok(Action::Dump)));
        assert!(parse_command("scene goto x").is_err());
        assert!(parse_command("fly").is_err());
    }
}
