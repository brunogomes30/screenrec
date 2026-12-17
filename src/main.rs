//! screenrec: Windows screen recorder that also records every input and CPU/RAM/GPU usage.
//!
//! Every command prints JSON on stdout (progress and diagnostics go to stderr), so the tool can be
//! driven by people, scripts and AI agents alike. See AGENTS.md.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use screenrec::session::RecordOpts;
use screenrec::util::{self, print_json};
use screenrec::{analyze, control, displays, frame, session};
use serde_json::json;
use std::path::PathBuf;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};

#[derive(Parser)]
#[command(
    name = "screenrec",
    version,
    about = "Record the screen plus every keyboard/mouse/controller input and CPU/RAM/GPU usage.",
    long_about = "Record the screen (hardware encoded) plus every keyboard/mouse/controller input and \
CPU/RAM/GPU usage, all on one clock.\n\nAll commands print JSON to stdout. Sessions are written to \
%USERPROFILE%\\Videos\\screenrec (override with --root or SCREENREC_DIR)."
)]
struct Cli {
    /// Folder that holds session folders.
    #[arg(long, global = true)]
    root: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List monitors (use the index or device with --monitor) and GPUs.
    Monitors,
    /// Record in the foreground until Ctrl+C, --duration, or `screenrec stop`.
    Record {
        #[command(flatten)]
        opts: RecordOpts,
        /// Record into this existing folder (used by `start`).
        #[arg(long, hide = true)]
        session_dir: Option<PathBuf>,
    },
    /// Start recording in the background and return immediately (for agents and scripts).
    Start {
        #[command(flatten)]
        opts: RecordOpts,
        /// Seconds to wait for the recorder to confirm it is recording.
        #[arg(long, default_value_t = 20.0)]
        wait: f64,
    },
    /// Stop the background recording and print the final session.json.
    Stop {
        /// Session folder or name (default: the active recording).
        #[arg(long)]
        session: Option<String>,
        /// Seconds to wait for the recorder to finalize files.
        #[arg(long, default_value_t = 60.0)]
        timeout: f64,
    },
    /// Is something recording? Live counters for the active session.
    Status,
    /// List recorded sessions, newest first.
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Summarize a session: inputs, CPU/RAM/GPU distribution, video timing, apps used.
    Summary {
        /// Session folder or name (default: latest).
        session: Option<String>,
    },
    /// Print input events as JSON lines, optionally with the matching video frame.
    Events {
        /// Session folder or name (default: latest).
        session: Option<String>,
        /// Event types, comma separated: key,button,wheel,move,gamepad,hid,focus,device.
        #[arg(long = "type", value_delimiter = ',')]
        types: Vec<String>,
        /// Only events at or after this session time (seconds).
        #[arg(long)]
        from: Option<f64>,
        /// Only events at or before this session time (seconds).
        #[arg(long)]
        to: Option<f64>,
        #[arg(long, default_value_t = 1000)]
        limit: usize,
        /// Attach the video frame that was on screen at each event.
        #[arg(long)]
        with_frame: bool,
    },
    /// Save the frame that was on screen at session time --t as a PNG.
    Frame {
        /// Session folder or name (default: latest).
        session: Option<String>,
        /// Session time in seconds (same clock as inputs.jsonl / stats.jsonl).
        #[arg(long)]
        t: f64,
        /// Output PNG path (default: <session>/frame_<t>.png).
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

fn run(cli: Cli) -> Result<()> {
    let root = cli.root.clone().unwrap_or_else(control::default_root);
    match cli.cmd {
        Cmd::Monitors => {
            let (adapters, monitors) = displays::enumerate()?;
            print_json(&json!({ "monitors": monitors, "adapters": adapters }));
        }
        Cmd::Record { opts, session_dir } => {
            let (dir, opts) = match session_dir {
                Some(dir) => {
                    let opts: RecordOpts = match std::fs::read(dir.join("settings.json")) {
                        Ok(b) => serde_json::from_slice(&b).context("settings.json")?,
                        Err(_) => opts,
                    };
                    (dir, opts)
                }
                None => {
                    if let Some((pid, d)) = control::active(&root) {
                        anyhow::bail!("already recording (pid {pid}, {})", d.display());
                    }
                    std::fs::create_dir_all(&root)?;
                    let dir = session::new_session_dir(&root, opts.name.as_deref())?;
                    util::write_json_atomic(&dir.join("settings.json"), &opts)?;
                    eprintln!("[screenrec] recording to {} (Ctrl+C to stop)", dir.display());
                    (dir, opts)
                }
            };
            let s = session::record(&root, &dir, &opts, atty_stderr())?;
            print_json(&s);
        }
        Cmd::Start { opts, wait } => print_json(&control::start(&root, &opts, wait)?),
        Cmd::Stop { session, timeout } => print_json(&control::stop(&root, session.as_deref(), timeout)?),
        Cmd::Status => print_json(&control::status(&root)?),
        Cmd::List { limit } => print_json(&control::list(&root, limit)?),
        Cmd::Summary { session } => {
            let dir = control::resolve_session(&root, session.as_deref())?;
            print_json(&analyze::summary(&dir)?);
        }
        Cmd::Events { session, types, from, to, limit, with_frame } => {
            let dir = control::resolve_session(&root, session.as_deref())?;
            let (printed, matched) = analyze::events(&dir, &analyze::EventFilter { types, from, to, limit, with_frame })?;
            if matched > printed {
                eprintln!("[screenrec] printed {printed} of {matched} matching events (raise --limit or narrow --from/--to)");
            }
        }
        Cmd::Frame { session, t, out } => {
            let dir = control::resolve_session(&root, session.as_deref())?;
            print_json(&frame::extract(&dir, t, out)?);
        }
    }
    Ok(())
}

fn atty_stderr() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal()
}

fn main() {
    unsafe {
        // Physical pixels everywhere: cursor positions match video pixels.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        print_json(&json!({ "ok": false, "error": format!("{e:#}") }));
        std::process::exit(1);
    }
}
