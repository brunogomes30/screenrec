---
name: screen-recorder
description: Record the Windows screen together with every keyboard/mouse/controller input and CPU/RAM/GPU usage using screenrec.exe, then inspect what happened (input events, per-moment screenshots, resource usage). Use when asked to record a session, capture a repro, measure performance while something runs, or analyse a previous recording.
---

# screen-recorder

Use `screenrec` (on PATH after `cargo install --path .`), otherwise `target\release\screenrec.exe`
in this repo (build with `cargo build --release` if missing). Full reference: `AGENTS.md` at the repo root. Every command prints JSON on stdout.

1. `screenrec monitors`: pick the monitor if the user did not say (default: primary).
2. `screenrec start --fps 30 --quality 70 --name <short-label>`: returns once recording. Tell the
   user it is recording and where (`dir`).
3. Do the work or let the user do it. `screenrec status` shows live counters.
4. `screenrec stop`: finalizes and prints `session.json`. Check `state` and `errors`.
5. Analyse:
   - `screenrec summary`: inputs digest, CPU/RAM/GPU avg/p95/max, apps in focus, video timing.
   - `screenrec events --type key,button --from A --to B --with-frame`: what was pressed when.
   - `screenrec frame --t <seconds> --out <png>`, then read the PNG to see the screen at that moment.

Rules:
- Only one recording at a time; `start` errors if one is active (`status` tells you which).
- Always `stop` what you started, even if the task fails.
- Give the user absolute paths to `video.mp4` and the session folder.
- `dev:0` in inputs means injected input (yours, if you drove the PC with SendInput); physical devices have dev >= 1.
