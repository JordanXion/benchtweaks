//! Signature scanning with candidate lists, uniqueness checks, prologue validation
//! and config overrides. Replaces skidscan so a missing/ambiguous signature only
//! disables the feature that needs it.

use crate::blog;
use std::collections::HashMap;
use std::sync::OnceLock;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

#[derive(Clone, Copy)]
pub enum Mode {
    /// benchtweaks find_sig semantics: if the match starts with E8/E9, follow the rel32.
    Follow,
    /// RIP-relative operand at match+N (instruction ends at match+N+4). Returns the
    /// address of the referenced variable (not dereferenced).
    Static(usize),
    /// The match address itself (used to read instruction operands, e.g. struct offsets).
    Raw,
    /// The start of the function containing the match (via the exe's unwind data,
    /// RtlLookupFunctionEntry; chained entries are followed to the primary function).
    Func,
}

pub struct Cand {
    pub src: &'static str,
    pub pat: &'static str,
    pub mode: Mode,
    /// Optional pattern that must match at the resolved address (prologue check).
    pub expect: Option<&'static str>,
}

pub const fn c(src: &'static str, pat: &'static str) -> Cand {
    Cand { src, pat, mode: Mode::Follow, expect: None }
}
pub const fn cx(src: &'static str, pat: &'static str, expect: &'static str) -> Cand {
    Cand { src, pat, mode: Mode::Follow, expect: Some(expect) }
}
pub const fn craw(src: &'static str, pat: &'static str) -> Cand {
    Cand { src, pat, mode: Mode::Raw, expect: None }
}
pub const fn cfunc(src: &'static str, pat: &'static str) -> Cand {
    Cand { src, pat, mode: Mode::Func, expect: None }
}
pub const fn cs(src: &'static str, pat: &'static str, off: usize) -> Cand {
    Cand { src, pat, mode: Mode::Static(off), expect: None }
}

struct Image {
    base: usize,
    size: usize,
    exec: Vec<(usize, usize)>, // (start, len) absolute
}

static IMAGE: OnceLock<Image> = OnceLock::new();
static OVERRIDES: OnceLock<HashMap<String, String>> = OnceLock::new();

pub fn set_overrides(o: HashMap<String, String>) {
    OVERRIDES.set(o).ok();
}

fn image() -> &'static Image {
    IMAGE.get_or_init(|| unsafe {
        let base = GetModuleHandleW(std::ptr::null()) as usize;
        let rd32 = |a: usize| std::ptr::read_unaligned(a as *const u32) as usize;
        let rd16 = |a: usize| std::ptr::read_unaligned(a as *const u16) as usize;
        let pe = base + rd32(base + 0x3C);
        let nsec = rd16(pe + 6);
        let optsz = rd16(pe + 20);
        let opt = pe + 24;
        let size = rd32(opt + 56);
        let mut exec = Vec::new();
        for i in 0..nsec {
            let s = opt + optsz + i * 40;
            let vsize = rd32(s + 8);
            let va = rd32(s + 12);
            let chars = rd32(s + 36) as u32;
            if chars & 0x2000_0000 != 0 {
                exec.push((base + va, vsize));
            }
        }
        Image { base, size, exec }
    })
}

pub fn base() -> usize {
    image().base
}

pub fn parse(pat: &str) -> Option<Vec<Option<u8>>> {
    pat.split_whitespace()
        .map(|t| {
            if t == "?" || t == "??" {
                Some(None)
            } else {
                u8::from_str_radix(t, 16).ok().map(Some)
            }
        })
        .collect()
}

fn matches_at(addr: usize, p: &[Option<u8>]) -> bool {
    let img = image();
    if addr < img.base || addr + p.len() > img.base + img.size {
        return false;
    }
    let bytes = unsafe { std::slice::from_raw_parts(addr as *const u8, p.len()) };
    p.iter().zip(bytes).all(|(a, b)| a.map_or(true, |a| a == *b))
}

/// Returns (first match, total count capped at 2).
fn scan(p: &[Option<u8>]) -> (Option<usize>, usize) {
    let anchor = p.iter().position(|b| b.is_some());
    let mut first = None;
    let mut count = 0;
    for &(start, len) in &image().exec {
        let hay = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        if len < p.len() {
            continue;
        }
        let last = len - p.len();
        let (ai, ab) = match anchor {
            Some(i) => (i, p[i].unwrap()),
            None => return (None, 0),
        };
        let mut i = 0;
        while i <= last {
            // fast skip to anchor byte
            match hay[i + ai..=last + ai].iter().position(|&b| b == ab) {
                None => break,
                Some(o) => i += o,
            }
            if p.iter().zip(&hay[i..i + p.len()]).all(|(a, b)| a.map_or(true, |a| a == *b)) {
                count += 1;
                if first.is_none() {
                    first = Some(start + i);
                }
                if count >= 2 {
                    return (first, count);
                }
            }
            i += 1;
        }
    }
    (first, count)
}

unsafe fn resolve_mode(m: usize, mode: Mode) -> usize {
    match mode {
        Mode::Follow => {
            let b = *(m as *const u8);
            if b == 0xE8 || b == 0xE9 {
                let rel = std::ptr::read_unaligned((m + 1) as *const i32);
                (m as isize + 5 + rel as isize) as usize
            } else {
                m
            }
        }
        Mode::Static(off) => {
            let rel = std::ptr::read_unaligned((m + off) as *const i32);
            (m as isize + off as isize + 4 + rel as isize) as usize
        }
        Mode::Raw => m,
        Mode::Func => containing_function(m).unwrap_or(0),
    }
}

/// Function start for an address inside the main module, from .pdata/.xdata.
pub fn containing_function(addr: usize) -> Option<usize> {
    use windows_sys::Win32::System::Diagnostics::Debug::RtlLookupFunctionEntry;
    unsafe {
        let mut base: u64 = 0;
        let mut rf = RtlLookupFunctionEntry(addr as u64, &mut base, std::ptr::null_mut());
        if rf.is_null() {
            return None;
        }
        // follow UNW_FLAG_CHAININFO to the primary entry
        for _ in 0..16 {
            let begin = (*rf).BeginAddress as usize;
            let unwind = (*rf).Anonymous.UnwindData as usize;
            let info = base as usize + unwind;
            let flags = *(info as *const u8) >> 3;
            if flags & 0x4 == 0 {
                return Some(base as usize + begin);
            }
            let count = *((info + 2) as *const u8) as usize;
            let chained = info + 4 + ((count + 1) & !1) * 2;
            rf = chained as *mut _;
        }
        Some(base as usize + (*rf).BeginAddress as usize)
    }
}

/// Read an instruction operand (e.g. a struct offset) at `match + off` of a Raw candidate.
pub fn find_operand(name: &str, cands: &[Cand], off: usize, size: usize) -> Option<u32> {
    let a = find(name, cands)?;
    unsafe {
        Some(match size {
            1 => *((a + off) as *const u8) as u32,
            _ => std::ptr::read_unaligned((a + off) as *const u32),
        })
    }
}

/// Resolve a named function/static. Tries config override, then candidates in order.
/// A candidate is accepted only if it matches exactly once and passes `expect`.
pub fn find(name: &str, cands: &[Cand]) -> Option<usize> {
    let base = image().base;
    if let Some(o) = OVERRIDES.get().and_then(|o| o.get(name)) {
        let o = o.trim();
        if o == "none" {
            blog!("sig {name}: disabled by override");
            return None;
        }
        if let Some(rva) = o.strip_prefix("rva:") {
            let rva = rva.trim().trim_start_matches("0x");
            match usize::from_str_radix(rva, 16) {
                Ok(r) => {
                    blog!("sig {name}: override rva {r:#x} -> {:#x}", base + r);
                    return Some(base + r);
                }
                Err(_) => blog!("sig {name}: bad rva override '{o}'"),
            }
        } else if let Some(p) = parse(o) {
            let (m, n) = scan(&p);
            if n == 1 {
                let a = unsafe { resolve_mode(m.unwrap(), Mode::Follow) };
                blog!("sig {name}: override pattern ok rva {:#x}", a - base);
                return Some(a);
            }
            blog!("sig {name}: override pattern matched {n} times, ignoring");
        }
    }
    for cand in cands {
        let Some(p) = parse(cand.pat) else {
            blog!("sig {name} [{}]: unparsable pattern", cand.src);
            continue;
        };
        let (m, n) = scan(&p);
        if n != 1 {
            blog!("sig {name} [{}]: {} matches, skipping", cand.src, if n >= 2 { "2+".to_string() } else { "0".to_string() });
            continue;
        }
        let m = m.unwrap();
        let a = unsafe { resolve_mode(m, cand.mode) };
        if a == 0 {
            blog!("sig {name} [{}]: could not resolve (no unwind entry), skipping", cand.src);
            continue;
        }
        if let Some(e) = cand.expect {
            if !matches_at(a, &parse(e).unwrap_or_default()) {
                blog!("sig {name} [{}]: target {:#x} failed prologue check, skipping", cand.src, a - base);
                continue;
            }
        }
        blog!("sig {name} [{}]: ok match rva {:#x} -> {:#x}", cand.src, m - base, a - base);
        return Some(a);
    }
    blog!("sig {name}: NOT FOUND, dependent feature disabled");
    None
}

// ---------------------------------------------------------------------------
// Candidate tables. Order = preference. Retail (2026.11.25) static results are
// recorded in benchtweaks-research/NOTES.md and tools/sigcheck/benchtweaks.sigs.
// ---------------------------------------------------------------------------

/// Common prologue of ResourceManager::GetResourceSync/Async in retail 7.x.
const RES_PROLOGUE: &str = "48 89 5C 24 ?? 48 89 6C 24 ?? 48 89 74 24 ?? 57 41 54 41 55 41 56 41 57";

pub const GET_RESOURCE_SYNC: &[Cand] = &[
    cx("CS", "E8 ?? ?? ?? ?? 48 8B C8 8B C3 F0 0F C0 81", RES_PROLOGUE),
    // original resolves to an unrelated EXD getter in retail -> guarded by prologue check
    cx("orig", "E8 ?? ?? ?? ?? 48 8B D8 8B C7", RES_PROLOGUE),
];
pub const GET_RESOURCE_ASYNC: &[Cand] = &[
    cx("CS", "E8 ?? ?? ?? 00 48 8B D8 EB ?? F0 FF 83 ?? ?? 00 00", RES_PROLOGUE),
    cx("orig", "E8 ?? ?? ?? ?? 48 8B 5C 24 ?? 48 83 C4 68", RES_PROLOGUE),
];
pub const READ_SQPACK: &[Cand] = &[
    c("orig", "40 56 41 56 48 83 EC 28 0F BE 02"),
    c("Penumbra", "40 56 41 56 48 83 EC ?? 0F BE 02"),
];
pub const READ_FILE: &[Cand] = &[
    c("orig", "48 89 5C 24 ?? 48 89 6C 24 ?? 48 89 74 24 ?? 57 41 54 41 55 41 56 41 57 48 81 EC ?? ?? ?? ?? 48 8B 05 ?? ?? ?? ?? 48 33 C4 48 89 84 24 ?? ?? ?? ?? 48 63 42 28"),
    c("Penumbra", "48 89 5C 24 ?? 48 89 6C 24 ?? 48 89 74 24 ?? 57 41 54 41 55 41 56 41 57 48 81 EC ?? ?? ?? ?? 48 8B 05 ?? ?? ?? ?? 48 33 C4 48 89 84 24 ?? ?? ?? ?? 48 63 42"),
];
pub const TEX_FILE_LOADER: &[Cand] = &[
    c("orig/Penumbra TexHandleOnLoad", "40 53 55 41 54 41 55 41 56 41 57 48 81 EC ?? ?? ?? ?? 48 8B D9"),
];
pub const LOAD_TEX_LOCAL: &[Cand] = &[
    // Penumbra LoadTexFileLocal (retail OK 0x303420). Original Dawntrail-bench sig is MISSING in retail.
    c("Penumbra", "48 89 5C 24 ?? 48 89 6C 24 ?? 48 89 74 24 ?? 48 89 7C 24 ?? 41 56 48 83 EC ?? 49 8B E8 44 88 4C 24"),
    c("orig", "48 89 5C 24 ?? 48 89 6C 24 ?? 48 89 74 24 ?? 57 48 83 EC 30 49 8B F0 44 88 4C 24 ??"),
];
pub const MDL_FILE_LOADER: &[Cand] = &[
    c("orig", "48 89 5C 24 ?? 48 89 6C 24 ?? 57 48 83 EC 20 80 3A 0B"),
    c("relaxed", "48 89 5C 24 ?? 48 89 6C 24 ?? 57 48 83 EC ?? 80 3A 0B"),
];
pub const LOAD_MDL_LOCAL: &[Cand] = &[
    c("orig", "48 89 5C 24 ?? 55 56 57 41 54 41 55 41 56 41 57 48 8D 6C 24 ?? 48 81 EC ?? ?? ?? ?? 48 8B 05 ?? ?? ?? ?? 48 33 C4 48 89 45 17 48 8B 72 18"),
    c("Penumbra", "48 89 5C 24 ?? 55 56 57 41 54 41 55 41 56 41 57 48 8D 6C 24 ?? 48 81 EC ?? ?? ?? ?? 48 8B 05 ?? ?? ?? ?? 48 33 C4 48 89 45 ?? 48 8B 72 ?? 4C 8B EA"),
];

// --- research features (UNTESTED on the benchmark) ---
pub const FRAMEWORK_INSTANCE: &[Cand] = &[cs("CS", "48 8B 1D ?? ?? ?? ?? 8B 7C 24", 3)];
pub const SCENE_CAMERA_MANAGER: &[Cand] =
    &[cs("CS", "48 8B 05 ?? ?? ?? ?? 48 83 C1 10 48 C7 40 ?? ?? ?? ?? ??", 3)];
pub const SCHEDULE_MANAGEMENT: &[Cand] = &[cs(
    "CS",
    "48 8B 0D ?? ?? ?? ?? 48 85 C9 74 0E E8 ?? ?? ?? ?? 84 C0 40 0F B6 FF 0F 44 FE 48 8B 8B ?? ?? ?? ??",
    3,
)];
pub const CALC_VIEW_MATRIX: &[Cand] = &[c(
    "Ktisis",
    "48 89 5C 24 ?? 57 48 81 EC ?? ?? ?? ?? F6 81 ?? ?? ?? ?? ?? 48 8B D9 48 89 B4 24 ?? ?? ?? ??",
)];
pub const LOAD_MATRIX: &[Cand] = &[c("Ktisis", "E8 ?? ?? ?? ?? 48 8B 17 48 8D 4D E0")];

// --- scene control (scenes.rs), UNTESTED on the bench ---
pub const CREATE_CUTSCENE: &[Cand] = &[
    c("CS callsite", "E8 ?? ?? ?? ?? 48 8B D8 48 8B 03 48 8B CB"),
    c("prologue", "48 89 5C 24 ?? 48 89 6C 24 ?? 48 89 74 24 ?? 48 89 7C 24 ?? 41 56 48 83 EC 20 41 8B E8 4C 8B F2 48 8B F9"),
];
pub const CSC_IS_PLAYING: &[Cand] = &[
    c("prologue", "40 53 48 83 EC 20 48 83 B9 ?? ?? ?? ?? 00 48 8B D9 74 ?? 48 8B 01 FF 50 ?? 84 C0 75 ?? 0F B6 43 10"),
    // body sig, version-tolerant (retail 0x18d0a10, Dawntrail bench 0x15fbf50)
    cfunc("body", "48 8B D9 74 ?? 48 8B 01 FF 50 ?? 84 C0 75 ?? 0F B6 43 10 A8 10 75 ?? A8 04 74 ?? 80 BB"),
];
pub const CSC_PLAY: &[Cand] = &[c(
    "prologue",
    "0F B6 41 10 A8 10 75 ?? 0F B6 51 11 F6 C2 01 75 ?? 24 03 C6 81 ?? ?? ?? ?? 00 0C 04",
)];
pub const CSC_STOP: &[Cand] = &[c("prologue", "F3 0F 10 0D ?? ?? ?? ?? 41 B0 01 E9 ?? ?? ?? ??")];

// --- benchmark scene sequencer (bench-only code; found in the Dawntrail bench exe) ---
// Dawntrail bench RVAs: update fn 0x278770 (called from the sequencer vfunc 0x278330),
// bench data global 0x2595188. All absent in retail. See FEATURES.md "b".
pub const SEQ_UPDATE: &[Cand] = &[
    c("DT callsite", "E8 ?? ?? ?? ?? E9 ?? ?? ?? ?? 44 8B 91 ?? ?? ?? ??"),
    c("DT prologue", "48 8B C4 55 57 41 56 41 57 48 81 EC ?? ?? ?? ?? 0F 29 70 ?? 0F 29 78 ?? 48 8B 05 ?? ?? ?? ?? 48 33 C4 48 89 84 24 ?? ?? ?? ?? F3 0F 10 35"),
    cfunc("DT body", "48 8B 05 ?? ?? ?? ?? 44 8B B0 ?? ?? ?? ?? 41 FF CE 80 BF ?? ?? ?? ?? 00"),
];
/// `mov rax,[rip+G]; mov r14d,[rax+SceneCount]; dec r14d; cmp byte [rdi+X],0` (in update fn)
pub const SEQ_BODY: &[Cand] = &[craw("DT body", "48 8B 05 ?? ?? ?? ?? 44 8B B0 ?? ?? ?? ?? 41 FF CE 80 BF ?? ?? ?? ?? 00")];
/// `mov eax,[rdi+State]; cmp eax,0Ah; ja` (state switch, 11 states)
pub const SEQ_SWITCH: &[Cand] = &[craw("DT switch", "8B 47 ?? 83 F8 0A 0F 87 ?? ?? ?? ??")];
/// `mov eax,[rdi+Index]; inc eax; mov [rdi+Index],eax; mov rbx,[rip+G]; cmp [rbx+StartScene],esi`
pub const SEQ_ADVANCE: &[Cand] = &[craw("DT advance", "8B 47 ?? FF C0 89 47 ?? 48 8B 1D ?? ?? ?? ?? 39 B3")];
/// `mov eax,[rdi+..]; mov [rbx+..],eax; mov rax,[rip+G]; cmp [rax+LoopFlag],esi; je`
pub const SEQ_LOOPFLAG: &[Cand] =
    &[craw("DT loopflag", "8B 47 ?? 89 83 ?? ?? ?? ?? 48 8B 05 ?? ?? ?? ?? 39 B0 ?? ?? ?? ?? 0F 84")];

// --- Framework offset extraction (operands read at runtime; retail + Dawntrail bench OK) ---
/// `xor r8d,r8d; cmp [rbx+PauseFrameTicksCounter],r8d; je; mov [rbx+FrameDeltaTime],r8d; xorps`
pub const FW_PAUSE_TICKS: &[Cand] =
    &[craw("tick", "45 33 C0 44 39 83 ?? ?? 00 00 74 ?? 44 89 83 ?? ?? 00 00 0F 57 D2")];
/// `movaps xmm2,xmm3; movss xmm1,[rbx+FrameDeltaFactor]`
pub const FW_DELTA_FACTOR: &[Cand] = &[craw("tick", "0F 28 D3 F3 0F 10 8B ?? ?? 00 00")];
/// `movss [rbx+RealFrameDeltaTime],xmm2; movss [rbx+FrameDeltaTime],xmm2; jbe; movss [rbx+..],xmm1`
pub const FW_REAL_DT: &[Cand] =
    &[craw("tick", "F3 0F 11 93 ?? ?? 00 00 F3 0F 11 93 ?? ?? 00 00 76 ?? F3 0F 11 8B")];
