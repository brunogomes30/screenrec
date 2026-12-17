//! Notification-area (system tray) app: right-click the icon to start/stop recording.
#![windows_subsystem = "windows"]

fn main() {
    if let Err(e) = screenrec::tray::run() {
        screenrec::tray::fatal(&format!("{e:#}"));
    }
}
