# screenrec

A small, no-fuss screen recorder for **Windows**. Click the tray icon to start, click it again to
stop. Recordings land in `Videos\screenrec` as MP4.

One native exe, no installer, no ffmpeg. Video is hardware-encoded on your GPU (NVIDIA, AMD or
Intel), so recording barely touches the CPU.

<table>
  <tr>
    <td valign="top"><img src="docs/screenshots/tray-menu.png" alt="Tray menu" width="320"></td>
    <td valign="top">
      <img src="docs/screenshots/stop-pill.png" alt="Stop button shown on screen while recording" width="300"><br><br>
      <img src="docs/toast-started.png" alt="Recording started toast" width="360"><br>
      <img src="docs/toast-saved.png" alt="Recording saved toast, with a box to rename it" width="360">
    </td>
  </tr>
</table>

## Features

- **One click** to start and stop, from the tray icon or the on-screen Stop button.
- **Never in the video**: the Stop button, red corner marks and toasts are hidden from the recording.
- **Rename when saved**: type a name in the "Recording saved" toast.
- **Shows your keys and clicks** in the video (can be turned off).
- **Crash-safe**: the MP4 stays playable even if the recorder is killed.
- **Bonus data**: every keyboard/mouse/controller input and CPU/RAM/GPU use, logged on the same
  clock as the video.

## Get it

Requires Windows 10 (2004) or later; Windows 11 recommended.

```powershell
git clone https://github.com/brunogomes30/screenrec
cd screenrec
cargo build --release
.\target\release\screenrec-tray.exe
```

Right-click the icon to pick the monitor, frame rate, quality and codec, or to start with Windows.

## Command line

Every command prints JSON, so scripts and AI agents can drive it too (see [AGENTS.md](AGENTS.md)).

```powershell
screenrec start --fps 60 --name demo   # record in the background
screenrec stop                         # finish and print the session info
screenrec record --duration 30         # or record in the foreground
screenrec frame --t 12.5               # PNG of the screen at 12.5 s
```

## License

MIT, see [LICENSE](LICENSE).
