//! Shortcut keys. A low-level keyboard hook sees keys before Windows' own shortcuts do, so KELVRA Capture can take
//! plain PrtScn and Win+PrtScn (and any other shortcut set in Settings) without changing Windows' settings. Keys
//! that are not bound pass through untouched. The hook only posts messages; captures run on the UI thread.
//!
//! The hook has three modes: normal (bound keys start actions), recording (the next key combination is reported to
//! the shortcut editor instead), and testing (a bound key reports that it arrived instead of capturing).

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::keys::{self, Action, Combo};

/// A bound shortcut fired. `wparam` is the action index (`keys::ACTIONS`).
pub const WM_APP_SNIP: u32 = WM_APP + 1;
/// The shortcut editor's recording finished. `wparam` is a packed combo, or `usize::MAX` when cancelled with Esc.
pub const WM_APP_KEYS_RECORDED: u32 = WM_APP + 4;
/// A shortcut test arrived. `wparam` is the action index.
pub const WM_APP_KEYS_TESTED: u32 = WM_APP + 5;

static HOST: AtomicIsize = AtomicIsize::new(0);
static HOOK: AtomicIsize = AtomicIsize::new(0);

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    Record,
    Test(Action),
}

struct HookState {
    bindings: Vec<(Action, Option<Combo>)>,
    mode: Mode,
    /// Keys whose press started an action, until released, so auto-repeat starts one capture.
    held: HashSet<u16>,
}

thread_local! {
    static STATE: RefCell<HookState> = RefCell::new(HookState { bindings: keys::effective(&Default::default()), mode: Mode::Normal, held: HashSet::new() });
}

pub fn set_bindings(b: Vec<(Action, Option<Combo>)>) {
    STATE.with(|s| s.borrow_mut().bindings = b);
}

/// The next key combination goes to the shortcut editor.
pub fn start_recording() {
    STATE.with(|s| s.borrow_mut().mode = Mode::Record);
}

/// The next press of `action`'s keys is reported instead of capturing.
pub fn start_test(action: Action) {
    STATE.with(|s| s.borrow_mut().mode = Mode::Test(action));
}

pub fn cancel_mode() {
    STATE.with(|s| s.borrow_mut().mode = Mode::Normal);
}

pub fn installed() -> bool {
    HOOK.load(Ordering::Relaxed) != 0
}

pub fn pack(c: &Combo) -> usize {
    c.vk as usize | (c.ctrl as usize) << 16 | (c.alt as usize) << 17 | (c.shift as usize) << 18 | (c.win as usize) << 19
}

pub fn unpack(v: usize) -> Combo {
    Combo { vk: (v & 0xFFFF) as u16, ctrl: v & 1 << 16 != 0, alt: v & 1 << 17 != 0, shift: v & 1 << 18 != 0, win: v & 1 << 19 != 0 }
}

fn down(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

fn is_modifier(vk: u16) -> bool {
    matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

/// Sends a harmless unassigned key (0xE8). Two uses: while Win is held it keeps Start from opening when Win is
/// released after Win+PrtScn, and it makes this process the last one to send input, which Windows requires before
/// it lets a background app bring its window to the front.
pub fn nudge_foreground() {
    let key = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0xE8), wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    let inputs = [key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)];
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

fn post(msg: u32, wp: usize) {
    let host = HWND(HOST.load(Ordering::Relaxed) as *mut _);
    unsafe {
        let _ = PostMessageW(Some(host), msg, WPARAM(wp), LPARAM(0));
    }
}

/// What the hook does with one key event. Pure apart from the state it is given, for tests.
#[derive(Debug, PartialEq)]
enum Outcome {
    Pass,
    Swallow,
    Fire(Action),
    Tested(Action),
    Recorded(Combo),
    RecordCancelled,
}

fn decide(st: &mut HookState, combo: Combo, is_down: bool) -> Outcome {
    let vk = combo.vk;
    if is_modifier(vk) || vk == 0xE8 {
        return Outcome::Pass;
    }
    match st.mode {
        Mode::Record => {
            if !is_down {
                // The release of the recorded key.
                return if st.held.remove(&vk) { Outcome::Swallow } else { Outcome::Pass };
            }
            st.mode = Mode::Normal;
            st.held.insert(vk);
            let plain = !combo.ctrl && !combo.alt && !combo.shift && !combo.win;
            if vk == 0x1B && plain {
                return Outcome::RecordCancelled;
            }
            Outcome::Recorded(combo)
        }
        Mode::Normal | Mode::Test(_) => {
            if !is_down {
                if st.held.remove(&vk) {
                    return Outcome::Swallow;
                }
                // Some keyboards send PrtScn as a key-up only.
                if vk == keys::VK_SNAPSHOT {
                    if let Some(a) = keys::lookup(&st.bindings, &combo) {
                        return fire(st, a);
                    }
                }
                return Outcome::Pass;
            }
            let Some(a) = keys::lookup(&st.bindings, &combo) else { return Outcome::Pass };
            if !st.held.insert(vk) {
                // Auto-repeat while held.
                return Outcome::Swallow;
            }
            fire(st, a)
        }
    }
}

fn fire(st: &mut HookState, a: Action) -> Outcome {
    if st.mode == Mode::Test(a) {
        st.mode = Mode::Normal;
        return Outcome::Tested(a);
    }
    Outcome::Fire(a)
}

unsafe extern "system" fn proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let kb = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        let msg = wp.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let combo = Combo {
            vk: kb.vkCode as u16,
            ctrl: down(VK_CONTROL),
            alt: (kb.flags.0 & LLKHF_ALTDOWN.0) != 0 || down(VK_MENU),
            shift: down(VK_SHIFT),
            win: down(VK_LWIN) || down(VK_RWIN),
        };
        let outcome = STATE.with(|s| decide(&mut s.borrow_mut(), combo, is_down));
        match outcome {
            Outcome::Pass => {}
            Outcome::Swallow => return LRESULT(1),
            Outcome::Fire(a) => {
                if combo.win {
                    nudge_foreground();
                }
                post(WM_APP_SNIP, a.index());
                // Swallowed: Windows does not also run its own shortcut for these keys.
                return LRESULT(1);
            }
            Outcome::Tested(a) => {
                if combo.win {
                    nudge_foreground();
                }
                post(WM_APP_KEYS_TESTED, a.index());
                return LRESULT(1);
            }
            Outcome::Recorded(c) => {
                if c.win {
                    nudge_foreground();
                }
                post(WM_APP_KEYS_RECORDED, pack(&c));
                return LRESULT(1);
            }
            Outcome::RecordCancelled => {
                post(WM_APP_KEYS_RECORDED, usize::MAX);
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

pub fn install(host: HWND) -> Result<(), String> {
    HOST.store(host.0 as isize, Ordering::Relaxed);
    unsafe {
        let module = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(proc), Some(module.into()), 0)
            .map_err(|e| format!("Shortcut keys could not be registered: {e}"))?;
        HOOK.store(hook.0 as isize, Ordering::Relaxed);
    }
    Ok(())
}

pub fn uninstall() {
    let raw = HOOK.swap(0, Ordering::Relaxed);
    if raw != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(raw as *mut _));
        }
    }
}

/// Whether another app has registered `combo` as a global hotkey. Tries to register it briefly; PrtScn keys are
/// skipped because Windows routes them through the hook first.
pub fn registered_elsewhere(combo: &Combo) -> bool {
    if combo.vk == keys::VK_SNAPSHOT {
        return false;
    }
    let mut mods = MOD_NOREPEAT;
    if combo.ctrl {
        mods |= MOD_CONTROL;
    }
    if combo.alt {
        mods |= MOD_ALT;
    }
    if combo.shift {
        mods |= MOD_SHIFT;
    }
    if combo.win {
        mods |= MOD_WIN;
    }
    unsafe {
        let ok = RegisterHotKey(None, 0x4B43, mods, combo.vk as u32).is_ok();
        if ok {
            let _ = UnregisterHotKey(None, 0x4B43);
        }
        !ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> HookState {
        HookState { bindings: keys::effective(&Default::default()), mode: Mode::Normal, held: HashSet::new() }
    }

    fn c(s: &str) -> Combo {
        Combo::parse(s).unwrap()
    }

    #[test]
    fn print_screen_and_win_print_screen_start_different_actions_once() {
        let mut st = state();
        assert_eq!(decide(&mut st, c("PrintScreen"), true), Outcome::Fire(Action::Region));
        // Held down: auto-repeat does not start a second capture.
        assert_eq!(decide(&mut st, c("PrintScreen"), true), Outcome::Swallow);
        assert_eq!(decide(&mut st, c("PrintScreen"), false), Outcome::Swallow);
        // Win+PrtScn is the full screen only, never the region overlay as well.
        assert_eq!(decide(&mut st, c("Win+PrintScreen"), true), Outcome::Fire(Action::Fullscreen));
        assert_eq!(decide(&mut st, c("Win+PrintScreen"), false), Outcome::Swallow);
    }

    #[test]
    fn unbound_keys_pass_through() {
        let mut st = state();
        assert_eq!(decide(&mut st, c("Alt+PrintScreen"), true), Outcome::Pass);
        assert_eq!(decide(&mut st, c("Ctrl+C"), true), Outcome::Pass);
        assert_eq!(decide(&mut st, Combo { vk: 0x11, ..Combo::default() }, true), Outcome::Pass);
    }

    #[test]
    fn a_key_up_only_print_screen_still_captures() {
        let mut st = state();
        assert_eq!(decide(&mut st, c("PrintScreen"), false), Outcome::Fire(Action::Region));
    }

    #[test]
    fn recording_takes_the_next_combination_and_esc_cancels() {
        let mut st = state();
        st.mode = Mode::Record;
        assert_eq!(decide(&mut st, Combo { vk: 0x11, ctrl: true, ..Combo::default() }, true), Outcome::Pass);
        assert_eq!(decide(&mut st, c("Ctrl+Shift+K"), true), Outcome::Recorded(c("Ctrl+Shift+K")));
        assert_eq!(decide(&mut st, c("Ctrl+Shift+K"), false), Outcome::Swallow);
        st.mode = Mode::Record;
        assert_eq!(decide(&mut st, Combo { vk: 0x1B, ..Combo::default() }, true), Outcome::RecordCancelled);
    }

    #[test]
    fn a_test_reports_instead_of_capturing() {
        let mut st = state();
        st.mode = Mode::Test(Action::Region);
        assert_eq!(decide(&mut st, c("PrintScreen"), true), Outcome::Tested(Action::Region));
        assert_eq!(decide(&mut st, c("PrintScreen"), false), Outcome::Swallow);
        assert_eq!(decide(&mut st, c("PrintScreen"), true), Outcome::Fire(Action::Region));
    }

    #[test]
    fn packed_combos_unpack_unchanged() {
        for s in ["Win+PrintScreen", "Ctrl+Alt+Shift+F9"] {
            assert_eq!(unpack(pack(&c(s))), c(s));
        }
    }
}
