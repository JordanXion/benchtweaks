AI written code - expect bugs, will improve later when I have time
# benchtweaks

A small mod for the FINAL FANTASY XIV benchmarks (Evercold, Dawntrail). It lets you:

- pause the benchmark, slow it down or speed it up
- fly a free camera around the scenes, with adjustable FOV
- jump between scenes, or loop one
- log every game file the benchmark loads
- load replacement files from a folder (a mini Penumbra)

It only works with the benchmark. **Do not put it in your real game folder.**

## Build

You need [Rust](https://rustup.rs) on Windows (the stable toolchain is fine).

```
git clone <this repo>
cd benchtweaks
cargo build --release
```

The result is `target/release/benchtweaks.dll`.

## Install

1. Copy `benchtweaks.dll` into the benchmark's `game` folder (next to `ffxiv_dx11.exe`) and rename it to **`winmm.dll`**.
2. Create `benchtweaks.toml` in the same folder (see below).
3. Start the benchmark from its launcher as usual.

If it loaded, a `benchtweaks.log` file appears next to the exe.

## Config

`benchtweaks.toml`, a good starting point:

```toml
hotkeys = true          # enable the keys below
freecam = true          # free camera (F7)
scene_control = true    # scene jumping / looping
title_info = true       # show speed, camera position and scene in the window title
log_paths = "paths.txt" # log every file the game loads

# Optional
freecam_fov = 60.0      # degrees
freecam_speed = 20.0    # units per second
mouse_look = "hold"     # "hold" (right mouse button), "toggle" (F4) or "off"
mouse_sensitivity = 0.003
invert_mouse_y = false
mod_dir = "C:/my_mods"  # load files from here instead of the game data, same folder layout
```

Every feature is optional. If one can't start, it is switched off and the reason is written to `benchtweaks.log`. The rest keeps working.

## Controls

| Key | Action |
|---|---|
| F5 | Pause / resume |
| F6 | Change speed (1, 0.5, 0.25, 0.1, 0.02) |
| F7 | Free camera on / off |
| F8 | Write current scene and camera info to the log |
| F9 | Loop the current scene |
| F10 | Restart the current scene |
| Shift+F10 | Previous scene |
| F11 | Next scene |
| Ctrl+1 to Ctrl+9 | Go to scene 1 to 9 |

Scene jumps fast-forward to the end of the current scene first, so they can take a few seconds.

**Free camera** (while F7 is on):

| Input | Action |
|---|---|
| W A S D | Move |
| E / Q | Up / down |
| Arrow keys, or hold right mouse | Look around |
| Shift / Ctrl | Faster / slower |
| Mouse wheel, PageUp / PageDown | Change FOV |
| Home | Reset FOV |

Notes:

- Pausing or changing speed doesn't affect the music, so audio will drift out of sync.
- The benchmark score is meaningless if you paused or changed speed during the run.

## Scripting

Instead of pressing keys, you can drop a `benchtweaks-cmd.txt` file next to the exe, one command per line. It gets picked up within a quarter second, run once, and the results go to the log.

```
pause
speed 0.5
freecam on
cam move 0 0 5     # right, up, forward
cam look 30 0      # yaw, pitch in degrees
cam fov 40
scene goto 3
dump
```

Other commands: `resume`, `freecam off`, `cam pos x y z`, `cam speed N`, `scene next|prev|restart`, `scene loop on|off`.

## Troubleshooting

- **No `benchtweaks.log`:** the DLL didn't load. Check it's named `winmm.dll` and sits next to `ffxiv_dx11.exe`.
- **A feature doesn't work:** look in `benchtweaks.log`. A new benchmark build can move the game functions the mod hooks. You can point it at the right address in `benchtweaks.toml` without rebuilding:

  ```toml
  [sigs]
  GetResourceSync = "rva:0x316800"
  ```

  `[sigs]` must come after all other settings in the file.
