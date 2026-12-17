//! Stable, keyboard-layout-independent English names for virtual-key codes.

pub fn key_name(vk: u16, e0: bool) -> std::borrow::Cow<'static, str> {
    use std::borrow::Cow::*;
    let s: &'static str = match vk {
        0x0D if e0 => "NumEnter",
        0x03 => "Cancel", 0x08 => "Backspace", 0x09 => "Tab", 0x0C => "Clear", 0x0D => "Enter",
        0x10 => "Shift", 0x11 => "Ctrl", 0x12 => "Alt", 0x13 => "Pause", 0x14 => "CapsLock",
        0x15 => "Kana", 0x17 => "Junja", 0x18 => "Final", 0x19 => "Kanji", 0x1B => "Esc",
        0x1C => "Convert", 0x1D => "NonConvert", 0x1E => "Accept", 0x1F => "ModeChange",
        0x20 => "Space", 0x21 => "PageUp", 0x22 => "PageDown", 0x23 => "End", 0x24 => "Home",
        0x25 => "Left", 0x26 => "Up", 0x27 => "Right", 0x28 => "Down", 0x29 => "Select",
        0x2A => "Print", 0x2B => "Execute", 0x2C => "PrintScreen", 0x2D => "Insert",
        0x2E => "Delete", 0x2F => "Help",
        0x30 => "0", 0x31 => "1", 0x32 => "2", 0x33 => "3", 0x34 => "4",
        0x35 => "5", 0x36 => "6", 0x37 => "7", 0x38 => "8", 0x39 => "9",
        0x41 => "A", 0x42 => "B", 0x43 => "C", 0x44 => "D", 0x45 => "E", 0x46 => "F", 0x47 => "G",
        0x48 => "H", 0x49 => "I", 0x4A => "J", 0x4B => "K", 0x4C => "L", 0x4D => "M", 0x4E => "N",
        0x4F => "O", 0x50 => "P", 0x51 => "Q", 0x52 => "R", 0x53 => "S", 0x54 => "T", 0x55 => "U",
        0x56 => "V", 0x57 => "W", 0x58 => "X", 0x59 => "Y", 0x5A => "Z",
        0x5B => "LWin", 0x5C => "RWin", 0x5D => "Menu", 0x5F => "Sleep",
        0x60 => "Num0", 0x61 => "Num1", 0x62 => "Num2", 0x63 => "Num3", 0x64 => "Num4",
        0x65 => "Num5", 0x66 => "Num6", 0x67 => "Num7", 0x68 => "Num8", 0x69 => "Num9",
        0x6A => "NumMultiply", 0x6B => "NumAdd", 0x6C => "NumSeparator", 0x6D => "NumSubtract",
        0x6E => "NumDecimal", 0x6F => "NumDivide",
        0x70 => "F1", 0x71 => "F2", 0x72 => "F3", 0x73 => "F4", 0x74 => "F5", 0x75 => "F6",
        0x76 => "F7", 0x77 => "F8", 0x78 => "F9", 0x79 => "F10", 0x7A => "F11", 0x7B => "F12",
        0x7C => "F13", 0x7D => "F14", 0x7E => "F15", 0x7F => "F16", 0x80 => "F17", 0x81 => "F18",
        0x82 => "F19", 0x83 => "F20", 0x84 => "F21", 0x85 => "F22", 0x86 => "F23", 0x87 => "F24",
        0x90 => "NumLock", 0x91 => "ScrollLock",
        0xA0 => "LShift", 0xA1 => "RShift", 0xA2 => "LCtrl", 0xA3 => "RCtrl", 0xA4 => "LAlt", 0xA5 => "RAlt",
        0xA6 => "BrowserBack", 0xA7 => "BrowserForward", 0xA8 => "BrowserRefresh", 0xA9 => "BrowserStop",
        0xAA => "BrowserSearch", 0xAB => "BrowserFavorites", 0xAC => "BrowserHome", 0xAD => "VolumeMute",
        0xAE => "VolumeDown", 0xAF => "VolumeUp", 0xB0 => "MediaNext", 0xB1 => "MediaPrev",
        0xB2 => "MediaStop", 0xB3 => "MediaPlayPause", 0xB4 => "LaunchMail", 0xB5 => "LaunchMedia",
        0xB6 => "LaunchApp1", 0xB7 => "LaunchApp2",
        0xBA => "Semicolon", 0xBB => "Equals", 0xBC => "Comma", 0xBD => "Minus", 0xBE => "Period",
        0xBF => "Slash", 0xC0 => "Backquote", 0xC1 => "AbntC1", 0xC2 => "AbntC2", 0xDB => "LBracket",
        0xDC => "Backslash", 0xDD => "RBracket", 0xDE => "Quote", 0xDF => "Oem8", 0xE2 => "Oem102",
        0xE5 => "ProcessKey", 0xE7 => "Packet", 0xF6 => "Attn", 0xF7 => "CrSel", 0xF8 => "ExSel",
        0xF9 => "EraseEOF", 0xFA => "Play", 0xFB => "Zoom", 0xFD => "PA1", 0xFE => "OemClear",
        0xFF => "None",
        _ => return Owned(format!("VK_0x{vk:02X}")),
    };
    Borrowed(s)
}

/// Raw input reports generic Shift/Ctrl/Alt; resolve them to their left/right variants.
pub fn resolve_vk(vk: u16, scancode: u16, e0: bool) -> u16 {
    match vk {
        0x10 => if scancode == 0x36 { 0xA1 } else { 0xA0 },
        0x11 => if e0 { 0xA3 } else { 0xA2 },
        0x12 => if e0 { 0xA5 } else { 0xA4 },
        v => v,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names() {
        assert_eq!(key_name(0x41, false), "A");
        assert_eq!(key_name(0x0D, true), "NumEnter");
        assert_eq!(key_name(resolve_vk(0x10, 0x36, false), false), "RShift");
        assert_eq!(key_name(resolve_vk(0x11, 0x1D, true), true), "RCtrl");
        assert_eq!(key_name(0x07, false), "VK_0x07");
    }
}
