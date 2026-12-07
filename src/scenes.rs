//! EXPERIMENTAL / UNTESTED: benchmark scene control (loop / next / restart / start at N).
//!
//! The benchmark's own scene driver is not present in the retail exe (only generic strings
//! remain), so this works one layer below it, on the cutscene objects every driver uses
//! (retail 2026.11.25 analysis, see benchtweaks-research/FEATURES.md "b"):
//!
//! - ScheduleManagement::CreateCutSceneController(sm, path, id, flag) -> CutSceneController*
//!   (hooked: assigns scene numbers in creation order, logs id + path)
//! - CutSceneController::IsPlaying(ctrl) -> bool (hooked; the single function behind every
//!   "is the cutscene still running?" query: ScheduleManagement::IsPlaying(path),
//!   IsCutScenePlaying(), PlayCutSceneTask, GameMain's cutscene player, ...)
//! - CutSceneController::Play(ctrl) / Stop(ctrl) (called directly from inside the IsPlaying
//!   hook so they run on the game thread)
//!
//! Mechanisms:
//! - next (F11) / start_scene: Stop() the current controller and report "not playing", so the
//!   driver advances by itself. Skipped scenes still load their zone.
//! - loop (F9 / loop_scene): when the scene reports finished, call Play() again and report
//!   "still playing". Whether Play() rewinds the timeline is UNVERIFIED; if it does not, this
//!   behaves like hold_scene_end.
//! - restart (F10): Play() on the current controller (same caveat).
//! - hold_scene_end: report "still playing" after the end, so the zone stays loaded (freecam).
//!   F11 releases it.
//! - Previous / arbitrary earlier scene is NOT possible without the bench driver: re-run the
//!   bench with start_scene = N instead.

use crate::{blog, sig};
use retour::static_detour;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

static_detour! {
    static CreateCutScene: unsafe extern "system" fn(u64, u64, u64, u64) -> u64;
    static CscIsPlaying: unsafe extern "system" fn(u64) -> u8;
}
type CreateFn = unsafe extern "system" fn(u64, u64, u64, u64) -> u64;
type IsPlayingFn = unsafe extern "system" fn(u64) -> u8;
type CtrlFn = unsafe extern "system" fn(u64);

static PLAY: OnceLock<CtrlFn> = OnceLock::new();
static STOP: OnceLock<CtrlFn> = OnceLock::new();

pub static LOOP_CURRENT: AtomicBool = AtomicBool::new(false);
static REQ_NEXT: AtomicBool = AtomicBool::new(false);
static REQ_RESTART: AtomicBool = AtomicBool::new(false);
static START_SCENE: AtomicU32 = AtomicU32::new(0);
static LOOP_SCENE: AtomicU32 = AtomicU32::new(0);
static HOLD_END: AtomicBool = AtomicBool::new(false);
static CURRENT: AtomicU32 = AtomicU32::new(0); // 1-based scene number, 0 = none

#[derive(Default)]
struct Scene {
    ctrl: u64,
    id: u32,
    path: String,
    playing_seen: bool,
    end_logged: bool,
    released: bool, // hold released by F11
    skipped: bool,
}

static SCENES: Mutex<Vec<Scene>> = Mutex::new(Vec::new());

pub fn current_scene() -> u32 {
    match seq_scene_info() {
        Some((n, _)) => n,
        None => CURRENT.load(Ordering::Relaxed),
    }
}

/// Result of a scene-control request, for the log / command channel.
pub type Reply = Result<String, String>;

pub fn request_next() -> Reply {
    if SEQ_ACTIVE.load(Ordering::Relaxed) {
        return seq_request(Target::Next, "next");
    }
    REQ_NEXT.store(true, Ordering::Relaxed);
    Ok("next requested (cutscene layer)".into())
}
pub fn request_restart() -> Reply {
    if SEQ_ACTIVE.load(Ordering::Relaxed) {
        let cur = (SEQ_LAST.load(Ordering::Relaxed) as u32).wrapping_add(1).max(1);
        return seq_request(Target::Goto(cur), "restart");
    }
    REQ_RESTART.store(true, Ordering::Relaxed);
    Ok("restart requested (cutscene layer)".into())
}
pub fn request_prev() -> Reply {
    if !SEQ_ACTIVE.load(Ordering::Relaxed) {
        return Err("previous needs the bench sequencer".into());
    }
    let cur = (SEQ_LAST.load(Ordering::Relaxed) as u32).wrapping_add(1);
    seq_request(Target::Goto(cur.saturating_sub(1).max(1)), "previous")
}
pub fn request_goto(n: u32) -> Reply {
    if !SEQ_ACTIVE.load(Ordering::Relaxed) {
        return Err("goto needs the bench sequencer".into());
    }
    let max_n = SEQ_COUNT.load(Ordering::Relaxed).saturating_sub(1);
    if n == 0 || (max_n > 0 && n > max_n) {
        return Err(format!("scene {n} out of range 1..{max_n}"));
    }
    seq_request(Target::Goto(n), "goto")
}
pub fn set_loop(v: Option<bool>) -> Reply {
    let v = v.unwrap_or(!LOOP_CURRENT.load(Ordering::Relaxed));
    LOOP_CURRENT.store(v, Ordering::Relaxed);
    Ok(format!("loop current -> {v}"))
}

fn create_detour(sm: u64, path: u64, id: u64, flag: u64) -> u64 {
    let ctrl = unsafe { CreateCutScene.call(sm, path, id, flag) };
    let p = if path != 0 {
        unsafe { std::ffi::CStr::from_ptr(path as *const i8) }.to_string_lossy().into_owned()
    } else {
        String::new()
    };
    let mut s = SCENES.lock().unwrap_or_else(|e| e.into_inner());
    s.push(Scene { ctrl, id: id as u32, path: p.clone(), ..Default::default() });
    blog!("scene #{}: created ctrl={ctrl:#x} id={} flag={} path={p}", s.len(), id as u32, flag as u8);
    ctrl
}

fn is_playing_detour(ctrl: u64) -> u8 {
    let r = unsafe { CscIsPlaying.call(ctrl) };
    let mut s = match SCENES.try_lock() {
        Ok(g) => g,
        Err(_) => return r,
    };
    // last entry wins (controller memory can be reused)
    let Some(i) = s.iter().rposition(|x| x.ctrl == ctrl) else { return r };
    let n = (i + 1) as u32;
    let sc = &mut s[i];

    if r != 0 && !sc.playing_seen {
        sc.playing_seen = true;
        CURRENT.store(n, Ordering::Relaxed);
        blog!("scene #{n}: playing id={} path={}", sc.id, sc.path);
    }

    if SEQ_ACTIVE.load(Ordering::Relaxed) {
        return r; // sequencer layer handles control; this layer only logs
    }
    // fast-forward to start_scene
    let start = START_SCENE.load(Ordering::Relaxed);
    if r != 0 && start > n && !sc.skipped {
        sc.skipped = true;
        blog!("scene #{n}: skipped (start_scene={start})");
        if let Some(stop) = STOP.get() {
            unsafe { stop(ctrl) };
        }
        return 0;
    }

    if CURRENT.load(Ordering::Relaxed) == n {
        if REQ_NEXT.swap(false, Ordering::Relaxed) {
            sc.released = true;
            if r != 0 {
                if let Some(stop) = STOP.get() {
                    unsafe { stop(ctrl) };
                }
            }
            blog!("scene #{n}: next -> stopped");
            return 0;
        }
        if REQ_RESTART.swap(false, Ordering::Relaxed) {
            if let Some(play) = PLAY.get() {
                unsafe { play(ctrl) };
                sc.end_logged = false;
                blog!("scene #{n}: restart (Play)");
                return 1;
            }
        }
    }

    if r == 0 && sc.playing_seen && !sc.released {
        let looping = (LOOP_CURRENT.load(Ordering::Relaxed) && CURRENT.load(Ordering::Relaxed) == n)
            || LOOP_SCENE.load(Ordering::Relaxed) == n;
        if looping {
            if let Some(play) = PLAY.get() {
                unsafe { play(ctrl) };
                blog!("scene #{n}: loop restart (Play)");
                return 1;
            }
        }
        if HOLD_END.load(Ordering::Relaxed) {
            if !sc.end_logged {
                sc.end_logged = true;
                blog!("scene #{n}: finished, holding (F11 releases)");
            }
            return 1;
        }
        if !sc.end_logged {
            sc.end_logged = true;
            blog!("scene #{n}: finished");
        }
    }
    r
}

pub struct SceneCfg {
    pub start_scene: u32,
    pub loop_scene: u32,
    pub hold_end: bool,
    pub use_sequencer: bool,
    pub offsets: std::collections::HashMap<String, usize>,
}

/// Returns true if scene control hooks are active.
pub unsafe fn install(cfg: SceneCfg) -> bool {
    START_SCENE.store(cfg.start_scene, Ordering::Relaxed);
    LOOP_SCENE.store(cfg.loop_scene, Ordering::Relaxed);
    HOLD_END.store(cfg.hold_end, Ordering::Relaxed);

    // preferred: bench sequencer layer
    if cfg.use_sequencer && install_seq(&cfg.offsets) {
        SEQ_ACTIVE.store(true, Ordering::Relaxed);
        if cfg.start_scene > 1 {
            let _ = seq_request(Target::Goto(cfg.start_scene), "start_scene");
        }
        blog!("scene control: bench sequencer layer active");
    } else {
        blog!("scene control: bench sequencer not found, using cutscene layer only");
    }

    if let Some(a) = sig::find("CutSceneController.Play", sig::CSC_PLAY) {
        PLAY.set(std::mem::transmute::<usize, CtrlFn>(a)).ok();
    }
    if let Some(a) = sig::find("CutSceneController.Stop", sig::CSC_STOP) {
        STOP.set(std::mem::transmute::<usize, CtrlFn>(a)).ok();
    }
    let create = sig::find("ScheduleManagement.CreateCutSceneController", sig::CREATE_CUTSCENE);
    let isp = sig::find("CutSceneController.IsPlaying", sig::CSC_IS_PLAYING);
    let (Some(create), Some(isp)) = (create, isp) else {
        blog!("scene control: cutscene layer disabled (missing signature)");
        return SEQ_ACTIVE.load(Ordering::Relaxed);
    };
    let r: anyhow::Result<()> = (|| {
        CreateCutScene.initialize(std::mem::transmute::<usize, CreateFn>(create), create_detour)?;
        CscIsPlaying.initialize(std::mem::transmute::<usize, IsPlayingFn>(isp), is_playing_detour)?;
        CreateCutScene.enable()?;
        CscIsPlaying.enable()?;
        Ok(())
    })();
    match r {
        Ok(()) => {
            blog!(
                "scene control: active (play={}, stop={}, start_scene={}, loop_scene={}, hold_end={})",
                PLAY.get().is_some(),
                STOP.get().is_some(),
                cfg.start_scene,
                cfg.loop_scene,
                cfg.hold_end
            );
            true
        }
        Err(e) => {
            blog!("scene control: hook failed: {e:?}");
            let _ = CreateCutScene.disable();
            let _ = CscIsPlaying.disable();
            SEQ_ACTIVE.load(Ordering::Relaxed)
        }
    }
}

// ===========================================================================
// Bench sequencer layer (preferred when found). Bench-only code: located in the
// Dawntrail bench exe (update fn 0x278770, bench data global 0x2595188).
//
// Sequencer object (`this` of the update fn), Dawntrail offsets:
//   +0x28 phase (2 = finished -> results), +0x2C state (0..10), +0x34 scene index (0-based),
//   +0x38 std::string cutscene path of the current scene, +0x90 float[] per-scene times.
// States: 0 per-scene reset, 10 load modweight.mdw, 9 wait, 1 resolve path +
//   ScheduleManagement.Load, 2 wait IsReady, 3 layout/zone, 4 fade-in, 5 Play,
//   6 timer, 7 wait !IsPlaying, 8 end of scene: Stop, index++, next scene or results.
// Bench data global: +0x608 scene count, +0x610 scene entries, +0x450 "start scene"
//   (1-based, single-scene mode when non-zero), +0x454 loop flag (with +0x450).
// ===========================================================================

static_detour! {
    static SeqUpdate: unsafe extern "system" fn(u64) -> u64;
}
type SeqFn = unsafe extern "system" fn(u64) -> u64;

pub static SEQ_ACTIVE: AtomicBool = AtomicBool::new(false);
static SEQ_COUNT: AtomicU32 = AtomicU32::new(0);
static SEQ_LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
static SKIP_SPEED: AtomicU32 = AtomicU32::new(0);

// One request at a time. A request is never written into the sequencer mid-cutscene:
// the Evercold in-process test (2026-12-07) crashed after a forced state 7 -> 8. State 8 calls
// ScheduleManagement::StopByPath (Evercold 0x492fd0 -> CutSceneController::Stop 0x1976ae0),
// which tore the cutscene down mid-playback. Later an actor timeline update (0x19a8bd0)
// dereferenced a null owner (AV at 0x19a8cb3). Now:
//   - state 7 (playing): fast-forward (Framework.FrameDeltaFactor = skip_speed) until the scene
//     ends by itself and the sequencer enters state 8 natively;
//   - state 8 (native end, one frame): rewrite the index (index = N - 2, the native ++ follows);
//   - state 1 (before the next scene resolves its path, nothing playing): index = N - 1;
//   - all other states: wait.
// The request completes when the next scene reaches state 7. New requests are refused until then.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Next,
    Goto(u32), // 1-based
}
struct SeqReq {
    target: Target,
    label: &'static str,
    applied: bool,
    ffwd: bool,
    since: std::time::Instant,
}
static SEQ_REQ: Mutex<Option<SeqReq>> = Mutex::new(None);

pub fn set_skip_speed(x: f32) {
    SKIP_SPEED.store(x.clamp(1.0, 32.0).to_bits(), Ordering::Relaxed);
}

fn seq_request(target: Target, label: &'static str) -> Reply {
    let mut g = SEQ_REQ.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = g.as_ref() {
        return Err(format!(
            "busy: {} ({:?}) still in flight for {:.1}s, ignored",
            r.label,
            r.target,
            r.since.elapsed().as_secs_f32()
        ));
    }
    *g = Some(SeqReq { target, label, applied: false, ffwd: false, since: std::time::Instant::now() });
    blog!("seq: {label} {target:?} queued");
    Ok(format!("{label} {target:?} queued"))
}

struct SeqOff {
    state: usize,
    index: usize,
    path: usize,
    data_pp: usize, // address of the bench data pointer variable
    count: usize,
}
static SEQ_OFF: OnceLock<SeqOff> = OnceLock::new();

pub fn seq_scene_info() -> Option<(u32, u32)> {
    if !SEQ_ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let last = SEQ_LAST.load(Ordering::Relaxed);
    if last == u64::MAX {
        return None;
    }
    Some(((last as u32).wrapping_add(1), SEQ_COUNT.load(Ordering::Relaxed)))
}


unsafe fn rd32(a: usize) -> u32 {
    std::ptr::read_unaligned(a as *const u32)
}
unsafe fn wr32(a: usize, v: u32) {
    std::ptr::write_unaligned(a as *mut u32, v)
}

unsafe fn read_std_string(a: usize) -> String {
    // MSVC std::string: buf/ptr @0, size @0x10, capacity @0x18
    let size = rd32(a + 0x10) as usize;
    let cap = std::ptr::read_unaligned((a + 0x18) as *const u64);
    if size > 512 {
        return String::new();
    }
    let p = if cap >= 0x10 { std::ptr::read_unaligned(a as *const usize) } else { a };
    if p == 0 {
        return String::new();
    }
    String::from_utf8_lossy(std::slice::from_raw_parts(p as *const u8, size)).into_owned()
}

fn seq_detour(this: u64) -> u64 {
    let Some(o) = SEQ_OFF.get() else { return unsafe { SeqUpdate.call(this) } };
    let t = this as usize;
    unsafe {
        let data = std::ptr::read_unaligned(o.data_pp as *const usize);
        let count = if data != 0 { rd32(data + o.count) } else { 0 };
        SEQ_COUNT.store(count, Ordering::Relaxed);
        let st = rd32(t + o.state);
        let idx = rd32(t + o.index);
        let max_n = count.saturating_sub(1).max(1); // valid 1-based scenes: 1..count-1

        // log state / scene transitions
        let key = ((st as u64) << 32) | idx as u64;
        SEQ_LAST.store(idx as u64, Ordering::Relaxed);
        static LAST_KEY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
        if LAST_KEY.swap(key, Ordering::Relaxed) != key {
            let path = if (2..=8).contains(&st) { read_std_string(t + o.path) } else { String::new() };
            blog!("seq: state {st} scene {}/{} {path}", idx.wrapping_add(1), max_n);
        }

        let mut req_index_written = false;
        {
            let mut g = SEQ_REQ.lock().unwrap_or_else(|e| e.into_inner());
            let mut done = false;
            if let Some(r) = g.as_mut() {
                if r.since.elapsed().as_secs() > 300 {
                    blog!("seq: {} timed out in state {st}, dropped", r.label);
                    done = true;
                } else if !r.applied {
                    match (st, r.target) {
                        (1, Target::Goto(n)) => {
                            let n = n.min(max_n);
                            wr32(t + o.index, n - 1);
                            r.applied = true;
                            req_index_written = true;
                            blog!("seq: {} -> scene {n} applied in state 1", r.label);
                        }
                        (7, _) if !r.ffwd => {
                            r.ffwd = true;
                            hold_forced();
                            crate::research::set_ffwd(f32::from_bits(SKIP_SPEED.load(Ordering::Relaxed)));
                            blog!("seq: {}: fast-forwarding scene {} to its end", r.label, idx.wrapping_add(1));
                        }
                        (8, tg) => {
                            if let Target::Goto(n) = tg {
                                let n = n.min(max_n);
                                wr32(t + o.index, n.wrapping_sub(2));
                                req_index_written = true;
                                blog!("seq: {} -> scene {n} applied at native scene end", r.label);
                            } else {
                                blog!("seq: next applied at native scene end");
                            }
                            r.applied = true;
                        }
                        _ => {} // 0, 2..6, 9, 10: setup/loading, wait
                    }
                    if r.applied && r.ffwd {
                        crate::research::set_ffwd(0.0);
                    }
                } else if st == 7 {
                    blog!("seq: {} done ({:.1}s)", r.label, r.since.elapsed().as_secs_f32());
                    done = true;
                }
            }
            if done {
                if g.as_ref().map_or(false, |r| r.ffwd) {
                    crate::research::set_ffwd(0.0);
                }
                *g = None;
            }
        }

        hold_tick(t, o, st, idx);

        // loop: at the native end of the scene, step the index back (native ++ follows)
        if st == 8 && !req_index_written {
            let n = idx.wrapping_add(1);
            if LOOP_CURRENT.load(Ordering::Relaxed) || LOOP_SCENE.load(Ordering::Relaxed) == n {
                wr32(t + o.index, idx.wrapping_sub(1));
                blog!("seq: loop scene {n}");
            }
        }
        SeqUpdate.call(this)
    }
}

unsafe fn install_seq(offsets: &std::collections::HashMap<String, usize>) -> bool {
    let Some(upd) = sig::find("BenchSeq.Update", sig::SEQ_UPDATE) else { return false };
    let ov = |k: &str| offsets.get(k).copied();
    // offsets: config override > operand extracted from code > Dawntrail default
    let state = ov("BenchSeq.State")
        .or_else(|| sig::find_operand("BenchSeq.Switch", sig::SEQ_SWITCH, 2, 1).map(|v| v as usize))
        .unwrap_or(0x2C);
    let index = ov("BenchSeq.Index")
        .or_else(|| sig::find_operand("BenchSeq.Advance", sig::SEQ_ADVANCE, 2, 1).map(|v| v as usize))
        .unwrap_or(0x34);
    let path = ov("BenchSeq.CutscenePath").unwrap_or(0x38);
    let count = ov("BenchData.SceneCount")
        .or_else(|| sig::find_operand("BenchSeq.Body", sig::SEQ_BODY, 10, 4).map(|v| v as usize))
        .unwrap_or(0x608);
    let data_pp = match sig::find("BenchSeq.Body", sig::SEQ_BODY) {
        Some(b) => {
            let rel = std::ptr::read_unaligned((b + 3) as *const i32);
            (b as isize + 7 + rel as isize) as usize
        }
        None => match ov("BenchData.Global.rva") {
            Some(rva) => sig::base() + rva,
            None => {
                blog!("seq: bench data global not found");
                return false;
            }
        },
    };
    blog!(
        "seq: offsets state={state:#x} index={index:#x} path={path:#x} count={count:#x} data_var_rva={:#x}",
        data_pp - sig::base()
    );
    SEQ_OFF.set(SeqOff { state, index, path, data_pp, count }).ok();
    let r: anyhow::Result<()> = (|| {
        SeqUpdate.initialize(std::mem::transmute::<usize, SeqFn>(upd), seq_detour)?;
        SeqUpdate.enable()?;
        Ok(())
    })();
    if let Err(e) = r {
        blog!("seq: hook failed: {e:?}");
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// hold_scene_end (sequencer layer): pause shortly BEFORE the cutscene's end.
// Holding after the end shows black: the cutscene fades out and its controller is torn
// down before state 8 (in-process test 2026-12-07). The bench gives no end marker, so each
// scene's playback length (state 7, game time = wall time x F5/F6 scale) is learned on its
// first natural end and stored in benchtweaks-scenes.tsv next to the exe; on later plays
// (loop, goto, next run) the dll pauses `hold_margin` seconds before that end (needs
// hotkeys = true for the pause). F5 resumes, F11 resumes + next scene.
// ---------------------------------------------------------------------------

struct HoldState {
    last_state: u32,
    path: String,
    elapsed: f64,
    last: Option<std::time::Instant>,
    held: bool,
    forced: bool,
}
static HOLD: Mutex<HoldState> = Mutex::new(HoldState {
    last_state: u32::MAX,
    path: String::new(),
    elapsed: 0.0,
    last: None,
    held: false,
    forced: false,
});
static DURATIONS: Mutex<Option<std::collections::HashMap<String, f64>>> = Mutex::new(None);
static HOLD_MARGIN: AtomicU32 = AtomicU32::new(0);

fn durations_file() -> std::path::PathBuf {
    crate::log::exe_dir().join("benchtweaks-scenes.tsv")
}

pub fn set_hold_margin(m: f32) {
    HOLD_MARGIN.store(m.to_bits(), Ordering::Relaxed);
}

fn load_durations() -> std::collections::HashMap<String, f64> {
    let mut m = std::collections::HashMap::new();
    if let Ok(t) = std::fs::read_to_string(durations_file()) {
        for l in t.lines() {
            let mut it = l.split('\t');
            if let (Some(p), Some(d)) = (it.next(), it.next()) {
                if let Ok(d) = d.trim().parse::<f64>() {
                    m.insert(p.to_string(), d);
                }
            }
        }
    }
    m
}

fn hold_forced() {
    let mut h = HOLD.lock().unwrap_or_else(|e| e.into_inner());
    h.forced = true;
    if h.held {
        h.held = false;
        crate::research::set_paused(false);
    }
}

unsafe fn hold_tick(t: usize, o: &SeqOff, st: u32, idx: u32) {
    let mut h = HOLD.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if st != h.last_state {
        if h.last_state == 7 && st == 8 && !h.forced && h.elapsed > 1.0 && !h.path.is_empty() {
            // natural end: learn the scene length
            let mut g = DURATIONS.lock().unwrap_or_else(|e| e.into_inner());
            let m = g.get_or_insert_with(load_durations);
            if !m.contains_key(&h.path) {
                m.insert(h.path.clone(), h.elapsed);
                use std::io::Write;
                if let Ok(mut f) =
                    std::fs::OpenOptions::new().create(true).append(true).open(durations_file())
                {
                    let _ = writeln!(f, "{}\t{:.3}", h.path, h.elapsed);
                }
                blog!("seq: learned scene {} length {:.2}s ({})", idx.wrapping_add(1), h.elapsed, h.path);
            }
        }
        if st == 7 {
            h.path = read_std_string(t + o.path);
            h.elapsed = 0.0;
            h.held = false;
            h.forced = false;
        }
        if h.held && st != 7 {
            h.held = false;
            crate::research::set_paused(false);
        }
        h.last_state = st;
        h.last = Some(now);
        return;
    }
    if st != 7 {
        return;
    }
    let dt = h.last.map(|l| (now - l).as_secs_f64()).unwrap_or(0.0).min(0.5);
    h.last = Some(now);
    h.elapsed += dt * crate::research::time_scale() as f64;
    if !HOLD_END.load(Ordering::Relaxed) || h.held || SEQ_REQ.try_lock().map_or(true, |g| g.is_some()) {
        return;
    }
    let dur = {
        let mut g = DURATIONS.lock().unwrap_or_else(|e| e.into_inner());
        g.get_or_insert_with(load_durations).get(&h.path).copied()
    };
    let Some(dur) = dur else { return };
    let margin = f32::from_bits(HOLD_MARGIN.load(Ordering::Relaxed)) as f64;
    if h.elapsed >= dur - margin {
        h.held = true;
        crate::research::set_paused(true);
        blog!(
            "seq: hold scene {} at {:.2}s of {:.2}s (F5 resume, F11 next = fast-forward)",
            idx.wrapping_add(1),
            h.elapsed,
            dur
        );
    }
}
