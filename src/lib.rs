//! screenrec: Windows screen recorder that also records every input and CPU/RAM/GPU usage.
//! Shared by the `screenrec` CLI and the `screenrec-tray` notification-area app.

pub mod analyze;
pub mod clock;
pub mod control;
pub mod displays;
pub mod frame;
pub mod inputs;
pub mod keynames;
pub mod overlay;
pub mod session;
pub mod stats;
pub mod stopbutton;
pub mod toast;
pub mod tray;
pub mod util;
pub mod video;
