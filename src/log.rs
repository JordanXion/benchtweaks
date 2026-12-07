//! benchtweaks.log (diagnostics) and the resource path logger.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

static DIAG: Mutex<Option<File>> = Mutex::new(None);

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn init_diag() {
    if let Ok(f) = File::create(exe_dir().join("benchtweaks.log")) {
        *DIAG.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }
}

pub fn diag(msg: &str) {
    let mut g = DIAG.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = g.as_mut() {
        let _ = writeln!(f, "{msg}");
        let _ = f.flush();
    }
}

#[macro_export]
macro_rules! blog {
    ($($t:tt)*) => { $crate::log::diag(&format!($($t)*)) };
}

// ---------------------------------------------------------------------------
// Path logger
// ---------------------------------------------------------------------------

struct PathLog {
    seen: HashSet<Box<[u8]>>,
    out: BufWriter<File>,
    start: Instant,
    last_lvb: String,
    last_cut: String,
}

static PATHS: Mutex<Option<PathLog>> = Mutex::new(None);

pub fn init_paths(file: &str) -> bool {
    let path = {
        let p = PathBuf::from(file);
        if p.is_absolute() { p } else { exe_dir().join(p) }
    };
    let f = match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => f,
        Err(e) => {
            crate::blog!("log_paths: cannot open {}: {e}", path.display());
            return false;
        }
    };
    let mut out = BufWriter::with_capacity(256 * 1024, f);
    let ver = std::fs::read_to_string(exe_dir().join("ffxivgame.ver")).unwrap_or_default();
    let _ = writeln!(
        out,
        "# benchtweaks session start; game ver '{}'; columns: ms_since_start\\tcategory(hex)\\ttype\\tsync|async\\tpath",
        ver.trim()
    );
    let _ = out.flush();
    crate::blog!("log_paths: logging to {}", path.display());
    *PATHS.lock().unwrap_or_else(|e| e.into_inner()) = Some(PathLog {
        seen: HashSet::with_capacity(1 << 16),
        out,
        start: Instant::now(),
        last_lvb: String::new(),
        last_cut: String::new(),
    });
    PATHS_ON.store(true, std::sync::atomic::Ordering::Relaxed);
    // flush from a background thread instead of per new path on the loader/game threads
    std::thread::spawn(|| loop {
        std::thread::sleep(std::time::Duration::from_millis(500));
        if let Ok(mut g) = PATHS.lock() {
            if let Some(pl) = g.as_mut() {
                let _ = pl.out.flush();
            }
        }
    });
    true
}

static PATHS_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn paths_enabled() -> bool {
    PATHS_ON.load(std::sync::atomic::Ordering::Relaxed)
}

fn fourcc(t: u32) -> String {
    let b = t.to_be_bytes();
    let s: String = b.iter().filter(|&&c| c != 0).map(|&c| c as char).collect();
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()) {
        s
    } else {
        format!("{t:08x}")
    }
}

/// Record a resource path. Cheap when already seen: one lock + one hash lookup.
pub fn record_path(path: &[u8], category: Option<u32>, rtype: Option<u32>, sync: bool) {
    let mut g = match PATHS.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let Some(pl) = g.as_mut() else { return };
    // track scene markers on every request (not only first-seen) so revisits update them
    if path.ends_with(b".lvb") && pl.last_lvb.as_bytes() != path {
        pl.last_lvb = String::from_utf8_lossy(path).into_owned();
    } else if path.ends_with(b".cutb") && pl.last_cut.as_bytes() != path {
        pl.last_cut = String::from_utf8_lossy(path).into_owned();
    }
    if pl.seen.contains(path) {
        return;
    }
    pl.seen.insert(path.into());
    let p = String::from_utf8_lossy(path);
    let ms = pl.start.elapsed().as_millis();
    let cat = category.map(|c| format!("{c:08x}")).unwrap_or_else(|| "-".into());
    let ty = rtype.map(fourcc).unwrap_or_else(|| "-".into());
    // buffered; flushed every 500 ms by the flusher thread (a crash can lose the last 500 ms)
    let _ = writeln!(pl.out, "{ms}\t{cat}\t{ty}\t{}\t{p}", if sync { "s" } else { "a" });
}

/// Most recent (first-seen) .lvb and .cutb paths, for the title/info display.
pub fn last_scene() -> (String, String) {
    PATHS
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|p| (p.last_lvb.clone(), p.last_cut.clone())))
        .unwrap_or_default()
}
