//! benchtweaks: proxy dll (use the name winmm.dll) for the FFXIV benchmark.
//! Every feature is optional; a missing signature disables only that feature and
//! is reported in benchtweaks.log next to the exe (no message boxes).
//! Original (Dawntrail) source kept in lib.rs.orig.

use proxy_dll::proxy;
use serde::Deserialize;
use std::collections::HashMap;

pub mod input;
pub mod log;
mod research;
mod scenes;
mod resource;
pub mod sig;

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Config {
    /// Load loose files from this directory (mini Penumbra).
    pub mod_dir: Option<String>,
    /// Log every resource path requested via GetResourceSync/Async to this file
    /// (relative to the exe dir unless absolute). Deduplicated, appended.
    pub log_paths: Option<String>,
    /// EXPERIMENTAL: F5 pause, F6 speed cycle, F7 freecam toggle, F8 dump info.
    pub hotkeys: bool,
    /// EXPERIMENTAL: install the freecam hook (toggle with F7, needs hotkeys = true).
    pub freecam: bool,
    /// EXPERIMENTAL: show speed/camera/cutscene/last .lvb in the window title.
    pub title_info: bool,
    /// "factor" (default, Framework.FrameDeltaFactor) or "ticks" (PauseFrameTicksCounter).
    pub pause_method: Option<String>,
    /// EXPERIMENTAL: scene control hooks (F9 loop current, F10 restart, F11 next).
    pub scene_control: bool,
    /// Skip (fast-forward) every scene numbered below this (1-based, creation order).
    pub start_scene: u32,
    /// Loop this scene number when it ends (0 = off).
    pub loop_scene: u32,
    /// Keep reporting "still playing" after a scene ends, so the zone stays loaded.
    pub hold_scene_end: bool,
    /// Seconds before a scene's learned end at which hold_scene_end pauses (default 2.0).
    pub hold_margin: Option<f32>,
    /// Fast-forward factor used by scene next/goto/restart to reach the native scene end
    /// (default 8). Scene changes never force the sequencer mid-cutscene.
    pub skip_speed: Option<f32>,
    /// Poll benchtweaks-cmd.txt next to the exe for automation commands (default = hotkeys).
    pub commands: Option<bool>,
    /// Use the bench's own scene sequencer when found (default true); false = cutscene layer only.
    pub bench_sequencer: Option<bool>,
    /// Freecam mouse look: "hold" (right mouse button, default), "toggle" (F4), or "off".
    pub mouse_look: Option<String>,
    /// Radians per pixel (default 0.003).
    pub mouse_sensitivity: Option<f32>,
    pub invert_mouse_y: bool,
    /// Freecam vertical field of view in degrees (default 60). PageUp/PageDown, +/-, wheel, Home.
    pub freecam_fov: Option<f32>,
    /// Freecam move speed in world units per second (default 20; Shift x5, Ctrl x0.2).
    pub freecam_speed: Option<f32>,
    /// Signature overrides: name -> "rva:0x1234" or an IDA-style pattern (E8/E9 followed).
    pub sigs: HashMap<String, String>,
    /// Struct offset overrides for the experimental features, e.g.
    /// "Framework.FrameDeltaFactor" = 0x16CC
    pub offsets: HashMap<String, usize>,
}

fn get_config() -> Config {
    let path = log::exe_dir().join("benchtweaks.toml");
    match std::fs::read_to_string(&path) {
        Ok(s) => match toml::from_str::<Config>(&s) {
            Ok(c) => c,
            Err(e) => {
                blog!("config parse error in {}: {e}", path.display());
                Config::default()
            }
        },
        Err(_) => {
            blog!("no config at {}", path.display());
            Config::default()
        }
    }
}

unsafe fn install_all(config: &Config) {
    let want_log = match &config.log_paths {
        Some(p) => log::init_paths(p),
        None => false,
    };
    resource::install(want_log, config.mod_dir.as_deref());
    scenes::set_hold_margin(config.hold_margin.unwrap_or(2.0));
    scenes::set_skip_speed(config.skip_speed.unwrap_or(8.0));
    let scenes_on = config.scene_control
        && scenes::install(scenes::SceneCfg {
            start_scene: config.start_scene,
            loop_scene: config.loop_scene,
            hold_end: config.hold_scene_end,
            use_sequencer: config.bench_sequencer.unwrap_or(true),
            offsets: config.offsets.clone(),
        });
    research::install(config, scenes_on);
}

#[proxy]
fn main() {
    let Ok(current_exe) = std::env::current_exe() else { return };
    if current_exe.file_name().map_or(true, |n| n != "ffxiv_dx11.exe") {
        return;
    }
    log::init_diag();
    blog!("benchtweaks {} loaded into {}", env!("CARGO_PKG_VERSION"), current_exe.display());
    let config = get_config();
    sig::set_overrides(config.sigs.clone());
    blog!("module base {:#x}", sig::base());
    let r = std::panic::catch_unwind(|| unsafe { install_all(&config) });
    if r.is_err() {
        blog!("panic during install; some features may be inactive");
    }
    blog!("install done");
}

#[cfg(test)]
mod tests {
    #[test]
    fn config_parses() {
        let c: super::Config = toml::from_str(
            r#"
log_paths = "paths.txt"
hotkeys = true
scene_control = true
start_scene = 3
hold_scene_end = true
mouse_look = "toggle"
mouse_sensitivity = 0.002
[sigs]
GetResourceSync = "rva:0x316800"
"RenderCamera.LoadMatrix" = "none"
[offsets]
"Framework.FrameDeltaFactor" = 0x16CC
"#,
        )
        .unwrap();
        assert_eq!(c.log_paths.as_deref(), Some("paths.txt"));
        assert!(c.hotkeys && !c.freecam);
        assert!(c.scene_control && c.hold_scene_end && c.start_scene == 3 && c.loop_scene == 0);
        assert_eq!(c.mouse_look.as_deref(), Some("toggle"));
        assert_eq!(c.mouse_sensitivity, Some(0.002));
        assert_eq!(c.sigs["RenderCamera.LoadMatrix"], "none");
        assert_eq!(c.offsets["Framework.FrameDeltaFactor"], 0x16CC);
        assert!(super::sig::parse("E8 ?? ?? ?? ?? 48").unwrap().len() == 6);
    }

    #[test]
    fn dawntrail_toml_parses() {
        let c: super::Config =
            toml::from_str(include_str!("../../benchtweaks-research/dawntrail/benchtweaks.dawntrail.toml")).unwrap();
        assert!(c.scene_control && c.bench_sequencer == Some(true));
        assert_eq!(c.sigs["BenchSeq.Update"], "rva:0x278770");
        assert_eq!(c.offsets["Framework.FrameDeltaFactor"], 0x16C4);
    }

    #[inline(never)]
    fn probe(x: u64) -> u64 {
        x.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(17) ^ 0xDEAD_BEEF_1234_5678
    }

    #[test]
    fn scanner_finds_own_code() {
        // build a 24-byte pattern from this test binary's own code, wildcard two bytes
        let addr = probe as usize;
        let bytes = unsafe { std::slice::from_raw_parts(addr as *const u8, 24) };
        let pat: Vec<String> = bytes
            .iter()
            .enumerate()
            .map(|(i, b)| if i == 3 || i == 10 { "??".into() } else { format!("{b:02X}") })
            .collect();
        let pat = pat.join(" ");
        let leaked: &'static str = Box::leak(pat.into_boxed_str());
        let c2 = [super::sig::c("test", leaked)];
        let found = super::sig::find("probe", &c2);
        // first byte may be E8/E9 (unlikely); compare only when it is not
        if bytes[0] != 0xE8 && bytes[0] != 0xE9 {
            assert_eq!(found, Some(addr));
        }
        assert_eq!(probe(1), probe(1));
    }
}
