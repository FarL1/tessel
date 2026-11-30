//! Windows 实现：消息窗口 + `AddClipboardFormatListener` 事件驱动监听。
//!
//! 关键点（来自 M0 验证，见 docs/m0-report.md #4）：
//! - 很多程序写剪贴板分两步，每次复制会触发两次通知 → 40ms 防抖合并
//! - 隐私标记命中时不读取内容
//! - 只读取需要的格式（GetClipboardData 会触发源程序的延迟渲染，开销可能很大）

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tessel_core::{NewClip, Payload, RichFormats};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, EnumClipboardFormats,
    GetClipboardData, GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow, GetMessageW,
    GetWindowThreadProcessId, HWND_MESSAGE, KillTimer, MSG, RegisterClassW, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, SetTimer, WINDOW_EX_STYLE, WM_APP, WM_CLIPBOARDUPDATE, WM_TIMER,
    WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use crate::image_conv::{dib_to_png, png_dimensions, png_to_dib};
use crate::{CaptureOutcome, Captured, Trigger, WriteContent};

const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIB: u32 = 8;
const CF_DIBV5: u32 = 17;

const DEBOUNCE_MS: u32 = 40;
const DEBOUNCE_TIMER: usize = 1;
/// 立即读取一次剪贴板（[`capture_now`]），返回值是 [`CaptureOutcome`] 的编号
const WM_CAPTURE_NOW: u32 = WM_APP + 1;
/// 等监听线程读完剪贴板的最长时间（大图片、源程序延迟渲染可能要一会儿）
const CAPTURE_TIMEOUT_MS: u32 = 5_000;
/// 超过这个大小的图片不记录
const MAX_IMAGE_BYTES: usize = 40 * 1024 * 1024;
/// 单个富格式（HTML / RTF）超过这个大小就只保留纯文本
const MAX_RICH_BYTES: usize = 8 * 1024 * 1024;

fn reg(name: &str) -> u32 {
    unsafe { RegisterClipboardFormatW(&HSTRING::from(name)) }
}

struct Formats {
    png: u32,
    html: u32,
    rtf: u32,
    exclude_monitor: u32,
    can_include_history: u32,
    viewer_ignore: u32,
}

impl Formats {
    fn new() -> Self {
        Self {
            png: reg("PNG"),
            html: reg("HTML Format"),
            rtf: reg("Rich Text Format"),
            exclude_monitor: reg("ExcludeClipboardContentFromMonitorProcessing"),
            can_include_history: reg("CanIncludeInClipboardHistory"),
            viewer_ignore: reg("Clipboard Viewer Ignore"),
        }
    }
}

type Callback = Box<dyn Fn(NewClip, Captured)>;

struct WatcherState {
    formats: Formats,
    paused: Arc<AtomicBool>,
    is_ignored: Box<dyn Fn(&str) -> bool>,
    callback: Callback,
    /// exe 路径 → 显示名 的缓存
    app_names: HashMap<String, Option<String>>,
    /// 本轮防抖窗口里第一次通知时的剪贴板所有者进程（pid, exe 路径）。
    /// .NET 等程序写完会立刻 OleFlushClipboard，之后所有者就变成空了，所以必须尽早记录。
    pending_owner: Option<(u32, String)>,
}

thread_local! {
    static STATE: RefCell<Option<WatcherState>> = const { RefCell::new(None) };
}

pub fn spawn_watcher(
    paused: Arc<AtomicBool>,
    is_ignored: impl Fn(&str) -> bool + Send + 'static,
    on_capture: impl Fn(NewClip, Captured) + Send + 'static,
) -> std::io::Result<isize> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("tessel-clipboard-watcher".into())
        .spawn(move || {
            STATE.with(|s| {
                *s.borrow_mut() = Some(WatcherState {
                    formats: Formats::new(),
                    paused,
                    is_ignored: Box::new(is_ignored),
                    callback: Box::new(on_capture),
                    app_names: HashMap::new(),
                    pending_owner: None,
                })
            });
            match create_listener_window() {
                Ok(hwnd) => {
                    let _ = ready_tx.send(Ok(hwnd.0 as isize));
                    // 启动之前就在剪贴板里的内容：监听只能收到之后的变化，这里先读一次
                    STATE.with(|s| {
                        if let Some(state) = s.borrow_mut().as_mut() {
                            capture(hwnd, state, Trigger::Startup);
                        }
                    });
                    unsafe {
                        let mut msg = MSG::default();
                        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                            DispatchMessageW(&msg);
                        }
                    }
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(std::io::Error::other(e.to_string())));
                }
            }
        })?;
    ready_rx
        .recv()
        .unwrap_or_else(|_| Err(std::io::Error::other("watcher thread exited")))
}

fn create_listener_window() -> windows::core::Result<HWND> {
    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class_name = w!("TesselClipboardListener");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);
        // HWND_MESSAGE：只收消息的隐藏窗口
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class_name,
            w!("Tessel clipboard listener"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            None,
        )?;
        AddClipboardFormatListener(hwnd)?;
        Ok(hwnd)
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            STATE.with(|s| {
                if let Some(state) = s.borrow_mut().as_mut()
                    && state.pending_owner.is_none()
                {
                    state.pending_owner =
                        unsafe { GetClipboardOwner() }.ok().and_then(owner_process);
                }
            });
            // 重复 SetTimer 会重置计时：连续通知只在最后一次之后处理一次
            unsafe { SetTimer(Some(hwnd), DEBOUNCE_TIMER, DEBOUNCE_MS, None) };
            LRESULT(0)
        }
        WM_TIMER if wp.0 == DEBOUNCE_TIMER => {
            let _ = unsafe { KillTimer(Some(hwnd), DEBOUNCE_TIMER) };
            STATE.with(|s| {
                if let Some(state) = s.borrow_mut().as_mut() {
                    capture(hwnd, state, Trigger::Copied);
                }
            });
            LRESULT(0)
        }
        WM_CAPTURE_NOW => {
            // 读取剪贴板时源程序延迟渲染，这个线程在等待期间也会处理发来的消息：
            // 那时 STATE 正被借用，直接回答"忙"
            let outcome = STATE.with(|s| match s.try_borrow_mut() {
                Ok(mut state) => state.as_mut().map_or(CaptureOutcome::Busy, |state| {
                    capture(hwnd, state, Trigger::Manual)
                }),
                Err(_) => CaptureOutcome::Busy,
            });
            LRESULT(outcome_code(outcome))
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// 打开剪贴板（带重试），Drop 时关闭
struct OpenedClipboard;

impl OpenedClipboard {
    fn open(owner: Option<HWND>) -> Option<Self> {
        for _ in 0..10 {
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Some(Self);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }
}

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn read_global(format: u32) -> Option<Vec<u8>> {
    unsafe {
        let handle = GetClipboardData(format).ok()?;
        let hglobal = HGLOBAL(handle.0);
        let ptr = GlobalLock(hglobal) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(ptr, GlobalSize(hglobal)).to_vec();
        let _ = GlobalUnlock(hglobal);
        Some(bytes)
    }
}

fn read_text() -> Option<String> {
    let bytes = read_global(CF_UNICODETEXT)?;
    let wide: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&c| c != 0)
        .collect();
    Some(String::from_utf16_lossy(&wide))
}

fn read_files() -> Option<Vec<String>> {
    unsafe {
        let handle = GetClipboardData(CF_HDROP).ok()?;
        let hdrop = HDROP(handle.0);
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        let mut files = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            let n = DragQueryFileW(hdrop, i, Some(&mut buf)) as usize;
            files.push(String::from_utf16_lossy(&buf[..n]));
        }
        Some(files)
    }
}

fn read_image(formats: &Formats, available: &[u32]) -> Option<Payload> {
    // 优先用 PNG（浏览器等会提供，保留透明度），否则从 DIB 转换
    if available.contains(&formats.png)
        && let Some(png) = read_global(formats.png)
        && png.len() <= MAX_IMAGE_BYTES
        && let Some((width, height)) = png_dimensions(&png)
    {
        return Some(Payload::Image { png, width, height });
    }
    for fmt in [CF_DIBV5, CF_DIB] {
        if available.contains(&fmt)
            && let Some(dib) = read_global(fmt)
            && dib.len() <= MAX_IMAGE_BYTES
            && let Some((png, width, height)) = dib_to_png(&dib)
        {
            return Some(Payload::Image { png, width, height });
        }
    }
    None
}

fn owner_process(owner: HWND) -> Option<(u32, String)> {
    if owner.0.is_null() {
        return None;
    }
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(owner, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let process: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        ok.ok()?;
        Some((pid, String::from_utf16_lossy(&buf[..len as usize])))
    }
}

/// 从 exe 的版本信息里读 FileDescription（例如 "Google Chrome"、"微信"），读不到就用文件名
fn app_display_name(exe: &str) -> Option<String> {
    let path = HSTRING::from(exe);
    let description = unsafe {
        let size = GetFileVersionInfoSizeW(&path, None);
        if size == 0 {
            None
        } else {
            let mut data = vec![0u8; size as usize];
            if GetFileVersionInfoW(&path, None, size, data.as_mut_ptr() as *mut _).is_err() {
                None
            } else {
                // 先查语言代码页，再查 FileDescription
                let mut ptr = std::ptr::null_mut();
                let mut len = 0u32;
                let translation = if VerQueryValueW(
                    data.as_ptr() as *const _,
                    w!("\\VarFileInfo\\Translation"),
                    &mut ptr,
                    &mut len,
                )
                .as_bool()
                    && len >= 4
                {
                    let pair = std::slice::from_raw_parts(ptr as *const u16, 2);
                    Some((pair[0], pair[1]))
                } else {
                    None
                };
                let mut candidates = Vec::new();
                if let Some((lang, cp)) = translation {
                    candidates.push(format!(
                        "\\StringFileInfo\\{lang:04x}{cp:04x}\\FileDescription"
                    ));
                }
                candidates.push("\\StringFileInfo\\040904b0\\FileDescription".into());
                candidates.push("\\StringFileInfo\\080404b0\\FileDescription".into());
                candidates.into_iter().find_map(|key| {
                    let key = HSTRING::from(key);
                    let mut ptr = std::ptr::null_mut();
                    let mut len = 0u32;
                    if VerQueryValueW(
                        data.as_ptr() as *const _,
                        PCWSTR(key.as_ptr()),
                        &mut ptr,
                        &mut len,
                    )
                    .as_bool()
                        && len > 1
                    {
                        let s = std::slice::from_raw_parts(ptr as *const u16, len as usize - 1);
                        let s = String::from_utf16_lossy(s).trim().to_string();
                        (!s.is_empty()).then_some(s)
                    } else {
                        None
                    }
                })
            }
        }
    };
    description.or_else(|| {
        Path::new(exe)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
    })
}

const OUTCOMES: [CaptureOutcome; 7] = [
    CaptureOutcome::Recorded,
    CaptureOutcome::Empty,
    CaptureOutcome::Private,
    CaptureOutcome::Ignored,
    CaptureOutcome::Paused,
    CaptureOutcome::Unsupported,
    CaptureOutcome::Busy,
];

/// 结果编号从 1 开始：0 留给"没有回答"（超时）
fn outcome_code(outcome: CaptureOutcome) -> isize {
    OUTCOMES
        .iter()
        .position(|o| *o == outcome)
        .map_or(0, |i| i as isize + 1)
}

/// 让监听线程立即读取一次剪贴板，等它读完
pub fn capture_now(listener: isize) -> CaptureOutcome {
    let mut result = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            HWND(listener as *mut _),
            WM_CAPTURE_NOW,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            CAPTURE_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    if ok.0 == 0 {
        return CaptureOutcome::Busy;
    }
    result
        .checked_sub(1)
        .and_then(|i| OUTCOMES.get(i).copied())
        .unwrap_or(CaptureOutcome::Busy)
}

fn capture(hwnd: HWND, state: &mut WatcherState, trigger: Trigger) -> CaptureOutcome {
    // 先取出，保证任何提前返回都不会让它残留到下一轮
    let first_owner = state.pending_owner.take();
    // 读取内容之前的序号：读的过程中剪贴板又变了的话，序号就对不上当前的，不会被当成同一份内容
    let sequence = sequence_number();
    // 用户手动要求读取时不受"暂停记录"影响
    if trigger != Trigger::Manual && state.paused.load(Ordering::Relaxed) {
        return CaptureOutcome::Paused;
    }
    let f = &state.formats;
    // 隐私标记：只需要 IsClipboardFormatAvailable，不用打开剪贴板，命中后连内容都不读
    let flagged = |fmt: u32| unsafe { IsClipboardFormatAvailable(fmt) }.is_ok();
    if flagged(f.exclude_monitor) || flagged(f.viewer_ignore) {
        return CaptureOutcome::Private;
    }

    // 来源应用：优先用第一次通知时记下的所有者，其次是现在的所有者，最后退回前台窗口。
    // 启动时、手动读取时内容不是前台程序刚复制的，不能退回前台窗口
    let owner = first_owner
        .or_else(|| unsafe { GetClipboardOwner() }.ok().and_then(owner_process))
        .or_else(|| {
            (trigger == Trigger::Copied)
                .then(|| owner_process(unsafe { GetForegroundWindow() }))
                .flatten()
        });
    if owner
        .as_ref()
        .is_some_and(|(_, exe)| (state.is_ignored)(exe))
    {
        return CaptureOutcome::Ignored;
    }
    let from_self = owner
        .as_ref()
        .is_some_and(|(pid, _)| *pid == unsafe { GetCurrentProcessId() });
    let app = owner.as_ref().map(|(_, exe)| exe.clone());
    let source = owner.and_then(|(_, exe)| {
        state
            .app_names
            .entry(exe.clone())
            .or_insert_with(|| app_display_name(&exe))
            .clone()
    });

    let mut rich = RichFormats::default();
    let payload = {
        let Some(_guard) = OpenedClipboard::open(Some(hwnd)) else {
            return CaptureOutcome::Busy;
        };
        let mut available = Vec::new();
        let mut id = 0;
        loop {
            id = unsafe { EnumClipboardFormats(id) };
            if id == 0 {
                break;
            }
            available.push(id);
        }
        if available.is_empty() {
            return CaptureOutcome::Empty;
        }
        // CanIncludeInClipboardHistory = 0：调用方明确要求不进入历史
        if available.contains(&f.can_include_history)
            && read_global(f.can_include_history).and_then(|b| {
                b.get(..4)
                    .map(|d| u32::from_le_bytes([d[0], d[1], d[2], d[3]]))
            }) == Some(0)
        {
            return CaptureOutcome::Private;
        }

        // 优先级：文件 > 文本 > 图片（Office 复制表格会同时带位图，应当作文本）
        if available.contains(&CF_HDROP)
            && let Some(files) = read_files()
            && !files.is_empty()
        {
            Payload::Files(files)
        } else if available.contains(&CF_UNICODETEXT)
            && let Some(text) = read_text()
            && !text.trim().is_empty()
        {
            // 富格式：按原始字节保存，去掉结尾的 NUL（写回时再补上）
            let read_rich = |fmt: u32| {
                if !available.contains(&fmt) {
                    return None;
                }
                let mut bytes = read_global(fmt)?;
                while bytes.last() == Some(&0) {
                    bytes.pop();
                }
                (!bytes.is_empty() && bytes.len() <= MAX_RICH_BYTES).then_some(bytes)
            };
            rich.html = read_rich(f.html);
            rich.rtf = read_rich(f.rtf);
            Payload::Text(text)
        } else if let Some(image) = read_image(f, &available) {
            image
        } else {
            return CaptureOutcome::Unsupported;
        }
    };

    (state.callback)(
        NewClip {
            payload,
            source,
            from_self,
            rich,
        },
        Captured {
            trigger,
            sequence,
            app,
        },
    );
    CaptureOutcome::Recorded
}

/// 剪贴板的序号：每次内容变化加一
pub fn sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

// ───────────────────────────── 写入 ─────────────────────────────

fn global_from_bytes(bytes: &[u8]) -> Result<HANDLE, String> {
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)).map_err(|e| e.to_string())?;
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            return Err("GlobalLock failed".into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        let _ = GlobalUnlock(hmem);
        Ok(HANDLE(hmem.0))
    }
}

fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(|u| u.to_le_bytes())
        .collect()
}

/// CF_HDROP：DROPFILES 头（20 字节）+ 以 NUL 分隔、双 NUL 结尾的 UTF-16 路径
fn hdrop_bytes(files: &[&str]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&20u32.to_le_bytes()); // pFiles：路径列表的偏移
    let pt = POINT::default();
    bytes.extend_from_slice(&pt.x.to_le_bytes());
    bytes.extend_from_slice(&pt.y.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes()); // fNC
    bytes.extend_from_slice(&1u32.to_le_bytes()); // fWide = TRUE
    for f in files {
        bytes.extend_from_slice(&utf16z(f));
    }
    bytes.extend_from_slice(&[0, 0]);
    bytes
}

/// 没有自己窗口的程序（命令行工具）写剪贴板：临时建一个只收消息的窗口当所有者。
/// 所有者为空时 `SetClipboardData` 可能失败（见 EmptyClipboard 的文档）。
pub fn write_standalone(content: WriteContent) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("Tessel CLI"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    }
    .map_err(|e| e.to_string())?;
    let result = write(Some(hwnd.0 as isize), content);
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    result
}

pub fn write(owner: Option<isize>, content: WriteContent) -> Result<(), String> {
    // 先准备好所有数据，再打开剪贴板，尽量缩短占用时间
    let items: Vec<(u32, Vec<u8>)> = match content {
        WriteContent::Text(text) => vec![(CF_UNICODETEXT, utf16z(text))],
        WriteContent::RichText { text, html, rtf } => {
            let nul_terminated = |b: &[u8]| {
                let mut v = b.to_vec();
                v.push(0);
                v
            };
            let mut items = vec![(CF_UNICODETEXT, utf16z(text))];
            if let Some(html) = html {
                items.push((reg("HTML Format"), nul_terminated(html)));
            }
            if let Some(rtf) = rtf {
                items.push((reg("Rich Text Format"), nul_terminated(rtf)));
            }
            items
        }
        WriteContent::Files(files) => {
            let text = files.join("\r\n");
            vec![
                (CF_HDROP, hdrop_bytes(&files)),
                (CF_UNICODETEXT, utf16z(&text)),
            ]
        }
        WriteContent::ImagePng(png) => {
            let mut items = vec![(reg("PNG"), png.to_vec())];
            if let Some(dib) = png_to_dib(png) {
                items.push((CF_DIB, dib));
            }
            items
        }
    };

    let owner = owner.map(|h| HWND(h as *mut _));
    let _guard = OpenedClipboard::open(owner).ok_or("剪贴板被其他程序占用")?;
    unsafe { EmptyClipboard() }.map_err(|e| e.to_string())?;
    for (format, bytes) in items {
        let handle = global_from_bytes(&bytes)?;
        // 成功后内存归系统所有，不能再释放
        unsafe { SetClipboardData(format, Some(handle)) }.map_err(|e| e.to_string())?;
    }
    Ok(())
}
