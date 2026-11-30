//! Win32 辅助函数：窗口显示/隐藏、前台窗口切换、写剪贴板、模拟粘贴。
//!
//! GPUI 在 Windows 上的 `App::hide()` 是空实现，所以窗口的显示/隐藏直接用原生 HWND 操作。

use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::Foundation::{HANDLE, HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetFocus, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_KEYUP, SendInput, SetFocus, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_RWIN, VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetWindowRect, GetWindowTextW, HWND_TOPMOST, IsWindow,
    SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOSIZE, SetForegroundWindow, SetWindowPos,
    SetWindowTextW, ShowWindow,
};
use windows::core::w;

fn hwnd(raw: isize) -> HWND {
    HWND(raw as *mut _)
}

pub fn foreground() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

/// 其他程序最近一次切到前台的窗口（不算本程序的窗口）
static LAST_OTHER_FOREGROUND: AtomicIsize = AtomicIsize::new(0);

/// 开始记录其他程序的前台窗口。弹窗钉在前台时，点弹窗粘贴要粘到用户刚才在用的那个窗口，
/// 而那时前台已经是弹窗自己了，所以要提前记下来。
/// 回调经由调用线程的消息循环送达，必须在主线程（GPUI 的消息循环所在线程）调用，只调用一次。
pub fn track_foreground() {
    use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
    use windows::Win32::UI::WindowsAndMessaging::{
        EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
    };

    unsafe extern "system" fn on_foreground(
        _: HWINEVENTHOOK,
        _: u32,
        window: HWND,
        _: i32,
        _: i32,
        _: u32,
        _: u32,
    ) {
        if !window.is_invalid() && !is_shell_window(window) {
            LAST_OTHER_FOREGROUND.store(window.0 as isize, Ordering::Relaxed);
        }
    }

    /// 任务栏、桌面、开始菜单、Alt+Tab 这类系统界面不是粘贴目标。
    /// 用户点任务栏切换程序时，前台会先短暂变成任务栏，跳过它就还是之前的程序。
    fn is_shell_window(window: HWND) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, IsWindowVisible};
        const SHELL: [&str; 9] = [
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "Progman",
            "WorkerW",
            "NotifyIconOverflowWindow",
            "TopLevelWindowForOverflowXamlIsland",
            "Windows.UI.Core.CoreWindow",
            "XamlExplorerHostIslandWindow",
            "ForegroundStaging",
        ];
        let mut buf = [0u16; 64];
        let n = unsafe { GetClassNameW(window, &mut buf) };
        let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        !unsafe { IsWindowVisible(window) }.as_bool() || SHELL.contains(&class.as_str())
    }

    // 钩子一直用到程序退出，不需要保存句柄
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() {
        crate::log_line("[foreground] ⚠ 无法监听前台窗口切换，钉住时粘贴会用弹出前的窗口".into());
    }
}

/// 其他程序最近一次的前台窗口（窗口已经关掉的话为空）
pub fn last_other_foreground() -> Option<isize> {
    let raw = LAST_OTHER_FOREGROUND.load(Ordering::Relaxed);
    (raw != 0 && unsafe { IsWindow(Some(hwnd(raw))) }.as_bool()).then_some(raw)
}

pub fn window_title(raw: isize) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd(raw), &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// 显示窗口、切到前台并设置键盘焦点。返回之后键盘焦点是否在这个窗口上。
///
/// GPUI 自己处理 WM_ACTIVATE 时不会把键盘焦点交给窗口（它的 activate() 会显式 SetFocus），
/// 我们绕开了 activate()，所以必须自己调用 SetFocus，否则按键不会发到这个窗口。
///
/// 热键、托盘、双击快捷方式唤起时我们本来就有前台权限。没有权限时（比如被后台的安装程序启动），
/// Windows 只让窗口在任务栏闪烁，窗口显示出来却收不到按键、按 Esc 也关不掉。
/// 这时先发一个不对应任何功能的占位键：最后一次输入来自本进程，就有了切前台的权限。
pub fn show_and_focus(raw: isize) -> bool {
    unsafe {
        let _ = ShowWindow(hwnd(raw), SW_SHOW);
        if !SetForegroundWindow(hwnd(raw)).as_bool() || foreground() != raw {
            send_mask_key();
            let _ = SetForegroundWindow(hwnd(raw));
            if foreground() != raw {
                crate::log_line("[show] ⚠ 没能切到前台".into());
            }
        }
        let _ = SetFocus(Some(hwnd(raw)));
        GetFocus().0 as isize == raw
    }
}

/// 把焦点还给其他程序的窗口（只切前台，不改变它的显示状态）
pub fn focus(raw: isize) {
    unsafe {
        let _ = SetForegroundWindow(hwnd(raw));
    }
}

/// 把窗口 `raw` 设成和 `like` 一样大（不移动、不改变层级）
pub fn copy_size(raw: isize, like: isize) {
    use windows::Win32::UI::WindowsAndMessaging::{SWP_NOMOVE, SWP_NOZORDER};
    let mut rect = RECT::default();
    unsafe {
        if GetWindowRect(hwnd(like), &mut rect).is_err() {
            return;
        }
        let _ = SetWindowPos(
            hwnd(raw),
            None,
            0,
            0,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// 不在任务栏上显示按钮（和弹窗一样）。要在窗口显示之前调用
pub fn set_tool_window(raw: isize) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, SetWindowLongPtrW, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    };
    unsafe {
        let style = GetWindowLongPtrW(hwnd(raw), GWL_EXSTYLE);
        let style = (style | WS_EX_TOOLWINDOW.0 as isize) & !(WS_EX_APPWINDOW.0 as isize);
        SetWindowLongPtrW(hwnd(raw), GWL_EXSTYLE, style);
    }
}

/// 给无边框的弹窗加上可以拖动改变大小的边框。
/// GPUI 的 PopUp 窗口没有 WS_THICKFRAME，只能靠自己加；加了之后左、右、下三边的调整区域由
/// 系统提供（在窗口外侧，看不见），上边由 GPUI 的命中测试提供（需要 `is_resizable: true`）。
pub fn make_resizable(raw: isize) {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_STYLE, GetWindowLongPtrW, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOZORDER,
        SetWindowLongPtrW, WS_THICKFRAME,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClientRect, PostMessageW, SPI_SETNONCLIENTMETRICS, WM_SETTINGCHANGE,
    };
    unsafe {
        let mut before = RECT::default();
        let _ = GetClientRect(hwnd(raw), &mut before);
        let style = GetWindowLongPtrW(hwnd(raw), GWL_STYLE);
        SetWindowLongPtrW(hwnd(raw), GWL_STYLE, style | WS_THICKFRAME.0 as isize);
        let _ = SetWindowPos(
            hwnd(raw),
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        // 边框占掉了一部分客户区：把窗口加大，让内容区保持创建时的大小
        let (mut window, mut after) = (RECT::default(), RECT::default());
        if GetWindowRect(hwnd(raw), &mut window).is_ok()
            && GetClientRect(hwnd(raw), &mut after).is_ok()
        {
            let w = window.right - window.left + (before.right - after.right);
            let h = window.bottom - window.top + (before.bottom - after.bottom);
            let _ = SetWindowPos(
                hwnd(raw),
                None,
                0,
                0,
                w,
                h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        // GPUI 只在创建窗口、DPI 变化、系统设置变化时重新计算边框宽度（最小尺寸要加上它）。
        // 发一条"非客户区尺寸变了"的设置变化消息，让它按新的边框重新算
        let _ = PostMessageW(
            Some(hwnd(raw)),
            WM_SETTINGCHANGE,
            WPARAM(SPI_SETNONCLIENTMETRICS.0 as usize),
            LPARAM(0),
        );
    }
}

/// 客户区大小（逻辑像素，按窗口所在显示器的缩放换算）
pub fn client_logical_size(raw: isize) -> Option<(f32, f32)> {
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd(raw), &mut rect) }.ok()?;
    let scale = unsafe { GetDpiForWindow(hwnd(raw)) }.max(96) as f32 / 96.0;
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    (w > 0 && h > 0).then(|| (w as f32 / scale, h as f32 / scale))
}

/// 把窗口的客户区设成指定的逻辑大小（边框另算），不移动
pub fn set_client_logical_size(raw: isize, w: f32, h: f32) {
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, SWP_NOMOVE, SWP_NOZORDER};
    let (mut window, mut client) = (RECT::default(), RECT::default());
    unsafe {
        if GetWindowRect(hwnd(raw), &mut window).is_err()
            || GetClientRect(hwnd(raw), &mut client).is_err()
        {
            return;
        }
        let scale = GetDpiForWindow(hwnd(raw)).max(96) as f32 / 96.0;
        let frame_w = (window.right - window.left) - client.right;
        let frame_h = (window.bottom - window.top) - client.bottom;
        let _ = SetWindowPos(
            hwnd(raw),
            None,
            0,
            0,
            (w * scale).round() as i32 + frame_w,
            (h * scale).round() as i32 + frame_h,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

pub fn hide(raw: isize) {
    unsafe {
        let _ = ShowWindow(hwnd(raw), SW_HIDE);
    }
}

pub fn set_title(raw: isize, title: &str) {
    unsafe {
        let _ = SetWindowTextW(hwnd(raw), &windows::core::HSTRING::from(title));
    }
}

/// Windows 11 圆角（无边框弹窗默认是直角）
pub fn round_corners(raw: isize) {
    let pref = DWMWCP_ROUND;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd(raw),
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const _ as *const _,
            std::mem::size_of_val(&pref) as u32,
        );
    }
}

/// 窗口左上角的屏幕坐标
pub fn window_pos(raw: isize) -> Option<(i32, i32)> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd(raw), &mut rect) }.ok()?;
    Some((rect.left, rect.top))
}

/// 让窗口 `raw` 的中心和 `over` 的中心重合时，`raw` 左上角的位置
pub fn pos_centered_over(raw: isize, over: isize) -> Option<(i32, i32)> {
    let (mut own, mut other) = (RECT::default(), RECT::default());
    unsafe {
        GetWindowRect(hwnd(raw), &mut own).ok()?;
        GetWindowRect(hwnd(over), &mut other).ok()?;
    }
    let (w, h) = (own.right - own.left, own.bottom - own.top);
    Some((
        (other.left + other.right) / 2 - w / 2,
        (other.top + other.bottom) / 2 - h / 2,
    ))
}

pub fn move_to(raw: isize, (x, y): (i32, i32)) {
    unsafe {
        let _ = SetWindowPos(
            hwnd(raw),
            Some(HWND_TOPMOST),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// 这个点（窗口左上角附近）是否还在某块显示器上（显示器可能被拔掉了）
pub fn is_on_screen((x, y): (i32, i32)) -> bool {
    let probe = POINT {
        x: x + 40,
        y: y + 20,
    };
    !unsafe { MonitorFromPoint(probe, MONITOR_DEFAULTTONULL) }.is_invalid()
}

/// 把窗口放到鼠标所在显示器工作区的水平居中、垂直偏上（约 1/4 处）
pub fn center_on_cursor_monitor(raw: isize) {
    unsafe {
        let mut cursor = POINT::default();
        if GetCursorPos(&mut cursor).is_err() {
            return;
        }
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd(raw), &mut rect).is_err() {
            return;
        }
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let work = info.rcWork;
        let x = work.left + (work.right - work.left - w) / 2;
        let y = work.top + ((work.bottom - work.top - h) as f32 * 0.28) as i32;
        let _ = SetWindowPos(
            hwnd(raw),
            Some(HWND_TOPMOST),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

#[derive(Debug)]
pub struct PasteReport {
    /// 目标窗口成为前台所花的时间
    pub focus_ms: f64,
    /// 是否成功切回目标窗口
    pub focused: bool,
    pub target_title: String,
}

/// 切回之前的前台窗口并模拟 Ctrl+V。
pub fn restore_and_paste(target: isize) -> PasteReport {
    let t0 = Instant::now();
    let title = window_title(target);
    let valid = unsafe { IsWindow(Some(hwnd(target))) }.as_bool();
    if !valid {
        return PasteReport {
            focus_ms: 0.0,
            focused: false,
            target_title: title,
        };
    }

    unsafe {
        let _ = SetForegroundWindow(hwnd(target));
    }
    let deadline = t0 + Duration::from_millis(300);
    let mut focused = false;
    while Instant::now() < deadline {
        if foreground() == target {
            focused = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let focus_ms = t0.elapsed().as_secs_f64() * 1000.0;

    if focused {
        send_ctrl_v();
    }
    PasteReport {
        focus_ms,
        focused,
        target_title: title,
    }
}

fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 粘贴片段后把光标移回 `{cursor}` 的位置：按 `n` 次 ←
pub fn send_left(n: usize) {
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_LEFT;
    let inputs: Vec<INPUT> = (0..n.min(2000))
        .flat_map(|_| [key(VK_LEFT, false), key(VK_LEFT, true)])
        .collect();
    if !inputs.is_empty() {
        unsafe {
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

/// 本地时间（片段里的 `{date}` `{time}`）
pub fn local_time() -> tessel_core::template::LocalTime {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    tessel_core::template::LocalTime {
        year: t.wYear,
        month: t.wMonth as u8,
        day: t.wDay as u8,
        hour: t.wHour as u8,
        minute: t.wMinute as u8,
        weekday: t.wDayOfWeek as u8,
    }
}

/// 队列热键的粘贴：用户可能还按着热键的修饰键（Alt、Shift…），直接发 Ctrl+V 目标程序收到的是
/// Ctrl+Alt+Shift+V。所以在同一批输入里：先松开还按着的修饰键 → Ctrl+V（片段再按 ← 把光标移回
/// `{cursor}`）→ 把修饰键按回去 → 一个占位键。
///
/// - 不用等用户松手，按下热键就粘贴；
/// - 修饰键按回去之后，用户按住不放再按一次热键，还能接着粘贴下一条；
/// - 占位键让用户之后松开修饰键时，系统不会当成"单独按了 Alt"（激活菜单栏）、"单独按了 Win"
///   （打开开始菜单）、"单独按了 Shift"（输入法切换中英文）或 Alt+Shift（切换键盘布局）。
///
/// SendInput 一批输入不会和用户的真实按键交错。
pub fn send_paste_over_held_modifiers(cursor_back: usize) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        KEYEVENTF_EXTENDEDKEY, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_RCONTROL, VK_RMENU,
        VK_RSHIFT,
    };
    // 右 Ctrl / 右 Alt / Win 是扩展键，按回去时要带上扩展标志，否则系统当成左边那个
    let mods = [
        (VK_LCONTROL, false),
        (VK_RCONTROL, true),
        (VK_LMENU, false),
        (VK_RMENU, true),
        (VK_LSHIFT, false),
        (VK_RSHIFT, false),
        (VK_LWIN, true),
        (VK_RWIN, true),
    ];
    let held: Vec<(VIRTUAL_KEY, bool)> = mods
        .into_iter()
        .filter(|(vk, _)| unsafe { GetAsyncKeyState(vk.0 as i32) } as u16 & 0x8000 != 0)
        .collect();
    let with_ext = |vk: VIRTUAL_KEY, ext: bool, up: bool| {
        let mut input = key(vk, up);
        if ext {
            unsafe { input.Anonymous.ki.dwFlags |= KEYEVENTF_EXTENDEDKEY };
        }
        input
    };
    let mut inputs: Vec<INPUT> = held
        .iter()
        .map(|&(vk, ext)| with_ext(vk, ext, true))
        .collect();
    inputs.extend([
        key(VK_CONTROL, false),
        key(VK_V, false),
        key(VK_V, true),
        key(VK_CONTROL, true),
    ]);
    for _ in 0..cursor_back.min(2000) {
        inputs.extend([key(VK_LEFT, false), key(VK_LEFT, true)]);
    }
    inputs.extend(held.iter().map(|&(vk, ext)| with_ext(vk, ext, false)));
    if !held.is_empty() {
        let mask = VIRTUAL_KEY(0xE8);
        inputs.extend([key(mask, false), key(mask, true)]);
    }
    if cfg!(debug_assertions) && std::env::var_os("TESSEL_TEST_NO_INPUT").is_some() {
        crate::log_line(format!(
            "[test] 跳过发送粘贴按键（按着的修饰键 {}，共 {} 个输入）",
            held.len(),
            inputs.len()
        ));
        return;
    }
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// 发送一个没有含义的按键（0xE8 未分配）。在按住 Alt / Win / Shift 的热键之后发一下，
/// 松开修饰键时系统就不会当成"单独按了 Alt"（激活菜单栏）、"单独按了 Win"（打开开始菜单），
/// 微软拼音也不会当成"单独按了 Shift"切换中英文。
pub fn send_mask_key() {
    let mask = VIRTUAL_KEY(0xE8);
    let inputs = [key(mask, false), key(mask, true)];
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

pub fn send_ctrl_v() {
    // 测试用（只在 debug 构建里有效）：不真的发按键，免得粘贴进正在用的窗口
    if cfg!(debug_assertions) && std::env::var_os("TESSEL_TEST_NO_INPUT").is_some() {
        crate::log_line("[test] 跳过发送 Ctrl+V".into());
        return;
    }
    let inputs = [
        key(VK_CONTROL, false),
        key(VK_V, false),
        key(VK_V, true),
        key(VK_CONTROL, true),
    ];
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

// ───────────────────────────── 复制提示浮层 ─────────────────────────────

/// 浮层窗口：不抢焦点、不在任务栏和 Alt+Tab 里出现、没有系统画的圆角边框
/// （窗口本身透明，胶囊和阴影都是自己画的）
pub fn make_overlay(raw: isize) {
    use windows::Win32::Graphics::Dwm::DWMWCP_DONOTROUND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, SetWindowLongPtrW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST,
    };
    unsafe {
        let style = GetWindowLongPtrW(hwnd(raw), GWL_EXSTYLE);
        let extra = (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST).0 as isize;
        SetWindowLongPtrW(hwnd(raw), GWL_EXSTYLE, style | extra);
        // GPUI 的弹出窗口是"有边框的普通窗口"样式，Windows 11 会沿整个窗口矩形画阴影和边框，
        // 透明区域外面就多出一圈方框。改成无边框弹出样式，并关掉系统的非客户区绘制。
        use windows::Win32::Graphics::Dwm::{DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY};
        use windows::Win32::UI::WindowsAndMessaging::{
            GWL_STYLE, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOZORDER, WS_POPUP,
        };
        SetWindowLongPtrW(hwnd(raw), GWL_STYLE, WS_POPUP.0 as isize);
        let policy = DWMNCRP_DISABLED;
        let _ = DwmSetWindowAttribute(
            hwnd(raw),
            DWMWA_NCRENDERING_POLICY,
            &policy as *const _ as *const _,
            std::mem::size_of_val(&policy) as u32,
        );
        let _ = SetWindowPos(
            hwnd(raw),
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let pref = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd(raw),
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const _ as *const _,
            std::mem::size_of_val(&pref) as u32,
        );
        // Windows 11 给窗口画的 1px 边框也去掉（DWMWA_COLOR_NONE）
        let none: u32 = 0xFFFF_FFFE;
        let _ = DwmSetWindowAttribute(
            hwnd(raw),
            windows::Win32::Graphics::Dwm::DWMWA_BORDER_COLOR,
            &none as *const _ as *const _,
            std::mem::size_of_val(&none) as u32,
        );
    }
}

/// 把窗口摆到 `over` 窗口的正中（没有时放到鼠标所在屏幕的中间），不超出屏幕工作区
pub fn place_over(raw: isize, over: Option<isize>) {
    unsafe {
        let mut own = RECT::default();
        if GetWindowRect(hwnd(raw), &mut own).is_err() {
            return;
        }
        let (w, h) = (own.right - own.left, own.bottom - own.top);
        let center = match over {
            Some(o) => {
                let mut r = RECT::default();
                if GetWindowRect(hwnd(o), &mut r).is_err() {
                    return;
                }
                POINT {
                    x: (r.left + r.right) / 2,
                    y: (r.top + r.bottom) / 2,
                }
            }
            None => {
                let mut cursor = POINT::default();
                let _ = GetCursorPos(&mut cursor);
                let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                    return;
                }
                let work = info.rcWork;
                POINT {
                    x: (work.left + work.right) / 2,
                    y: (work.top + work.bottom) / 2,
                }
            }
        };
        let monitor = MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return;
        }
        let work = info.rcWork;
        let x = (center.x - w / 2).clamp(work.left, (work.right - w).max(work.left));
        let y = (center.y - h / 2).clamp(work.top, (work.bottom - h).max(work.top));
        use windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER;
        let _ = SetWindowPos(
            hwnd(raw),
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// 不激活地显示在最上层
pub fn show_no_activate(raw: isize) {
    use windows::Win32::UI::WindowsAndMessaging::{SWP_NOMOVE, SWP_SHOWWINDOW};
    unsafe {
        let _ = SetWindowPos(
            hwnd(raw),
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

/// 提示窗口放到当前前台窗口所在显示器的指定位置（工作区内，不挡任务栏）
pub fn place_toast(raw: isize, position: tessel_core::ToastPosition) {
    use windows::Win32::Graphics::Gdi::MonitorFromWindow;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    unsafe {
        let fg = GetForegroundWindow();
        let monitor = if fg.is_invalid() {
            let mut cursor = POINT::default();
            let _ = GetCursorPos(&mut cursor);
            MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
        };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd(raw), &mut rect).is_err() {
            return;
        }
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let scale = GetDpiForWindow(hwnd(raw)).max(96) as f32 / 96.0;
        let work = info.rcWork;
        let px = |v: f32| (v * scale) as i32;
        // 窗口比胶囊大一圈（留阴影）：上下各约 22px，靠右时胶囊离窗口右边 14px
        let x = if position.is_right() {
            work.right - w - px(10.0)
        } else {
            work.left + (work.right - work.left - w) / 2
        };
        let y = match position {
            tessel_core::ToastPosition::Bottom => work.bottom - h - px(40.0),
            tessel_core::ToastPosition::BottomRight => work.bottom - h - px(2.0),
            tessel_core::ToastPosition::TopRight | tessel_core::ToastPosition::Top => {
                work.top + px(2.0)
            }
        };
        let _ = SetWindowPos(
            hwnd(raw),
            Some(HWND_TOPMOST),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// 当前进程（不含 WebView 之类的子进程，GPUI 也没有子进程）的内存占用，单位 MB。
pub fn memory_mb() -> (f64, f64) {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    unsafe {
        let _ = GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters as *mut _ as *mut _,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        );
    }
    (
        counters.WorkingSetSize as f64 / 1_048_576.0,
        counters.PrivateUsage as f64 / 1_048_576.0,
    )
}

/// 跨进程信号（命名的自动重置事件）：另一个实例发来的请求
pub struct InstanceSignal(isize);

impl InstanceSignal {
    /// 阻塞等待下一次请求；句柄失效时返回 false
    pub fn wait(&self) -> bool {
        unsafe { WaitForSingleObject(HANDLE(self.0 as *mut _), INFINITE).0 == 0 }
    }
}

// 句柄只用于等待，可以在线程间移动
unsafe impl Send for InstanceSignal {}

pub struct InstanceSignals {
    /// "显示弹窗"（双击快捷方式、再次启动）
    pub show: InstanceSignal,
    /// "打开设置"（以 --settings 启动、`tessel-cli settings`）
    pub settings: InstanceSignal,
    /// "粘贴队列的下一条"（`tessel-cli paste-next`）
    pub paste_next: InstanceSignal,
    /// "读取当前剪贴板"（`tessel-cli capture`）
    pub capture: InstanceSignal,
}

/// 单实例：第一个实例返回 `Some`，用来接收之后的"请显示"请求；
/// 已经有实例在运行时，通知它显示出来并返回 `None`（调用方应直接退出）。
/// 单实例：第一个实例返回 `Some`，用来接收之后的请求；
/// 已经有实例在运行时，把请求（显示弹窗 / 打开设置）转给它并返回 `None`（调用方应直接退出）。
///
/// `instance_key`：区分不同数据目录的实例（开发测试时可以和正式实例同时运行），默认为空。
pub fn acquire_single_instance(want_settings: bool) -> Option<InstanceSignals> {
    use tessel_core::instance::Request;
    let event = |request: Request| {
        let name = windows::core::HSTRING::from(request.event_name());
        unsafe { CreateEventW(None, false, false, &name) }.ok()
    };
    let show = event(Request::Show)?;
    // 必须紧跟在第一次 CreateEventW 之后读取
    let already_running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let settings = event(Request::Settings)?;
    let paste_next = event(Request::PasteNext)?;
    let capture = event(Request::Capture)?;
    if already_running {
        unsafe {
            // 我们是用户刚启动的进程，拥有前台权限；把它让给已经在运行的那个实例
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetEvent(if want_settings { settings } else { show });
        }
        return None;
    }
    Some(InstanceSignals {
        show: InstanceSignal(show.0 as isize),
        settings: InstanceSignal(settings.0 as isize),
        paste_next: InstanceSignal(paste_next.0 as isize),
        capture: InstanceSignal(capture.0 as isize),
    })
}

/// 普通窗口（设置窗口）切到前台：最小化了就先还原
pub fn restore_and_focus(raw: isize) {
    use windows::Win32::UI::WindowsAndMessaging::{IsIconic, SW_RESTORE};
    unsafe {
        let cmd = if IsIconic(hwnd(raw)).as_bool() {
            SW_RESTORE
        } else {
            SW_SHOW
        };
        let _ = ShowWindow(hwnd(raw), cmd);
        let _ = SetForegroundWindow(hwnd(raw));
    }
}

// ───────────────────────────── 开机自启 ─────────────────────────────

const RUN_KEY: windows::core::PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const RUN_VALUE: windows::core::PCWSTR = w!("Tessel");

fn autostart_command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\" --background", exe.display()))
}

/// 注册表里登记的自启命令是否指向当前这个 exe
pub fn autostart_enabled() -> bool {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    };
    if err.is_err() {
        return false;
    }
    let len = (size as usize / 2).saturating_sub(1);
    let value = String::from_utf16_lossy(&buf[..len]);
    autostart_command().is_some_and(|cmd| cmd.eq_ignore_ascii_case(&value))
}

pub fn set_autostart(enabled: bool) -> Result<(), String> {
    // 开机自启的注册表项只有一个（不分数据目录）：测试 / 开发实例不能改它，
    // 否则会把正式安装的 Tessel 的自启改成指向测试程序，或者直接删掉
    if std::env::var_os("TESSEL_DATA_DIR").is_some() && !cfg!(test) {
        crate::log_line(format!(
            "[autostart] 测试实例不修改开机自启（想设为 {enabled}）"
        ));
        return Ok(());
    }
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW,
    };
    let err = if enabled {
        let cmd = autostart_command().ok_or("无法获取程序路径")?;
        let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                RUN_VALUE,
                REG_SZ.0,
                Some(wide.as_ptr() as *const _),
                (wide.len() * 2) as u32,
            )
        }
    } else {
        let err = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE) };
        // 本来就没有登记，也算成功
        if err == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        err
    };
    err.ok().map_err(|e| e.to_string())
}

/// 让"设置 → 应用"里的卸载入口指向安装目录里我们自己的卸载程序（`Uninstall Tessel.exe`）。
///
/// 安装程序装好后会改一次，但 Velopack 每次应用更新都会重写卸载信息，改回它自己的
/// `Update.exe --uninstall`；所以更新后的钩子、以及每次启动时都检查一下。
/// 不是用新安装程序装的（安装目录里没有卸载程序）、测试 / 开发实例都不改。
pub fn claim_uninstall_entry() {
    if std::env::var_os("TESSEL_DATA_DIR").is_some() {
        return;
    }
    // 安装目录结构：<root>\current\tessel.exe、<root>\Update.exe、<root>\Uninstall Tessel.exe
    let Some(root) = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.to_path_buf()))
    else {
        return;
    };
    let uninstaller = root.join("Uninstall Tessel.exe");
    if !uninstaller.is_file() || !root.join("Update.exe").is_file() {
        return;
    }
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegGetValueW, RegSetKeyValueW,
    };
    const KEY: windows::core::PCWSTR =
        w!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Tessel.App");
    let cmd = format!("\"{}\" --uninstall", uninstaller.display());
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let current = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            KEY,
            w!("UninstallString"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    };
    // 没有这个键（比如便携版）就不创建
    if current.is_err() {
        return;
    }
    let len = (size as usize / 2).saturating_sub(1);
    if String::from_utf16_lossy(&buf[..len]).eq_ignore_ascii_case(&cmd) {
        return;
    }
    let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
    let err = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            KEY,
            w!("UninstallString"),
            REG_SZ.0,
            Some(wide.as_ptr() as *const _),
            (wide.len() * 2) as u32,
        )
    };
    crate::log_line(match err.ok() {
        Ok(()) => "[setup] 卸载入口已指向 Uninstall Tessel.exe".into(),
        Err(e) => format!("[setup] ⚠ 无法更新卸载入口：{e}"),
    });
}

/// Windows 显示语言是不是中文（简体、繁体都算）
pub fn system_is_chinese() -> bool {
    const LANG_CHINESE: u16 = 0x04;
    let lang = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
    lang & 0x3FF == LANG_CHINESE
}

/// 系统确认框，返回用户是否点了"确定"
pub fn confirm(title: &str, text: &str) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        IDOK, MB_ICONWARNING, MB_OKCANCEL, MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW,
    };
    let result = unsafe {
        MessageBoxW(
            None,
            &windows::core::HSTRING::from(text),
            &windows::core::HSTRING::from(title),
            MB_OKCANCEL | MB_ICONWARNING | MB_TOPMOST | MB_SETFOREGROUND,
        )
    };
    result == IDOK
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 会读写当前用户的 Run 注册表项，结束时恢复原状。
    #[test]
    fn autostart_roundtrip() {
        let original = autostart_enabled();
        set_autostart(true).unwrap();
        assert!(autostart_enabled());
        set_autostart(false).unwrap();
        assert!(!autostart_enabled());
        // 没有登记时再关闭也应成功
        set_autostart(false).unwrap();
        set_autostart(original).unwrap();
        assert_eq!(autostart_enabled(), original);
    }
}
