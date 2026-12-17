# screenrec for agents

`screenrec.exe` records the screen, every input (keyboard, mouse, controllers) and CPU/RAM/GPU
usage on one shared clock. Every command prints **one JSON document on stdout** (`events` prints
JSON lines); progress and notes go to stderr. On failure it prints `{"ok": false, "error": "..."}`
and exits with code 1.

Binary: `target\release\screenrec.exe` (build with `cargo build --release`), or run
`cargo install --path .` once to put `screenrec` on PATH.

## Typical flow

```powershell
screenrec start --fps 30 --quality 70 --name repro    # returns as soon as it is recording
# ... drive the app / let the user work ...
screenrec status                                      # live counters (frames, fps, inputs, latest stats)
screenrec stop                                        # finalizes files, prints session.json
screenrec summary                                     # digest of the latest session
screenrec events --type key,button --from 10 --to 20 --with-frame
screenrec frame --t 12.5                              # PNG of what was on screen at t=12.5 s -> read it
```

`start` refuses to run if a recording is already active (the user may have started one from the
`screenrec-tray` icon; tray and CLI share the same state, so `status`/`stop` see it). `stop` waits (default 60 s) for files to
be finalized. A recorder killed mid-session still leaves readable files (fragmented MP4 + JSONL).

## Commands

| Command | Output |
|---|---|
| `monitors` | `{monitors:[{index, name, device, width, height, refresh_hz, primary, adapter, ...}], adapters:[...]}` |
| `start [record options] [--wait S]` | `{ok, state:"recording", pid, dir, monitor, settings, errors}` |
| `stop [--session X] [--timeout S]` | final `session.json` |
| `status` | `{recording:true, elapsed_s, video:{frames, fps_now, dropped_ticks, segment}, inputs:{events, by_type}, stats:{latest}}` or `{recording:false, latest}` |
| `record [record options]` | foreground recording (Ctrl+C / `--duration` / `screenrec stop`), then `session.json` |
| `list [--limit N]` | sessions, newest first |
| `summary [SESSION]` | inputs digest (top keys, clicks, apps used), CPU/RAM/GPU avg/p50/p95/max, video timing |
| `events [SESSION] [--type a,b] [--from S] [--to S] [--limit N] [--with-frame]` | JSON lines |
| `frame [SESSION] --t S [--out file.png]` | `{path, frame_t, content_t, width, height, ...}` |

`SESSION` is a folder path, a folder name under the root, or omitted for the latest.
Root: `%USERPROFILE%\Videos\screenrec`, or `--root DIR` / env `SCREENREC_DIR`.

Record options: `--fps 1..240` (default 30), `--quality 1..100` (default 70), `--bitrate MBPS`
(fixed VBR target instead of quality), `--codec h264|hevc`, `--monitor primary|INDEX|DISPLAYn`,
`--no-cursor`, `--stats-interval S` (min 1), `--duration S`, `--name NAME`, `--no-video`,
`--no-inputs`, `--no-stats`, `--no-gamepads`, `--no-input-overlay` (do not draw keys/clicks/pad
buttons into the video), `--no-stop-button` (no on-screen Stop pill), `--no-border` (no red corner brackets on the recorded
monitor). The Stop pill and corner brackets are excluded from capture and never appear in the video.

The user can stop any recording with the on-screen Stop button or the tray icon; `session.json`
then has `"stop_reason": "stop button"`. Frames you extract with `frame` include the input
overlay (bottom-left chips, click ripples) unless `--no-input-overlay` was used.

## Session folder

| File | Content |
|---|---|
| `session.json` | settings, monitor, adapters, state (`recording` / `completed` / `completed_with_errors`), video segments + encoder used, input counts, errors |
| `video.mp4` | H.264 in fragmented MP4 (playable even if the recorder is killed). HEVC is written as plain MP4 (Media Foundation's fragmented sink refuses HEVC). A resolution change starts `video_001.mp4`, ... |
| `frames.csv` | `segment,frame,t,content_t,video_time,new`, one row per video frame |
| `inputs.jsonl` | one event per line (below) |
| `stats.jsonl` | one sample per interval (below) |
| `status.json` | live counters while recording (deleted at stop) |

**Clock.** Every `t` is seconds since session start on QueryPerformanceCounter, the same clock for
video, inputs and stats. To find what the user saw when an event happened, take the last
`frames.csv` row with `t <= event.t` (or use `events --with-frame`, or `frame --t`).
`t` is when the frame was grabbed; `content_t` is the display time Windows targeted for those pixels
(its compositor clock, so it can be a few ms *after* `t` on high-refresh screens); `new=0` means the
screen had not changed since the previous frame.

Video starts about 1 s after the session (hardware encoder start-up; up to ~2 s on a cold start); inputs and stats start
immediately. `events --with-frame` gives `"frame": null` for events before the first frame, and
`frame --t` errors for such times. The first few frames after start-up can be late
(`dropped_ticks` counts skipped ticks).

### inputs.jsonl event types

```jsonc
{"t":1.234567,"type":"key","action":"down","key":"W","vk":87,"sc":17,"e0":false,"e1":false,"repeat":false,"dev":2}
{"t":1.240001,"type":"move","dx":3,"dy":-1,"x":1203,"y":644,"dev":1}          // raw relative motion + cursor pos
{"t":1.250000,"type":"move","abs":true,"ax":32768,"ay":16384,"virtual_desktop":true,"x":..,"y":..,"dev":3} // tablets/RDP
{"t":1.300000,"type":"button","button":"left","action":"down","x":1203,"y":644,"dev":1}  // left|right|middle|x1|x2
{"t":1.400000,"type":"wheel","axis":"v","delta":120,"x":..,"y":..,"dev":1}   // 120 = one notch; h = horizontal
{"t":1.500000,"type":"gamepad","pad":0,"pkt":1234,"buttons":4096,"lt":0,"rt":255,"lx":-120,"ly":31000,"rx":0,"ry":0}
{"t":1.600000,"type":"hid","dev":4,"data":"01ff7f..."}                           // raw HID controller report
{"t":0.000100,"type":"focus","hwnd":12345,"pid":4321,"exe":"chrome.exe","title":"...","rect":[l,t,r,b]}
{"t":0.000200,"type":"device","action":"seen","dev":1,"kind":"mouse","name":"\\\\?\\HID#VID_046D..."}
```

* `key` names are layout-independent English names (`A`, `LShift`, `NumEnter`, `F5`, `Semicolon`);
  `repeat:true` marks OS auto-repeat. Text typed is not reconstructed (layout/IME dependent).
* `x,y` are physical-pixel virtual-desktop coordinates. Subtract the monitor's `x,y` from
  `session.json` to get pixel coordinates inside the video.
* `dev:0` means **injected** input (SendInput from software, e.g. an agent or remote-control tool);
  any other number is a physical device listed in a `device` event.
* `move` events come at the mouse's polling rate (up to thousands per second). Filter with `--type`.

### stats.jsonl

```jsonc
{"t":3.0,"dt":1.0,"cpu":23.4,"cpu_utility":31.0,"cpu_cores":[...],"ram_used_mb":20111,"ram_total_mb":31940,
 "ram_pct":63.0,"commit_used_mb":..,"commit_limit_mb":..,
 "gpus":[{"name":"NVIDIA GeForce RTX 4060 Laptop GPU","luid":"0x00000000_0x000177a7","util":41.0,
          "engines":{"3D":41.0,"VideoEncode":7.5,...},"vram_used_mb":2100,"shared_used_mb":300}],
 "recorder_cpu":0.4}
```

`cpu` is busy time %; `cpu_utility` is Task Manager's frequency-scaled figure (can exceed 100).
GPU `util` is the busiest engine (Task Manager's definition). `recorder_cpu` is this recorder's own
CPU use as % of the machine. The interval is 1 s minimum: Windows rate counters are not reliable faster.

## Guarantees and limits

* Inputs are never dropped by the recorder: Raw Input queues every report for a dedicated
  high-priority thread that feeds an unbounded channel. Timestamps can be delayed by a system stall,
  never lost. Video ticks can be dropped if the GPU encoder falls behind (`dropped_ticks`).
* Windows does not deliver input to any recorder while the secure desktop is shown (UAC prompt,
  Ctrl+Alt+Del, lock screen). Input to elevated (admin) windows is only seen when screenrec itself
  runs elevated.
* Protected content (DRM video) may appear black in the video.
