//! Shortcut bindings: which keys start which action, how they are written ("Ctrl+Shift+S"), and which keys may be
//! used at all. Pure, so it is tested without a keyboard. The hook in `hook.rs` matches presses against these.

use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub enum Action {
    Region,
    Fullscreen,
    Window,
    RepeatRegion,
    Delayed,
    CaptureMenu,
    ShowTray,
    OpenLibrary,
    Freeform,
    Record,
    ColorPicker,
    Ruler,
}

pub const ACTIONS: [Action; 12] = [
    Action::Region,
    Action::Fullscreen,
    Action::Window,
    Action::Freeform,
    Action::RepeatRegion,
    Action::Delayed,
    Action::Record,
    Action::ColorPicker,
    Action::Ruler,
    Action::CaptureMenu,
    Action::ShowTray,
    Action::OpenLibrary,
];

impl Action {
    pub fn id(self) -> &'static str {
        match self {
            Action::Region => "region",
            Action::Fullscreen => "fullscreen",
            Action::Window => "window",
            Action::RepeatRegion => "repeat_region",
            Action::Delayed => "delayed",
            Action::CaptureMenu => "capture_menu",
            Action::ShowTray => "show_tray",
            Action::OpenLibrary => "open_library",
            Action::Freeform => "freeform",
            Action::Record => "record",
            Action::ColorPicker => "color_picker",
            Action::Ruler => "ruler",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Action::Region => "Capture a region",
            Action::Fullscreen => "Capture the full screen",
            Action::Window => "Capture the active window",
            Action::RepeatRegion => "Repeat the last region",
            Action::Delayed => "Capture a region in 3 seconds",
            Action::CaptureMenu => "Open the capture menu",
            Action::ShowTray => "Show recent captures",
            Action::OpenLibrary => "Open the Library",
            Action::Freeform => "Capture a freeform shape",
            Action::Record => "Start or stop recording",
            Action::ColorPicker => "Pick a colour on screen",
            Action::Ruler => "Measure on screen",
        }
    }

    pub fn index(self) -> usize {
        ACTIONS.iter().position(|a| *a == self).unwrap_or(0)
    }

    pub fn default_combo(self) -> Option<Combo> {
        match self {
            Action::Region => Some(Combo { vk: VK_SNAPSHOT, ..Combo::default() }),
            Action::Fullscreen => Some(Combo { vk: VK_SNAPSHOT, win: true, ..Combo::default() }),
            _ => None,
        }
    }
}

pub const VK_SNAPSHOT: u16 = 0x2C;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
pub struct Combo {
    pub vk: u16,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

/// Key names used in settings and on screen.
fn key_name(vk: u16) -> Option<String> {
    Some(match vk {
        0x2C => "PrintScreen".into(),
        0x13 => "Pause".into(),
        0x91 => "ScrollLock".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x24 => "Home".into(),
        0x23 => "End".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x20 => "Space".into(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => (vk as u8 as char).to_string(),
        _ => return None,
    })
}

fn key_from_name(name: &str) -> Option<u16> {
    let n = name.trim();
    let up = n.to_ascii_uppercase();
    Some(match up.as_str() {
        "PRINTSCREEN" | "PRTSCN" | "PRINT" => 0x2C,
        "PAUSE" => 0x13,
        "SCROLLLOCK" => 0x91,
        "INSERT" => 0x2D,
        "DELETE" => 0x2E,
        "HOME" => 0x24,
        "END" => 0x23,
        "PAGEUP" => 0x21,
        "PAGEDOWN" => 0x22,
        "SPACE" => 0x20,
        _ if up.len() >= 2 && up.starts_with('F') && up[1..].chars().all(|c| c.is_ascii_digit()) => {
            let n: u16 = up[1..].parse().ok()?;
            if !(1..=24).contains(&n) {
                return None;
            }
            0x6F + n
        }
        _ if up.len() == 1 && up.chars().all(|c| c.is_ascii_alphanumeric()) => up.as_bytes()[0] as u16,
        _ => return None,
    })
}

impl Combo {
    pub fn display(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".into());
        }
        if self.alt {
            parts.push("Alt".into());
        }
        if self.shift {
            parts.push("Shift".into());
        }
        if self.win {
            parts.push("Win".into());
        }
        parts.push(key_name(self.vk).unwrap_or_else(|| format!("Key {:#04X}", self.vk)));
        parts.join("+")
    }

    pub fn parse(s: &str) -> Option<Combo> {
        let mut c = Combo::default();
        let mut key = None;
        for part in s.split('+') {
            match part.trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" => c.ctrl = true,
                "alt" => c.alt = true,
                "shift" => c.shift = true,
                "win" | "windows" => c.win = true,
                "" => return None,
                other => {
                    if key.is_some() {
                        return None;
                    }
                    key = Some(key_from_name(other)?);
                }
            }
        }
        c.vk = key?;
        Some(c)
    }

    fn has_modifier(&self) -> bool {
        self.ctrl || self.alt || self.win
    }
}

/// Why a combination cannot be used, or `None` when it can. Windows' own system shortcuts (Win+V for clipboard
/// history, Win+L, Alt+Tab and the rest) and plain typing keys are refused.
pub fn rejected(c: &Combo) -> Option<&'static str> {
    if key_name(c.vk).is_none() {
        return Some("That key cannot be used for a shortcut.");
    }
    let standalone = matches!(c.vk, 0x2C | 0x13 | 0x91) || (0x7C..=0x87).contains(&c.vk);
    if !standalone && !c.has_modifier() {
        return Some("Add Ctrl, Alt or Win, so typing that key still works.");
    }
    let reserved: &[(bool, bool, bool, bool, u16)] = &[
        // (ctrl, alt, shift, win, vk)
        (false, false, false, true, b'V' as u16), // Clipboard history
        (false, false, false, true, b'L' as u16), // Lock
        (false, false, false, true, b'D' as u16),
        (false, false, false, true, b'E' as u16),
        (false, false, false, true, b'R' as u16),
        (false, false, false, true, b'I' as u16),
        (false, false, false, true, b'X' as u16),
        (false, false, true, true, b'S' as u16), // Snipping Tool's own shortcut
        (true, false, false, false, b'C' as u16),
        (true, false, false, false, b'V' as u16),
        (true, false, false, false, b'X' as u16),
        (true, false, false, false, b'Z' as u16),
        (true, false, false, false, b'Y' as u16),
        (true, false, false, false, b'A' as u16),
        (true, false, false, false, b'S' as u16),
        (true, true, false, false, 0x2E), // Ctrl+Alt+Delete
        (false, true, false, false, 0x73), // Alt+F4
    ];
    if reserved.iter().any(|&(ctrl, alt, shift, win, vk)| c.ctrl == ctrl && c.alt == alt && c.shift == shift && c.win == win && c.vk == vk) {
        if c.win && c.shift && c.vk == b'S' as u16 {
            return Some("Win+Shift+S belongs to Windows Snipping Tool. Pick another shortcut so both keep working.");
        }
        return Some("Windows or most apps already use that shortcut.");
    }
    None
}

/// The effective binding of every action: the saved choice, or the default when none was saved.
pub fn effective(saved: &BTreeMap<String, String>) -> Vec<(Action, Option<Combo>)> {
    ACTIONS
        .iter()
        .map(|a| {
            let combo = match saved.get(a.id()) {
                Some(s) if s.trim().is_empty() => None,
                Some(s) => Combo::parse(s).or_else(|| a.default_combo()),
                None => a.default_combo(),
            };
            (*a, combo)
        })
        .collect()
}

/// The action already using `combo`, other than `except`.
pub fn taken_by(saved: &BTreeMap<String, String>, combo: &Combo, except: Action) -> Option<Action> {
    effective(saved).into_iter().find(|(a, c)| *a != except && c.as_ref() == Some(combo)).map(|(a, _)| a)
}

/// The action bound to exactly these keys.
pub fn lookup(bindings: &[(Action, Option<Combo>)], combo: &Combo) -> Option<Action> {
    bindings.iter().find(|(_, c)| c.as_ref() == Some(combo)).map(|(a, _)| *a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos_round_trip_through_their_names() {
        for s in ["PrintScreen", "Win+PrintScreen", "Ctrl+Shift+S", "Ctrl+Alt+F9", "F13", "Alt+Shift+4"] {
            assert_eq!(Combo::parse(s).unwrap().display(), s);
        }
        assert_eq!(Combo::parse("ctrl + prtscn").unwrap().display(), "Ctrl+PrintScreen");
        assert!(Combo::parse("Ctrl+").is_none());
        assert!(Combo::parse("Ctrl+A+B").is_none());
    }

    #[test]
    fn defaults_are_print_screen_and_win_print_screen() {
        let b = effective(&BTreeMap::new());
        assert_eq!(b[Action::Region.index()].1.unwrap().display(), "PrintScreen");
        assert_eq!(b[Action::Fullscreen.index()].1.unwrap().display(), "Win+PrintScreen");
        assert!(b[Action::OpenLibrary.index()].1.is_none());
    }

    #[test]
    fn a_cleared_action_stays_unassigned() {
        let mut saved = BTreeMap::new();
        saved.insert("region".to_string(), String::new());
        assert!(effective(&saved)[Action::Region.index()].1.is_none());
        let print = Combo::parse("PrintScreen").unwrap();
        assert!(lookup(&effective(&saved), &print).is_none());
    }

    #[test]
    fn windows_shortcuts_and_plain_letters_are_refused() {
        assert!(rejected(&Combo::parse("Win+V").unwrap()).is_some());
        assert!(rejected(&Combo::parse("Win+Shift+S").unwrap()).is_some());
        assert!(rejected(&Combo::parse("Ctrl+C").unwrap()).is_some());
        assert!(rejected(&Combo::parse("S").unwrap()).is_some());
        assert!(rejected(&Combo::parse("PrintScreen").unwrap()).is_none());
        assert!(rejected(&Combo::parse("Ctrl+Shift+S").unwrap()).is_none());
        assert!(rejected(&Combo::parse("F13").unwrap()).is_none());
    }

    #[test]
    fn a_combination_cannot_start_two_actions() {
        let saved = BTreeMap::new();
        let print = Combo::parse("PrintScreen").unwrap();
        assert_eq!(taken_by(&saved, &print, Action::OpenLibrary), Some(Action::Region));
        assert_eq!(taken_by(&saved, &print, Action::Region), None);
    }
}
