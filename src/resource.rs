//! Resource hooks: path logging (log_paths) and loose-file redirection (mod_dir).
//!
//! GetResourceSync/Async are declared with the superset argument list
//! (8 / 9 integer args). Older builds (Dawntrail bench) took 6 / 7; passing the
//! extra stack slots through unchanged is harmless on Win64 because the callee
//! ignores them, and it keeps the hook correct for newer builds that added
//! `unkDebugPtr, unkDebugInt` (FFXIVClientStructs, 7.x).

use crate::{blog, log, sig};
use retour::static_detour;
use std::sync::OnceLock;

type SyncFn = unsafe extern "system" fn(u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type AsyncFn = unsafe extern "system" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type ReadFn = unsafe extern "system" fn(u64, u64, i32, u8) -> u8;
type LoaderFn = unsafe extern "system" fn(u64, u64, u8) -> u8;
type TexLocalFn = unsafe extern "system" fn(u64, u64, u64, u8) -> u8;

static_detour! {
    static GetResourceSync: unsafe extern "system" fn(u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
    static GetResourceAsync: unsafe extern "system" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
    static ReadSqPack: unsafe extern "system" fn(u64, u64, i32, u8) -> u8;
    static TexFileLoader: unsafe extern "system" fn(u64, u64, u8) -> u8;
    static MdlFileLoader: unsafe extern "system" fn(u64, u64, u8) -> u8;
}

static MOD_DIR: OnceLock<String> = OnceLock::new();
static READ_FILE: OnceLock<ReadFn> = OnceLock::new();
static LOAD_TEX_LOCAL: OnceLock<TexLocalFn> = OnceLock::new();
static LOAD_MDL_LOCAL: OnceLock<LoaderFn> = OnceLock::new();

const CRC: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC);

unsafe fn rd_u32(p: u64) -> Option<u32> {
    if p == 0 {
        None
    } else {
        Some(std::ptr::read_unaligned(p as *const u32))
    }
}

/// Returns a replacement C string if mod_dir has a loose file for `path`.
unsafe fn redirect(path: &[u8], hash_ptr: u64) -> Option<std::ffi::CString> {
    let dir = MOD_DIR.get()?;
    let path_str = std::str::from_utf8(path).ok()?;
    let new_path = std::path::Path::new(dir).join(path_str);
    if std::fs::metadata(&new_path).is_err() {
        return None;
    }
    let new_path = new_path.to_str()?.replace('\\', "/").to_lowercase();
    let cstr = std::ffi::CString::new(new_path.as_bytes()).ok()?;
    if hash_ptr != 0 {
        *(hash_ptr as *mut u32) = CRC.checksum(new_path.as_bytes());
    }
    Some(cstr)
}

unsafe fn pre(path: u64, cat: u64, rtype: u64, hash: u64, sync: bool) -> Option<std::ffi::CString> {
    if path == 0 {
        return None;
    }
    let bytes = std::ffi::CStr::from_ptr(path as *const i8).to_bytes();
    if log::paths_enabled() {
        log::record_path(bytes, rd_u32(cat), rd_u32(rtype), sync);
    }
    redirect(bytes, hash)
}

fn get_resource_sync_detour(a1: u64, cat: u64, ty: u64, hash: u64, path: u64, a6: u64, a7: u64, a8: u64) -> u64 {
    unsafe {
        match pre(path, cat, ty, hash, true) {
            Some(c) => GetResourceSync.call(a1, cat, ty, hash, c.as_ptr() as u64, a6, a7, a8),
            None => GetResourceSync.call(a1, cat, ty, hash, path, a6, a7, a8),
        }
    }
}

fn get_resource_async_detour(a1: u64, cat: u64, ty: u64, hash: u64, path: u64, a6: u64, a7: u64, a8: u64, a9: u64) -> u64 {
    unsafe {
        match pre(path, cat, ty, hash, false) {
            Some(c) => GetResourceAsync.call(a1, cat, ty, hash, c.as_ptr() as u64, a6, a7, a8, a9),
            None => GetResourceAsync.call(a1, cat, ty, hash, path, a6, a7, a8, a9),
        }
    }
}

fn read_basic_string(ptr: u64) -> String {
    let len = unsafe { *((ptr + 0x10) as *const u64) };
    if len < 16 {
        String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) }).to_string()
    } else {
        unsafe { std::ffi::CStr::from_ptr(*(ptr as *const *const i8)).to_string_lossy().to_string() }
    }
}

fn read_sqpack_detour(rm: u64, fd: u64, priority: i32, is_sync: u8) -> u8 {
    unsafe {
        if fd == 0 {
            return ReadSqPack.call(rm, fd, priority, is_sync);
        }
        let handle = *((fd + 0x50) as *const u64);
        if handle == 0 {
            return ReadSqPack.call(rm, fd, priority, is_sync);
        }
        let filename = read_basic_string(handle + 0x48);
        if !std::path::Path::new(&filename).is_absolute() {
            return ReadSqPack.call(rm, fd, priority, is_sync);
        }
        *(fd as *mut u8) = 0;
        let utf_path = filename.encode_utf16().collect::<Vec<u16>>();
        let utf_path = bytemuck::cast_slice::<u16, u8>(&utf_path);
        std::ptr::copy_nonoverlapping(utf_path.as_ptr(), (fd + 0x70) as *mut u8, utf_path.len());
        // NOTE: original benchtweaks leaks/dangles this buffer (Vec dropped immediately);
        // kept as a leaked Box here so the pointer stays valid.
        let buf: &'static mut [u8] = Box::leak(vec![0u8; 0x20 + utf_path.len() + 0x16].into_boxed_slice());
        std::ptr::copy_nonoverlapping(utf_path.as_ptr(), buf.as_mut_ptr().add(0x21), utf_path.len());
        *((fd + 0x30) as *mut u64) = buf.as_mut_ptr() as u64;
        READ_FILE.get().unwrap()(rm, fd, priority, is_sync)
    }
}

fn mdl_file_loader_detour(a1: u64, a2: u64, a3: u8) -> u8 {
    let file = read_basic_string(a1 + 0x48);
    unsafe {
        if std::path::Path::new(&file).is_absolute() {
            MdlFileLoader.call(a1, a2, a3);
            LOAD_MDL_LOCAL.get().unwrap()(a1, a2, a3)
        } else {
            MdlFileLoader.call(a1, a2, a3)
        }
    }
}

fn tex_file_loader_detour(a1: u64, a2: u64, a3: u8) -> u8 {
    let file = read_basic_string(a1 + 0x48);
    unsafe {
        if std::path::Path::new(&file).is_absolute() {
            TexFileLoader.call(a1, a2, a3);
            LOAD_TEX_LOCAL.get().unwrap()(a1, 0, a2, a3)
        } else {
            TexFileLoader.call(a1, a2, a3)
        }
    }
}

macro_rules! hook {
    ($det:ident, $ty:ty, $addr:expr, $f:expr) => {{
        let r: anyhow::Result<()> = (|| {
            let target = std::mem::transmute::<usize, $ty>($addr);
            $det.initialize(target, $f)?;
            $det.enable()?;
            Ok(())
        })();
        if let Err(e) = &r {
            blog!("hook {} failed: {e:?}", stringify!($det));
        }
        r.is_ok()
    }};
}

/// Install resource hooks. `want_log`: hook GetResource* for logging.
/// `mod_dir`: full loose-file redirection (needs all 9 functions; all-or-nothing).
pub unsafe fn install(want_log: bool, mod_dir: Option<&str>) {
    let mut mod_dir_ok = false;
    if let Some(dir) = mod_dir {
        // resolve everything first; enable nothing unless all are present
        let rs = sig::find("ReadSqPack", sig::READ_SQPACK);
        let rf = sig::find("ReadFile", sig::READ_FILE);
        let tl = sig::find("TexFileLoader", sig::TEX_FILE_LOADER);
        let ltl = sig::find("LoadTexLocal", sig::LOAD_TEX_LOCAL);
        let ml = sig::find("MdlFileLoader", sig::MDL_FILE_LOADER);
        let lml = sig::find("LoadMdlLocal", sig::LOAD_MDL_LOCAL);
        match (rs, rf, tl, ltl, ml, lml) {
            (Some(rs), Some(rf), Some(tl), Some(ltl), Some(ml), Some(lml)) => {
                READ_FILE.set(std::mem::transmute::<usize, ReadFn>(rf)).ok();
                LOAD_TEX_LOCAL.set(std::mem::transmute::<usize, TexLocalFn>(ltl)).ok();
                LOAD_MDL_LOCAL.set(std::mem::transmute::<usize, LoaderFn>(lml)).ok();
                let ok = hook!(ReadSqPack, ReadFn, rs, read_sqpack_detour)
                    && hook!(TexFileLoader, LoaderFn, tl, tex_file_loader_detour)
                    && hook!(MdlFileLoader, LoaderFn, ml, mdl_file_loader_detour);
                if ok {
                    MOD_DIR.set(dir.to_string()).ok();
                    mod_dir_ok = true;
                } else {
                    let _ = ReadSqPack.disable();
                    let _ = TexFileLoader.disable();
                    let _ = MdlFileLoader.disable();
                }
            }
            _ => blog!("mod_dir: disabled (missing signature)"),
        }
    }

    if want_log || mod_dir_ok {
        if let Some(a) = sig::find("GetResourceSync", sig::GET_RESOURCE_SYNC) {
            let _ = hook!(GetResourceSync, SyncFn, a, get_resource_sync_detour);
        }
        if let Some(a) = sig::find("GetResourceAsync", sig::GET_RESOURCE_ASYNC) {
            let _ = hook!(GetResourceAsync, AsyncFn, a, get_resource_async_detour);
        }
        blog!(
            "resource hooks: sync={} async={} mod_dir={}",
            GetResourceSync.is_enabled(),
            GetResourceAsync.is_enabled(),
            mod_dir_ok
        );
    }
}
