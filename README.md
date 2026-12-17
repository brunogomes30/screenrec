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

## Install

**[Download screenrec-setup.exe](https://github.com/brunogomes30/screenrec/releases/latest)** and run
it. No admin rights are needed, and nothing else needs to be installed. A portable zip is on the
same page.

Requires Windows 10 (2004) or later; Windows 11 recommended. The installer isn't code-signed yet,
so Windows SmartScreen may warn you: click **More info → Run anyway**.

Then click the tray icon to record. Right-click it to pick the monitor, frame rate, quality and
codec, or to start with Windows.

<details>
<summary>Build from source</summary>

```powershell
git clone https://github.com/brunogomes30/screenrec
cd screenrec
cargo build --release
.\target\release\screenrec-tray.exe
```

The installer is built with [Inno Setup](https://jrsoftware.org/isinfo.php):
`ISCC installer\screenrec.iss` → `dist\`.
</details>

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
