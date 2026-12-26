use crate::volume::{OutputVolumeSnapshot, OutputVolumeValue};
use crate::{HookFn, KeyEvent, KeyKind, MicStatus, Rect, ALT, CTRL, META, MOUSE_BASE, SHIFT};
use crate::PasteReport;
mod chord;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::core::{Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eMultimedia, eRender, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    AccessibleObjectFromWindow, CUIAutomation, IAccessible, IUIAutomation, IUIAutomationElement,
    IUIAutomationTextPattern, IUIAutomationValuePattern, UIA_ComboBoxControlTypeId,
    UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_TextPatternId, UIA_ValuePatternId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_CHAR, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetMessageW, GetParent,
    GetWindowThreadProcessId,
    SetForegroundWindow, SetWindowsHookExW, TranslateMessage, GUITHREADINFO, HC_ACTION, KBDLLHOOKSTRUCT, MSG,
    MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_SYSKEYDOWN,
    WM_XBUTTONDOWN, WM_XBUTTONUP, SetTimer, UnhookWindowsHookEx, WM_TIMER,
};

/// Private commit, resident working set (bytes), and handle count for this process only.
pub fn process_memory() -> Option<(usize, usize, u32)> {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let mut counters = PROCESS_MEMORY_COUNTERS_EX { cb: size, ..Default::default() };
    let mut handles = 0;
    unsafe {
        let process = GetCurrentProcess();
        GetProcessMemoryInfo(process, std::ptr::addr_of_mut!(counters).cast(), size).ok()?;
        GetProcessHandleCount(process, &mut handles).ok()?;
    }
    Some((counters.PrivateUsage, counters.WorkingSetSize, handles))
}

/// 自己注入的事件打标记（dwExtraInfo），钩子里跳过
const MAGIC: usize = 0x564B_4559;

struct State {
    hook: Option<HookFn>,
    down: [bool; 256],
}

static STATE: Mutex<State> = Mutex::new(State { hook: None, down: [false; 256] });

const MODIFIERS: [([usize; 2], u8); 4] = [([0xA2, 0xA3], CTRL), ([0xA4, 0xA5], ALT), ([0xA0, 0xA1], SHIFT), ([0x5B, 0x5C], META)];

fn mods(down: &[bool; 256]) -> u8 {
    let mut m = 0;
    for (vks, b) in MODIFIERS {
        if vks.iter().any(|&v| down[v]) {
            m |= b;
        }
    }
    m
}

unsafe extern "system" fn ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        if k.dwExtraInfo != MAGIC && k.vkCode < 256 {
            let msg = wparam.0 as u32;
            let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let vk = k.vkCode as usize;
            let mut st = STATE.lock().unwrap();
            let repeat = pressed && st.down[vk];
            st.down[vk] = pressed;
            let is_mod = keys::modifier(k.vkCode).is_some();
            let kind = if is_mod { KeyKind::Modifier(pressed) } else if pressed { KeyKind::Down } else { KeyKind::Up };
            let chars = (kind == KeyKind::Down).then(|| {
                let c = MapVirtualKeyW(k.vkCode, MAPVK_VK_TO_CHAR) & 0x7FFF;
                char::from_u32(c).map(String::from).unwrap_or_default()
            });
            let ev = KeyEvent { kind, code: k.vkCode, mods: mods(&st.down), repeat, chars };
            if let Some(f) = st.hook.as_mut() {
                if f(&ev) {
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// 鼠标中键与侧键（XBUTTON1/2）按下、松开，按键盘事件的形式交给同一个回调；左右键与移动直接放行
unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let m = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let msg = wparam.0 as u32;
        let button = match msg {
            WM_MBUTTONDOWN | WM_MBUTTONUP => Some(2),
            WM_XBUTTONDOWN | WM_XBUTTONUP => match (m.mouseData >> 16) & 0xFFFF {
                1 => Some(3),
                2 => Some(4),
                _ => None,
            },
            _ => None,
        };
        if let Some(b) = button.filter(|_| m.dwExtraInfo != MAGIC) {
            let pressed = msg == WM_MBUTTONDOWN || msg == WM_XBUTTONDOWN;
            let mut st = STATE.lock().unwrap();
            let kind = if pressed { KeyKind::Down } else { KeyKind::Up };
            let ev = KeyEvent { kind, code: MOUSE_BASE + b, mods: mods(&st.down), repeat: false, chars: None };
            if let Some(f) = st.hook.as_mut() {
                if f(&ev) {
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

pub fn start_hook(f: HookFn) {
    start_hook_monitored(f, || 0, || {}, |_| {});
}

// The tray runs on a different thread. Only the message pump owns the HHOOK.
static RENEW_KEYBOARD: AtomicBool = AtomicBool::new(false);

pub fn renew_keyboard_listener() {
    RENEW_KEYBOARD.store(true, Ordering::Release);
}

// Only compare modifier masks on the hook's own message thread. GetAsyncKeyState
// is not yet updated inside the low-level callback. Never replay or inject keys.
#[derive(Default)]
struct ModifierCheck {
    previous: Option<(u8, u8)>,
}

impl ModifierCheck {
    fn confirmed(&mut self, tracked: u8, physical: u8, target: u8) -> bool {
        let mismatch = tracked != physical && (physical == 0 || physical == target);
        let sample = mismatch.then_some((tracked, physical));
        let confirmed = sample.is_some() && sample == self.previous;
        self.previous = sample;
        confirmed
    }
}

pub fn start_hook_monitored(
    f: HookFn,
    tap_mask: impl Fn() -> u8 + Send + 'static,
    reset: impl Fn() + Send + 'static,
    report: fn(&'static str),
) {
    STATE.lock().unwrap().hook = Some(f);
    std::thread::spawn(move || unsafe {
        let module = GetModuleHandleW(None).ok();
        let install = || SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_proc), module.map(Into::into), 0);
        let mut keyboard = install().ok();
        report(if keyboard.is_some() { "listener_ready" } else { "listener_failed" });
        let _mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module.map(Into::into), 0);
        let timer = SetTimer(None, 0, 50, None);
        if timer == 0 { report("monitor_failed"); }
        let mut check = ModifierCheck::default();
        let mut next_retry = Instant::now();
        let mut repaired = false;
        let mut renew_pending = false;
        let mut clear_when_idle = false;
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.message == WM_TIMER && msg.wParam.0 == timer {
                if RENEW_KEYBOARD.swap(false, Ordering::AcqRel) {
                    renew_pending = true;
                    next_retry = Instant::now();
                    clear_when_idle = true;
                }
                let target = tap_mask();
                let tracked = mods(&STATE.lock().unwrap().down);
                let mut physical = 0;
                if target != 0 || tracked != 0 || clear_when_idle {
                    for (vks, flag) in MODIFIERS {
                        if vks.iter().any(|&vk| GetAsyncKeyState(vk as i32) < 0) { physical |= flag; }
                    }
                }
                if physical == 0 { repaired = false; }
                let mismatch = check.confirmed(tracked, physical, target);
                if physical == 0 && (mismatch || clear_when_idle) {
                    clear_when_idle = false;
                    let mut state = STATE.lock().unwrap();
                    for (vks, _) in MODIFIERS {
                        for vk in vks { state.down[vk] = false; }
                    }
                    drop(state);
                    reset();
                    if mismatch { report("modifier_reset"); }
                }
                // A complete configured chord seen by Windows but missing from the
                // hook is evidence to renew the listener. Never trigger a late tap.
                // A quick press may be visible on only one tick. Reinstall even then
                // if no modifier reached this hook, without synthesizing a recording.
                let missed = physical != 0 && physical == target && (tracked == 0 || mismatch);
                if (renew_pending || keyboard.is_none() || (missed && !repaired)) && Instant::now() >= next_retry {
                    next_retry = Instant::now() + Duration::from_secs(2);
                    if let Ok(new) = install() {
                        if let Some(old) = keyboard.replace(new) { let _ = UnhookWindowsHookEx(old); }
                        repaired = true;
                        report(if renew_pending { "listener_renewed" } else { "listener_restored" });
                        renew_pending = false;
                    } else {
                        report("listener_retry_failed");
                    }
                }
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        report("listener_exit");
    });
}

#[cfg(test)]
#[test]
fn modifier_check_requires_a_stable_discrepancy() {
    let mut check = ModifierCheck::default();
    let target = CTRL | META | SHIFT;
    assert!(!check.confirmed(CTRL, 0, target));
    assert!(!check.confirmed(CTRL, CTRL, target));
    assert!(!check.confirmed(CTRL, 0, target));
    assert!(check.confirmed(CTRL, 0, target));
    assert!(!check.confirmed(0, target, 0));
    assert!(!check.confirmed(0, target, 0));
    assert!(!check.confirmed(0, target, target));
    assert!(check.confirmed(0, target, target));
    assert!(!check.confirmed(target, target, target));
}

fn key_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: MAGIC },
        },
    }
}

fn send(inputs: &[INPUT]) {
    if !inputs.is_empty() {
        unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    }
}

pub fn inject_key(code: u32, down: bool) {
    let flags = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
    send(&[key_input(code as u16, 0, flags)]);
}

pub(crate) fn backspace(n: usize) {
    let inputs: Vec<INPUT> = (0..n)
        .flat_map(|_| [key_input(0x08, 0, KEYBD_EVENT_FLAGS(0)), key_input(0x08, 0, KEYEVENTF_KEYUP)])
        .collect();
    send(&inputs);
}

pub fn type_text(text: &str) {
    let inputs: Vec<INPUT> = text
        .encode_utf16()
        .flat_map(|u| [key_input(0, u, KEYEVENTF_UNICODE), key_input(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)])
        .collect();
    send(&inputs);
}

pub fn paste(text: &str) {
    if !paste_verified(text, false) { copy(text); }
}

pub fn paste_keep(text: &str) {
    if !paste_verified(text, true) { copy(text); }
}

unsafe fn uia_focused_element() -> Option<IUIAutomationElement> {
    // UIA runs on the controller's worker threads. Balance COM once per thread.
    thread_local! {
        static UIA_COM: AudioCom = AudioCom(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() });
    }
    UIA_COM.with(|_| {});
    let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_ALL).ok()?;
    uia.GetFocusedElement().ok()
}

fn uia_focused_text() -> Option<String> {
    unsafe {
        let el = uia_focused_element()?;
        if el.CurrentIsPassword().ok()?.as_bool() { return None; }
        if let Ok(vp) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
            if let Ok(val) = vp.CurrentValue() {
                return Some(val.to_string());
            }
        }
        if let Ok(tp) = el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
            if let Ok(range) = tp.DocumentRange() {
                if let Ok(txt) = range.GetText(65536) {
                    return Some(txt.to_string());
                }
            }
        }
        None
    }
}

fn uia_focused_editable() -> bool {
    unsafe {
        let Some(el) = uia_focused_element() else {
            return false;
        };
        let Ok(ct) = el.CurrentControlType() else {
            return false;
        };
        if ct == UIA_EditControlTypeId {
            if let Ok(vp) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
                if let Ok(ro) = vp.CurrentIsReadOnly() {
                    return !ro.as_bool();
                }
            }
            return true;
        }
        if ct == UIA_ComboBoxControlTypeId || ct == UIA_DocumentControlTypeId {
            if let Ok(vp) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
                if let Ok(ro) = vp.CurrentIsReadOnly() {
                    return !ro.as_bool();
                }
            }
        }
        false
    }
}

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;

unsafe fn alloc_global(bytes: &[u8]) -> Option<windows::Win32::Foundation::HANDLE> {
    let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).ok()?;
    let ptr = GlobalLock(hmem);
    if ptr.is_null() {
        return None;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
    let _ = GlobalUnlock(hmem);
    Some(windows::Win32::Foundation::HANDLE(hmem.0))
}

fn get_clipboard_raw(fmt: u32) -> Option<Vec<u8>> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let mut out = None;
        if let Ok(h) = GetClipboardData(fmt) {
            if !h.is_invalid() {
                let hmem = windows::Win32::Foundation::HGLOBAL(h.0);
                let sz = GlobalSize(hmem);
                if sz > 0 {
                    let ptr = GlobalLock(hmem);
                    if !ptr.is_null() {
                        out = Some(std::slice::from_raw_parts(ptr as *const u8, sz).to_vec());
                        let _ = GlobalUnlock(hmem);
                    }
                }
            }
        }
        let _ = CloseClipboard();
        out
    }
}

/// 在单次 OpenClipboard 事务内原子写入数据与多重忽略标记：
/// - "Clipboard Viewer Ignore"（Ditto / CopyQ / KeePass 通用忽略）
/// - "ExcludeClipboardContentFromMonitorProcessing"（Windows Win+V 忽略）
/// - "CanIncludeInClipboardHistory" = 0（Windows 剪贴板历史忽略）
fn set_clipboard_stealth(fmt: u32, data: &[u8], restore_seq: Option<u32>) -> bool {
    unsafe {
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            return false;
        }
        let ok = (|| -> bool {
            if restore_seq.is_some_and(|seq| GetClipboardSequenceNumber() != seq) { return false; }
            if EmptyClipboard().is_err() {
                return false;
            }
            let Some(hdata) = alloc_global(data) else {
                return false;
            };
            if SetClipboardData(fmt, Some(hdata)).is_err() {
                return false;
            }
            // 注册并写入三大忽略标记，确保 Ditto 与 Win+V 均不记录
            for name in [
                "Clipboard Viewer Ignore\0",
                "ExcludeClipboardContentFromMonitorProcessing\0",
                "CanIncludeInClipboardHistory\0",
            ] {
                let wide: Vec<u16> = name.encode_utf16().collect();
                let cf = RegisterClipboardFormatW(PCWSTR(wide.as_ptr()));
                if cf != 0 {
                    let zero = [0u8; 4];
                    if let Some(hf) = alloc_global(&zero) {
                        let _ = SetClipboardData(cf, Some(hf));
                    }
                }
            }
            true
        })();
        let _ = CloseClipboard();
        ok
    }
}

fn verify_delivery(fg_before: HWND, before: Option<String>, text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let tail_len = chars.len().min(6);
    let tail: String = chars[chars.len().saturating_sub(tail_len)..].iter().collect();

    // 轮询最多 240ms（每 40ms 查一次）：原生控件 40ms 秒过，Electron/Chromium 异步更新无障碍树也有充足时间
    for _ in 0..6 {
        std::thread::sleep(Duration::from_millis(40));
        let fg_after = unsafe { GetForegroundWindow() };
        if !fg_before.is_invalid() && fg_after != fg_before {
            return false;
        }
        let Some(ref before_txt) = before else {
            return true;
        };
        if let Some(after_txt) = uia_focused_text() {
            // 直接检测末尾片段是否已落入目标框（免疫 "Message input" 占位符消失或选区替换导致的长度差误判）
            if !tail.is_empty() && after_txt.contains(&tail) {
                return true;
            }
            if after_txt != *before_txt && tail.is_empty() {
                return true;
            }
        }
    }
    false
}

pub fn paste_verified(text: &str, keep_clipboard: bool) -> bool {
    paste_measured(text, keep_clipboard).delivered
}

/// 失败时由控制器按用户选择保留原文，不重放快捷键，也不恢复旧剪贴板。
pub fn paste_measured(text: &str, keep: bool) -> PasteReport {
    static PASTE: Mutex<()> = Mutex::new(());
    let _guard = PASTE.lock().unwrap_or_else(|e| e.into_inner());
    let mut report = PasteReport { delivered: false, clipboard: None, fallback: false, failure: None };
    match try_paste(text, keep, &mut report) {
        Ok(()) => report.delivered = true,
        Err(reason) => report.failure = Some(reason),
    }
    report
}

fn try_paste(text: &str, keep: bool, report: &mut PasteReport) -> Result<(), &'static str> {
    let mut target = chord::Target { window: unsafe { GetForegroundWindow() }, sequence: None };
    target.ready()?;
    let before = uia_focused_text();
    target.check()?;
    let start = Instant::now();
    let saved = if keep { None } else {
        get_clipboard_raw(CF_UNICODETEXT).map(|d| (CF_UNICODETEXT, d))
            .or_else(|| get_clipboard_raw(CF_DIB).map(|d| (CF_DIB, d)))
    };
    let written = if keep {
        copy_checked(text)
    } else {
        let utf16: Vec<u8> = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        set_clipboard_stealth(CF_UNICODETEXT, &utf16, None)
    };
    report.clipboard = Some(start.elapsed());
    if !written {
        target.ready()?;
        report.fallback = true;
        return type_text_verified(text).then_some(()).ok_or("type_check_failed");
    }
    let seq = unsafe { GetClipboardSequenceNumber() };
    target.sequence = Some(seq);
    target.paste()?;
    std::thread::sleep(Duration::from_millis(60));
    target.sequence = None;
    target.check()?;
    if let Some(before) = before {
        if uia_focused_text().is_some_and(|after| chord::lone_v(&before, &after, text)) {
            return Err("lone_v");
        }
    }
    if let Some((fmt, raw)) = saved {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            if unsafe { GetClipboardSequenceNumber() } == seq {
                let _ = set_clipboard_stealth(fmt, &raw, Some(seq));
            }
        });
    }
    Ok(())
}

/// 纯 SendInput 逐字上屏并核验窗口焦点与文本完整度；若中途被抢焦点或半截截断则返回 false 供调用方写剪贴板兜底
pub fn type_text_verified(text: &str) -> bool {
    let fg_before = unsafe { GetForegroundWindow() };
    let before = uia_focused_text();
    type_text(text);
    verify_delivery(fg_before, before, text)
}

/// 当前输入焦点的插入符屏幕坐标（物理像素）：先取 Win32 caret，再取 MSAA caret（Chromium 等）
pub fn caret() -> Option<Rect> {
    unsafe {
        let fg = GetForegroundWindow();
        let tid = GetWindowThreadProcessId(fg, None);
        let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        if GetGUIThreadInfo(tid, &mut gti).is_ok() && !gti.hwndCaret.is_invalid() {
            let r = gti.rcCaret;
            let mut p = POINT { x: r.left, y: r.top };
            if (r.right - r.left) + (r.bottom - r.top) > 0 && ClientToScreen(gti.hwndCaret, &mut p).as_bool() {
                return Some(Rect {
                    x: p.x as f64, y: p.y as f64,
                    w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64, physical: true,
                });
            }
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let hwnd = if gti.hwndFocus.is_invalid() { fg } else { gti.hwndFocus };
        let mut ptr = std::ptr::null_mut();
        AccessibleObjectFromWindow(hwnd, 0xFFFF_FFF8, &IAccessible::IID, &mut ptr).ok()?;
        let acc = IAccessible::from_raw(ptr);
        let (mut x, mut y, mut w, mut h) = (0, 0, 0, 0);
        acc.accLocation(&mut x, &mut y, &mut w, &mut h, &VARIANT::from(0i32)).ok()?;
        (w + h > 0).then_some(Rect { x: x as f64, y: y as f64, w: w as f64, h: h as f64, physical: true })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FrontApp(isize);

pub fn front_app() -> Option<FrontApp> {
    let h = unsafe { GetForegroundWindow() };
    (!h.is_invalid()).then_some(FrontApp(h.0 as isize))
}

pub fn secure_input() -> bool {
    false
}

/// 严格检测焦点处是否真正接受文本输入：
/// 1. 排除桌面、任务栏、文件管理器列表；
/// 2. 有真实系统/MSAA 插入符 caret() -> true；
/// 3. UIA 焦点元素为可编辑输入框（Edit / 可写 ComboBox / 可写 Document）-> true；
/// 4. 终端/微信等自绘聊天窗口白名单 -> true；
/// 5. 其余（浏览器空白处、按钮、失焦面板等）一律返回 false，确保落盘剪贴板不丢字。
pub fn has_text_target() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return false;
        }
        let fg_cls = class_name(fg);
        if matches!(fg_cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return false;
        }
        let tid = GetWindowThreadProcessId(fg, None);
        let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let focus = if GetGUIThreadInfo(tid, &mut gti).is_ok() && !gti.hwndFocus.is_invalid() { gti.hwndFocus } else { fg };
        let mut h = focus;
        for _ in 0..8 {
            if h.is_invalid() {
                break;
            }
            if matches!(class_name(h).as_str(), "SHELLDLL_DefView" | "SysListView32" | "SysTreeView32") {
                return false;
            }
            match GetParent(h) {
                Ok(p) => h = p,
                Err(_) => break,
            }
        }
        if caret().is_some() {
            return true;
        }
        if uia_focused_editable() {
            return true;
        }
        // 自绘终端与主流自绘 IM（含新版 Qt 微信 4.0 Weixin.exe / NTQQ 等）不暴露标准 caret/UIA Edit，按类名或进程名放行
        if matches!(fg_cls.as_str(), "CASCADIA_HOSTING_WINDOW_CLASS" | "ConsoleWindowClass" | "WeChatMainWndForPC" | "ChatWnd") {
            return true;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        if let Some(pname) = process_name(pid) {
            if matches!(
                pname.as_str(),
                "weixin.exe"
                    | "wechat.exe"
                    | "wechatappex.exe"
                    | "qq.exe"
                    | "telegram.exe"
                    | "windowsterminal.exe"
                    | "feishu.exe"
                    | "lark.exe"
                    | "dingtalk.exe"
            ) {
                return true;
            }
        }
        false
    }
}

fn process_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let base = full.rsplit('\\').next()?;
        Some(base.to_ascii_lowercase())
    }
}

fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// 只写剪贴板，不发 Ctrl+V，也不恢复原内容：焦点没有输入框时把文字留在这里
pub fn copy(text: &str) {
    let _ = copy_checked(text);
}

pub fn copy_checked(text: &str) -> bool {
    arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)).is_ok()
}

impl FrontApp {
    pub fn activate(&self) {
        unsafe {
            let _ = SetForegroundWindow(HWND(self.0 as *mut _));
        }
    }
}

struct AudioCom(bool);

impl Drop for AudioCom {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

thread_local! {
    // 音量后端固定在独立 worker 线程；COM 只初始化一次，避免每个 20ms fade 帧重复增加 COM 引用计数。
    static AUDIO_COM: AudioCom = AudioCom(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() });
}

fn init_audio_com() -> bool {
    AUDIO_COM.with(|com| com.0)
}

fn audio_device(id: Option<&str>) -> Option<IMMDevice> {
    if !init_audio_com() {
        return None;
    }
    let enumerator: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()? };
    match id {
        None => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia).ok() },
        Some(id) => {
            let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())).ok() }
        }
    }
}

fn device_id(device: &IMMDevice) -> Option<String> {
    let raw = unsafe { device.GetId().ok()? };
    let id = unsafe { raw.to_string().ok() };
    unsafe { CoTaskMemFree(Some(raw.0 as *const std::ffi::c_void)) };
    id
}

fn endpoint(device: &IMMDevice) -> Option<IAudioEndpointVolume> {
    unsafe { device.Activate(CLSCTX_ALL, None).ok() }
}

fn output_snapshot(device: IMMDevice) -> Option<OutputVolumeSnapshot> {
    let device_id = device_id(&device)?;
    let endpoint = endpoint(&device)?;
    let value = unsafe { endpoint.GetMasterVolumeLevelScalar().ok()? };
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return None;
    }
    let muted = unsafe { endpoint.GetMute().ok() }.map(|v| v.as_bool());
    Some(OutputVolumeSnapshot {
        device_id,
        native_id: 0,
        muted,
        values: vec![OutputVolumeValue { element: 0, value }],
    })
}

pub(crate) fn output_volume_default() -> Option<OutputVolumeSnapshot> {
    output_snapshot(audio_device(None)?)
}

pub(crate) fn output_volume_for(original: &OutputVolumeSnapshot) -> Option<OutputVolumeSnapshot> {
    let current = output_snapshot(audio_device(Some(&original.device_id))?)?;
    current.same_device(original).then_some(current)
}

pub(crate) fn output_volume_write(
    desired: &OutputVolumeSnapshot,
    expected: &OutputVolumeSnapshot,
) -> Option<OutputVolumeSnapshot> {
    if !desired.same_device(expected) || desired.values.len() != 1 || expected.values.len() != 1 {
        return None;
    }
    let device = audio_device(Some(&expected.device_id))?;
    let current = output_snapshot(device.clone())?;
    if !current.matches(expected) {
        return None;
    }
    let endpoint = endpoint(&device)?;
    unsafe { endpoint.SetMasterVolumeLevelScalar(desired.values[0].value.clamp(0.0, 1.0), std::ptr::null()).ok()? };
    let actual = output_snapshot(device)?;
    // Endpoint 可能量化 master scalar；平台写成功后保留实际回读值，后续用它区分 VoiceKey 自己的状态与用户手调。
    let same_mute = actual.muted.is_none() || expected.muted.is_none() || actual.muted == expected.muted;
    (actual.same_device(desired) && same_mute).then_some(actual)
}

pub mod perm {
    use super::MicStatus;

    pub fn accessibility(_prompt: bool) -> bool {
        true
    }
    pub fn mic() -> MicStatus {
        MicStatus::Granted
    }
    pub fn request_mic() {}
    pub fn open_accessibility() {}
    pub fn open_mic() {
        let _ = std::process::Command::new("cmd").args(["/C", "start", "ms-settings:privacy-microphone"]).spawn();
    }
}

pub mod keys {
    use crate::{HoldKey, Special, ALT, CTRL, META, SHIFT};

    pub fn modifier(code: u32) -> Option<(u8, &'static str)> {
        Some(match code {
            0xA0 => (SHIFT, "左 Shift"),
            0xA1 => (SHIFT, "右 Shift"),
            0xA2 => (CTRL, "左 Ctrl"),
            0xA3 => (CTRL, "右 Ctrl"),
            0xA4 => (ALT, "左 Alt"),
            0xA5 => (ALT, "右 Alt"),
            0x5B => (META, "左 Win"),
            0x5C => (META, "右 Win"),
            _ => return None,
        })
    }

    pub fn special(code: u32) -> Option<Special> {
        Some(match code {
            0x1B => Special::Escape,
            0x0D => Special::Enter,
            0x09 => Special::Tab,
            0x26 => Special::Up,
            0x28 => Special::Down,
            0x31..=0x39 => Special::Digit((code - 0x30) as u8),
            _ => return None,
        })
    }

    pub fn is_function_key(code: u32) -> bool {
        (0x70..=0x87).contains(&code)
    }

    pub fn special_name(code: u32) -> Option<&'static str> {
        const F: [&str; 24] = [
            "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
            "F13", "F14", "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
        ];
        if is_function_key(code) {
            return Some(F[(code - 0x70) as usize]);
        }
        Some(match code {
            0x20 => "Space",
            0x0D => "Enter",
            0x09 => "Tab",
            0x08 => "Backspace",
            0x2E => "Delete",
            0x1B => "Esc",
            0x25 => "←",
            0x27 => "→",
            0x28 => "↓",
            0x26 => "↑",
            0x24 => "Home",
            0x23 => "End",
            0x21 => "PgUp",
            0x22 => "PgDn",
            _ => return None,
        })
    }

    pub fn hold_keys() -> &'static [HoldKey] {
        &[
            HoldKey { id: "rightAlt", code: 0xA5, name: "右 Alt" },
            HoldKey { id: "rightCtrl", code: 0xA3, name: "右 Ctrl" },
            HoldKey { id: "rightShift", code: 0xA1, name: "右 Shift" },
        ]
    }
}
