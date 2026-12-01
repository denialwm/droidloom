//! The key code a host key event gives Android.
//!
//! Android lays out a hardware keyboard itself from evdev codes, so a key
//! normally goes by its raw code. A virtual keyboard (an on-screen keyboard,
//! `wtype`) installs a keymap of its own whose codes mean nothing to Android;
//! only its symbols are right. Editing keys, arrows and modifiers mean the
//! same in every layout, so they go by symbol, which also keeps a host
//! remapping such as Caps Lock as Escape.

use smithay_client_toolkit::seat::keyboard::Keysym;

/// The evdev code Android gets for a key with this raw code and symbol.
pub(crate) fn android_code(raw_code: u32, keysym: Keysym) -> u32 {
    layout_free_code(keysym).unwrap_or(raw_code)
}

fn layout_free_code(keysym: Keysym) -> Option<u32> {
    Some(match keysym {
        Keysym::Escape => 1,
        Keysym::BackSpace => 14,
        Keysym::Tab | Keysym::ISO_Left_Tab => 15,
        Keysym::Return => 28,
        Keysym::Control_L => 29,
        Keysym::Shift_L => 42,
        Keysym::Shift_R => 54,
        Keysym::Alt_L => 56,
        Keysym::Caps_Lock => 58,
        Keysym::Control_R => 97,
        Keysym::Alt_R | Keysym::ISO_Level3_Shift => 100,
        Keysym::Home => 102,
        Keysym::Up => 103,
        Keysym::Prior => 104,
        Keysym::Left => 105,
        Keysym::Right => 106,
        Keysym::End => 107,
        Keysym::Down => 108,
        Keysym::Next => 109,
        Keysym::Insert => 110,
        Keysym::Delete => 111,
        Keysym::Super_L => 125,
        Keysym::Super_R => 126,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_virtual_keyboards_backspace_is_backspace() {
        // phosh-osk-stub puts BackSpace on whatever code is free in its keymap.
        assert_eq!(android_code(43, Keysym::BackSpace), 14);
        assert_eq!(android_code(1, Keysym::Return), 28);
    }

    #[test]
    fn printable_keys_keep_their_raw_code() {
        // Android's own layout turns KEY_Q into the right letter.
        assert_eq!(android_code(16, Keysym::a), 16);
        assert_eq!(android_code(2, Keysym::exclam), 2);
    }

    #[test]
    fn a_remapped_caps_lock_is_escape() {
        assert_eq!(android_code(58, Keysym::Escape), 1);
    }
}
