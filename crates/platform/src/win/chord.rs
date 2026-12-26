//! Wait for the recording shortcut to be released. A submitted Ctrl event alone
//! does not establish that Windows has actually put Ctrl in the down state.
use super::{key_input, GetClipboardSequenceNumber, GetForegroundWindow, HWND, SendInput, INPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP};
use std::time::{Duration, Instant};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, MAPVK_VK_TO_VSC, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_LWIN, VK_MENU,
    VK_RCONTROL, VK_RWIN, VK_SHIFT, VK_V,
};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Key { CtrlDown, VDown, VUp, CtrlUp }
use Key::*;

trait Keyboard {
    fn down(&self, key: VIRTUAL_KEY) -> bool;
    fn target(&self) -> Result<(), &'static str>;
    fn send(&self, keys: &[Key]) -> usize;
    fn pause(&self) { std::thread::sleep(Duration::from_millis(5)); }
}

pub(super) struct Target {
    pub window: HWND,
    pub sequence: Option<u32>,
}

impl Keyboard for Target {
    fn down(&self, key: VIRTUAL_KEY) -> bool {
        unsafe { GetAsyncKeyState(key.0 as i32) < 0 }
    }

    fn target(&self) -> Result<(), &'static str> {
        if self.window.is_invalid() || unsafe { GetForegroundWindow() } != self.window {
            return Err("focus_changed");
        }
        if self.sequence.is_some_and(|seq| unsafe { GetClipboardSequenceNumber() } != seq) {
            return Err("clipboard_changed");
        }
        Ok(())
    }

    fn send(&self, keys: &[Key]) -> usize {
        let mut batch = [INPUT::default(); 3];
        for (slot, k) in batch.iter_mut().zip(keys) {
            let vk = if matches!(k, CtrlDown | CtrlUp) { VK_LCONTROL } else { VK_V };
            let flags = if matches!(k, CtrlUp | VUp) { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
            let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) };
            *slot = key_input(vk.0, scan as u16, flags);
        }
        unsafe { SendInput(&batch[..keys.len()], std::mem::size_of::<INPUT>() as i32) as usize }
    }
}

fn conflict(k: &impl Keyboard) -> bool {
    [VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN, VK_RCONTROL, VK_V].iter().any(|&v| k.down(v))
}

fn idle(k: &impl Keyboard) -> bool {
    !conflict(k) && !k.down(VK_CONTROL) && !k.down(VK_LCONTROL)
}

fn wait_idle(k: &impl Keyboard, limit: Duration) -> Result<(), &'static str> {
    let start = Instant::now();
    let mut clean = false;
    loop {
        k.target()?;
        if idle(k) {
            if clean { return Ok(()); }
            clean = true;
        } else {
            clean = false;
        }
        if start.elapsed() >= limit { return Err("shortcut_held"); }
        k.pause();
    }
}

fn dispatch(k: &impl Keyboard) -> Result<(), &'static str> {
    k.target()?;
    if !idle(k) { return Err("shortcut_held"); }
    if k.send(&[CtrlDown]) != 1 { return Err("ctrl_rejected"); }
    // No clipboard or UI Automation work while the injected Ctrl is held.
    let check = || {
        k.target()?;
        if conflict(k) { return Err("key_conflict"); }
        if !k.down(VK_LCONTROL) || !k.down(VK_CONTROL) { return Err("ctrl_not_down"); }
        Ok(())
    };
    // A hook may delay the asynchronous key-state update. Wait briefly, but
    // once a conflict is observed never retry the chord against a new target.
    let start = Instant::now();
    loop {
        match check() {
            Ok(()) => break,
            Err("ctrl_not_down") if start.elapsed() < Duration::from_millis(20) => k.pause(),
            Err(reason) => {
                k.send(&[CtrlUp]);
                return Err(reason);
            }
        }
    }
    // Keep the rest contiguous. Only release unfinished keys on partial submission.
    // Never send a second V, since the first one might already have pasted.
    match k.send(&[VDown, VUp, CtrlUp]) {
        3 => Ok(()),
        1 => { k.send(&[VUp, CtrlUp]); Err("partial_input") }
        _ => { k.send(&[CtrlUp]); Err("partial_input") }
    }
}

impl Target {
    pub fn ready(&self) -> Result<(), &'static str> { wait_idle(self, Duration::from_millis(400)) }
    pub fn paste(&self) -> Result<(), &'static str> { dispatch(self) }
    pub fn check(&self) -> Result<(), &'static str> { self.target() }
}

// Positive evidence only: a single v/V inserted at the caret or replacing a selection.
// Empty, unchanged, inaccessible and delayed editor snapshots are inconclusive.
pub(super) fn lone_v(before: &str, after: &str, intended: &str) -> bool {
    let before = before.trim_end_matches(['\n', '\r']);
    let after = after.trim_end_matches(['\n', '\r']);
    if before == after || after.is_empty() || intended.trim().eq_ignore_ascii_case("v")
        || after.len() > before.len() + 1 || after.contains(intended) {
        return false;
    }
    let prefix = before.bytes().zip(after.bytes()).take_while(|(a, b)| a == b).count();
    let suffix = before.bytes().rev().zip(after.bytes().rev()).take_while(|(a, b)| a == b).count();
    if after.len() <= before.len() && prefix + suffix >= after.len() { return false; }
    after.as_bytes().iter().enumerate().any(|(i, c)| {
        matches!(c, b'V' | b'v') && i <= prefix && after.len() - i - 1 <= suffix
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Fake {
        held: Cell<Option<VIRTUAL_KEY>>,
        release_on_pause: bool,
        ctrl_sent: Cell<bool>,
        reject: bool,
        swallowed: bool,
        interrupt: Option<&'static str>,
        accepted: Option<usize>,
        batches: RefCell<Vec<Vec<Key>>>,
    }

    impl Keyboard for Fake {
        fn down(&self, key: VIRTUAL_KEY) -> bool {
            self.held.get() == Some(key) || (self.ctrl_sent.get() && !self.swallowed && (key == VK_LCONTROL || key == VK_CONTROL))
        }
        fn target(&self) -> Result<(), &'static str> {
            if self.ctrl_sent.get() {
                if let Some(reason) = self.interrupt { return Err(reason); }
            }
            Ok(())
        }
        fn send(&self, keys: &[Key]) -> usize {
            self.batches.borrow_mut().push(keys.to_vec());
            if keys == [CtrlDown] {
                if self.reject { return 0; }
                self.ctrl_sent.set(true);
            }
            if keys[0] == VDown { return self.accepted.unwrap_or(3); }
            keys.len()
        }
        fn pause(&self) {
            if self.release_on_pause { self.held.set(None); }
            else { std::thread::sleep(Duration::from_millis(1)); }
        }
    }

    #[test]
    fn waits_for_shortcut_then_sends_once() {
        let k = Fake { held: Cell::new(Some(VK_SHIFT)), release_on_pause: true, ..Default::default() };
        wait_idle(&k, Duration::from_millis(400)).unwrap();
        dispatch(&k).unwrap();
        assert_eq!(*k.batches.borrow(), vec![vec![CtrlDown], vec![VDown, VUp, CtrlUp]]);
    }

    #[test]
    fn does_not_release_user_keys_or_type_through_shortcuts() {
        for vk in [VK_CONTROL, VK_LCONTROL, VK_RCONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN, VK_V] {
            let k = Fake { held: Cell::new(Some(vk)), ..Default::default() };
            assert_eq!(wait_idle(&k, Duration::ZERO), Err("shortcut_held"));
            assert_eq!(dispatch(&k), Err("shortcut_held"));
            assert!(k.batches.borrow().is_empty());
        }
    }

    #[test]
    fn rejected_or_swallowed_ctrl_never_sends_v() {
        let k = Fake { reject: true, ..Default::default() };
        assert_eq!(dispatch(&k), Err("ctrl_rejected"));
        assert_eq!(*k.batches.borrow(), vec![vec![CtrlDown]]);
        let k = Fake { swallowed: true, ..Default::default() };
        assert_eq!(dispatch(&k), Err("ctrl_not_down"));
        assert_eq!(*k.batches.borrow(), vec![vec![CtrlDown], vec![CtrlUp]]);
    }

    #[test]
    fn interruption_between_ctrl_and_v_releases_only_ctrl() {
        for reason in ["focus_changed", "clipboard_changed"] {
            let k = Fake { interrupt: Some(reason), ..Default::default() };
            assert_eq!(dispatch(&k), Err(reason));
            assert_eq!(*k.batches.borrow(), vec![vec![CtrlDown], vec![CtrlUp]]);
        }
    }

    #[test]
    fn partial_input_cleans_up_without_second_v() {
        for n in 0..3 {
            let k = Fake { accepted: Some(n), ..Default::default() };
            assert_eq!(dispatch(&k), Err("partial_input"));
            let cleanup = if n == 1 { vec![VUp, CtrlUp] } else { vec![CtrlUp] };
            assert_eq!(*k.batches.borrow(), vec![vec![CtrlDown], vec![VDown, VUp, CtrlUp], cleanup]);
        }
    }

    #[test]
    fn lone_v_only_flags_positive_evidence() {
        for (before, after) in [("", "V"), ("Message input", "v"), ("中文", "中V文"), ("选中文字", "v文字\r\n"), ("v", "vv")] {
            assert!(lone_v(before, after, "完整原文"));
        }
        for (before, after) in [("", ""), ("原文", ""), ("v", "v"), ("v原文", "v"), ("", "V文字"), ("", "原文V"), ("abc", "abXc")] {
            assert!(!lone_v(before, after, "完整原文"));
        }
        assert!(!lone_v("", "V", "v"));
    }
}
