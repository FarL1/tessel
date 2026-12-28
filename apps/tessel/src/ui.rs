//! 弹出面板的界面：搜索栏、分类标签、列表、预览、快捷键提示。

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::{SelectableText, TextSelection, h_flex, v_flex};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable, Theme, ThemeMode};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use tessel_clipboard::{CaptureOutcome, WriteContent};
use tessel_core::i18n::tr;
use tessel_core::template::{self, Expanded};
use tessel_core::time::{now_ms, relative as relative_time};
use tessel_core::trf;
use tessel_core::{Clip, Config, Counts, Filter, Kind, Query, Store, ThemePref};

use crate::action_menu::{self, ActionMenu, MenuAction};
use crate::design::{self, Palette, parse_hex_color};
use crate::toast::{self, Notice, Toast, Tone};
use crate::{AppCommand, debug_log, log_line, qr, win};
use tessel_core::combine::{self, Layout};

mod snippets;
actions!(
    clip_popup,
    [
        SelectPrev,
        SelectNext,
        PageUp,
        PageDown,
        FocusSearch,
        NextFilter,
        PrevFilter,
        Dismiss,
        PasteSelected,
        PastePlainText,
        TogglePin,
        ToggleKeepOnTop,
        DeleteClip,
        OpenClip,
        OpenSettings,
        OpenActionMenu,
        ToggleQueue,
        ToggleQueueMode,
        StartEdit,
        EditNote,
        NewSnippet,
        SaveNote,
        CancelNote,
        SaveEdit,
        SaveEditAndPaste,
        CancelEdit
    ]
);

const CONTEXT: &str = "ClipPopup";

/// 剪贴板里现在是历史里的哪一条：(剪贴板序号, 记录 uuid)。采集线程每记下一条就更新，
/// 序号和当前的对得上，才说明剪贴板没有在那之后被改过
pub type ClipboardNow = Arc<std::sync::Mutex<Option<(u32, String)>>>;

/// 粘贴队列粘完之后，等这么久再把剪贴板恢复成原来的内容（目标程序要先读完剪贴板；
/// 有的程序读得慢，比如远程桌面、虚拟机）
const RESTORE_DELAY: Duration = Duration::from_millis(1000);

/// 弹窗里显示的二维码
struct QrView {
    image: qr::QrImage,
    link: bool,
    summary: SharedString,
}

/// 复制时自动修复了断行（PDF 阅读器、终端）。历史里记下的是修复后的，
/// 剪贴板里还是原文，由界面线程把修复后的写回去
#[derive(Clone, Debug)]
pub struct Reflowed {
    pub original: String,
    pub fixed: String,
    /// 读取原文时的剪贴板序号：写回之前剪贴板又变了（用户又复制了别的）就不写
    pub sequence: u32,
    /// 来源应用的显示名（还原时原文记进历史用）
    pub source: Option<String>,
}

/// 粘贴队列粘完后要放回剪贴板的内容
struct PendingRestore {
    /// 第一次粘贴前剪贴板里的那条记录
    original: String,
    /// 最后一次粘贴写入剪贴板后的序号：之后序号变了，说明用户又复制了别的，不再恢复
    written: u32,
    /// 合并、展开变量等操作改变了写入内容，即使原来就是队首也要恢复。
    changed: bool,
}

impl PendingRestore {
    fn original_for(
        pending: Option<&Self>,
        recorded: Option<&(u32, String)>,
        sequence: u32,
    ) -> Option<String> {
        // 连粘时采集线程可能已经记录了上一条队列内容，优先保留第一次粘贴前的那份。
        if let Some(previous) = pending.filter(|r| r.written == sequence) {
            return Some(previous.original.clone());
        }
        recorded
            .filter(|(seq, _)| *seq == sequence)
            .map(|(_, id)| id.clone())
    }

    /// 只有原样写入单条记录时，才能按 UUID 判断是否需要恢复。
    fn after_paste(original: String, written: u32, unmodified: Option<&str>) -> Self {
        Self {
            changed: unmodified != Some(original.as_str()),
            original,
            written,
        }
    }
}

/// 一个计时器依次处理同一窗口的连按。切到新窗口再按时，放弃旧窗口未执行的次数。
#[derive(Default)]
struct QueueRequests {
    target: Option<isize>,
    pending: usize,
}

impl QueueRequests {
    /// 首次按下立即粘贴，后续按键等计时器触发。
    fn start_or_defer(&mut self, target: isize) -> bool {
        let Some(previous) = self.target.replace(target) else {
            return true;
        };
        if previous != target {
            self.pending = 0;
        }
        self.pending += 1;
        false
    }

    fn take_next(&mut self) -> Option<isize> {
        if self.pending == 0 {
            self.target = None;
            return None;
        }
        self.pending -= 1;
        self.target
    }

    fn cancel(&mut self) {
        // 保留正在计时的状态，下一次 tick 会释放它，避免出现两个计时器。
        self.pending = 0;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Failed,
    Copied,
    Pasted,
}

// 取消排队或粘贴后，队尾未必是上次复制的内容。
fn enqueue_copy(queue: &mut VecDeque<String>, last_copy: &mut Option<String>, uuid: String) {
    if last_copy.as_ref() != Some(&uuid) || queue.back() != Some(&uuid) {
        queue.push_back(uuid.clone());
        *last_copy = Some(uuid);
    }
}

/// 搜索框外面包的一层，键位上下文是 `ClipPopup > ClipSearch > Input`
const SEARCH_CONTEXT: &str = "ClipSearch";

fn page_target(current: usize, len: usize, height: Pixels, down: bool) -> usize {
    let rows = ((height / design::ROW_HEIGHT) as usize).max(1);
    if down {
        (current + rows).min(len.saturating_sub(1))
    } else {
        current.saturating_sub(rows)
    }
}

fn search_placeholder() -> &'static str {
    tr(
        "搜索历史…   输入 / 查找片段，Ctrl+N 新建",
        "Search history…   / for snippets, Ctrl+N to create",
    )
}

fn menu_placeholder() -> &'static str {
    tr("搜索动作…", "Search actions…")
}

fn note_placeholder() -> &'static str {
    tr(
        "写点备注，用 #标签 分类，例如：家里的地址 #常用",
        "Add a note; group with #tags, e.g. Home address #frequent",
    )
}
/// 编辑记录时预览区变成编辑框，键位上下文是 `ClipPopup > ClipEditor`
const EDITOR_CONTEXT: &str = "ClipEditor";
/// 编辑器里正在写的是一条新片段（还没有存进数据库）
const NEW_SNIPPET: &str = "<new-snippet>";
/// 备注输入框（F2）
const NOTE_CONTEXT: &str = "NoteEditor";
/// 一次最多加载的条数。列表是虚拟列表（只渲染可见的行），条数主要影响内存：
/// 列表查询的内容已截断为 4000 字符，预览和粘贴时再按需读取完整内容。
const RESULT_LIMIT: usize = 1000;
/// 预览区最多显示的字符数，避免超长文本拖慢渲染
const PREVIEW_CHARS: usize = 8_000;

/// 行尾两个操作按钮（26px）加间距的宽度
const ROW_ACTIONS_W: Pixels = px(54.);
/// 行尾那一块（星标、编号、操作按钮）和左边文字之间额外留出的距离
const ROW_TRAIL_PAD: Pixels = px(10.);

/// 弹窗的键位表。正式版本里会从用户配置文件加载，允许自定义。
///
/// 谓词写成 `ClipSearch > Input`：焦点在搜索框里时，搜索框自身也绑定了 up/down/enter/tab，
/// 同一深度的绑定以后注册的为准，所以这些绑定必须在 `gpui_kit::init` 之后注册。
/// 不能写成 `ClipPopup > Input`：`>` 匹配所有后代，编辑记录的多行编辑框也是 `Input`，
/// 那样 ↑↓ 会去移动左边的列表、Enter 不换行。备注框是单行的，沿用列表的键位。
pub fn bind_keys(cx: &mut App) {
    let mut bindings = Vec::new();
    for ctx in ["ClipSearch > Input", "NoteEditor > Input", CONTEXT] {
        let c = Some(ctx);
        bindings.extend([
            KeyBinding::new("up", SelectPrev, c),
            KeyBinding::new("down", SelectNext, c),
            KeyBinding::new("tab", NextFilter, c),
            KeyBinding::new("shift-tab", PrevFilter, c),
            KeyBinding::new("escape", Dismiss, c),
            KeyBinding::new("enter", PasteSelected, c),
            KeyBinding::new("shift-enter", PastePlainText, c),
            KeyBinding::new("ctrl-p", TogglePin, c),
            KeyBinding::new("shift-delete", DeleteClip, c),
            KeyBinding::new("ctrl-o", OpenClip, c),
            KeyBinding::new("ctrl-,", OpenSettings, c),
            KeyBinding::new("ctrl-k", OpenActionMenu, c),
            KeyBinding::new("ctrl-q", ToggleQueue, c),
            KeyBinding::new("ctrl-shift-q", ToggleQueueMode, c),
            KeyBinding::new("ctrl-e", StartEdit, c),
            KeyBinding::new("f2", EditNote, c),
            KeyBinding::new("ctrl-n", NewSnippet, c),
            KeyBinding::new("ctrl-t", ToggleKeepOnTop, c),
        ]);
    }
    bindings.extend([
        KeyBinding::new("pageup", PageUp, Some("ClipSearch > Input")),
        KeyBinding::new("pagedown", PageDown, Some("ClipSearch > Input")),
        KeyBinding::new("ctrl-f", FocusSearch, Some("ClipSearch > Input")),
        KeyBinding::new("ctrl-f", FocusSearch, Some(CONTEXT)),
    ]);
    // 编辑框里：Enter 是换行，Esc 只退出编辑（不关闭弹窗）
    for ctx in ["NoteEditor > Input", NOTE_CONTEXT] {
        let c = Some(ctx);
        bindings.extend([
            KeyBinding::new("enter", SaveNote, c),
            KeyBinding::new("escape", CancelNote, c),
        ]);
    }
    for ctx in ["ClipEditor > Input", EDITOR_CONTEXT] {
        let c = Some(ctx);
        bindings.extend([
            KeyBinding::new("ctrl-s", SaveEdit, c),
            KeyBinding::new("ctrl-enter", SaveEditAndPaste, c),
            KeyBinding::new("escape", CancelEdit, c),
        ]);
    }
    cx.bind_keys(bindings);
}

pub struct Popup {
    hwnd: isize,
    /// 给主线程发命令（打开设置窗口等）
    tx: async_channel::Sender<AppCommand>,
    visible: bool,
    /// 弹出前的前台窗口，粘贴时切回它
    prev_foreground: Option<isize>,
    /// 钉在前台：点击别处、粘贴之后都不收起（窗口本来就是置顶的）。只在这次运行里有效
    keep_on_top: bool,
    store: Store,
    paused: Arc<AtomicBool>,
    /// 暂停状态在界面里切换时通知托盘
    on_pause_changed: Box<dyn Fn(bool)>,
    config: Config,
    search: Entity<InputState>,
    query: String,
    /// 结果高亮用的关键词（去掉了 app: type: 之类的前缀过滤）
    highlight: String,
    filter_ix: usize,
    items: Vec<Clip>,
    /// 当前选中项的完整内容（列表里的内容是截断过的）
    preview: Option<Clip>,
    counts: Counts,
    /// 在当前结果中的位置
    selected: usize,
    /// 渲染时用的"现在"，用来算"5 分钟前"
    now: i64,
    show_count: usize,
    scroll: UniformListScrollHandle,
    status: Option<SharedString>,
    /// 配置文件的错误：一直显示在底栏，直到改正
    config_error: Option<SharedString>,
    logo: Arc<Image>,
    /// 上次自动摆放的位置；隐藏时如果窗口不在这里，说明用户拖动过
    placed_at: Option<(i32, i32)>,
    /// 用户拖动后的位置，下次唤起时沿用
    user_pos: Option<(i32, i32)>,
    /// 只用于下一次显示的位置（从设置窗口返回时）
    next_pos: Option<(i32, i32)>,
    /// 打开中的动作菜单（Ctrl+K）
    menu: Option<ActionMenu>,
    menu_search: Entity<InputState>,
    /// 复制提示、粘贴队列进度
    toast: Option<Entity<Toast>>,
    /// 用户拖动改变的弹窗大小存在这个文件里，下次启动沿用
    size_file: Option<std::path::PathBuf>,
    /// 上次保存的大小（逻辑像素）
    saved_size: Option<(f32, f32)>,
    /// 粘贴队列（记录的 uuid），每按一次队列热键粘贴最前面的一条
    queue: VecDeque<String>,
    last_auto_copy: Option<String>,
    queue_requests: QueueRequests,
    /// 队列模式：之后用户复制的内容自动排到粘贴队列末尾。只在这次运行里有效
    queue_mode: bool,
    /// 队列模式在界面里切换时通知托盘
    queue_mode_hook: Option<Box<dyn Fn(bool)>>,
    /// 剪贴板里现在是哪条记录（采集线程更新）
    clipboard_now: ClipboardNow,
    /// 粘贴队列粘完后要恢复的剪贴板内容
    restore: Option<PendingRestore>,
    /// 每次粘贴队列加一：连续粘贴时只有最后一次的恢复定时器生效
    restore_generation: usize,
    /// 正在编辑的记录
    editing: Option<String>,
    editor: Entity<TextareaState>,
    snippet_name: Entity<InputState>,
    snippet_draft: Option<snippets::Draft>,
    snippet_slots: [Option<String>; 9],
    /// 正在写备注的记录（F2）
    note_for: Option<String>,
    /// 正在显示的二维码
    qr: Option<QrView>,
    note_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl Popup {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        hwnd: isize,
        tx: async_channel::Sender<AppCommand>,
        store: Store,
        paused: Arc<AtomicBool>,
        config: Config,
        on_pause_changed: Box<dyn Fn(bool)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(search_placeholder()));
        let menu_search = cx.new(|cx| InputState::new(window, cx).placeholder(menu_placeholder()));
        let editor = cx.new(|cx| TextareaState::new(window, cx));
        let snippet_name =
            cx.new(|cx| InputState::new(window, cx).placeholder(snippets::name_hint()));
        let note_input = cx.new(|cx| InputState::new(window, cx).placeholder(note_placeholder()));

        let subscriptions = vec![
            cx.subscribe_in(&editor, window, |this, _, event, _, cx| {
                if matches!(event, InputEvent::Change) && this.snippet_draft.is_some() {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&menu_search, window, |this, state, event, _window, cx| {
                if let InputEvent::Change = event
                    && let Some(menu) = &mut this.menu
                {
                    menu.set_query(&state.read(cx).value());
                    cx.notify();
                }
            }),
            cx.subscribe_in(&search, window, |this, state, event, _window, cx| {
                if let InputEvent::Change = event {
                    this.query = state.read(cx).value().to_string();
                    this.highlight =
                        Query::parse(snippets::phrase(&this.query).unwrap_or(&this.query))
                            .highlight();
                    this.restart_search(cx);
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                let active = window.is_window_active();
                debug_log(format!(
                    "[event] 激活状态 active={active} visible={}",
                    this.visible
                ));
                if this.visible && !active {
                    // 点击外部时自动隐藏（钉在前台时不隐藏）
                    if !this.keep_on_top {
                        this.hide(false, cx);
                    }
                } else if this.visible && active {
                    // GPUI 处理激活时会重置内部焦点，激活事件可能晚于 show() 到达，这里重新聚焦
                    if this.editing.is_some() {
                        this.editor.update(cx, |state, cx| state.focus(window, cx));
                    } else if this.note_for.is_some() {
                        this.note_input
                            .update(cx, |state, cx| state.focus(window, cx));
                    } else {
                        let input = if this.menu.is_some() {
                            &this.menu_search
                        } else {
                            &this.search
                        };
                        input.update(cx, |state, cx| state.focus(window, cx));
                    }
                }
            }),
            // 主题设为"跟随系统"时，系统切换深浅色后实时更新
            cx.observe_window_appearance(window, |this, window, cx| {
                if this.config.theme == ThemePref::System {
                    Theme::sync_system_appearance(Some(window), cx);
                    design::apply_brand(cx);
                }
            }),
        ];

        win::track_foreground();
        let mut this = Self {
            hwnd,
            tx,
            visible: false,
            prev_foreground: None,
            keep_on_top: false,
            store,
            paused,
            on_pause_changed,
            config,
            search,
            query: String::new(),
            highlight: String::new(),
            filter_ix: 0,
            items: Vec::new(),
            preview: None,
            counts: Counts::default(),
            selected: 0,
            now: now_ms(),
            show_count: 0,
            scroll: UniformListScrollHandle::new(),
            status: None,
            config_error: None,
            logo: Arc::new(Image::from_bytes(
                ImageFormat::Png,
                include_bytes!("../../../assets/brand/png/tessel-64.png").to_vec(),
            )),
            placed_at: None,
            user_pos: None,
            next_pos: None,
            menu: None,
            menu_search,
            toast: None,
            size_file: None,
            saved_size: None,
            queue: VecDeque::new(),
            last_auto_copy: None,
            queue_requests: QueueRequests::default(),
            queue_mode: false,
            queue_mode_hook: None,
            clipboard_now: ClipboardNow::default(),
            restore: None,
            restore_generation: 0,
            editing: None,
            editor,
            snippet_name,
            snippet_draft: None,
            snippet_slots: Default::default(),
            note_for: None,
            qr: None,
            note_input,
            _subscriptions: subscriptions,
        };
        this.apply_theme(window, cx);
        this.refresh(cx);
        this
    }

    fn apply_theme(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.config.theme {
            ThemePref::System => Theme::sync_system_appearance(Some(window), cx),
            ThemePref::Light => Theme::change(ThemeMode::Light, Some(window), cx),
            ThemePref::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
        }
        design::apply_brand(cx);
    }

    /// 配置文件重新加载后调用
    pub fn apply_config(&mut self, config: Config, window: &mut Window, cx: &mut Context<Self>) {
        let toast_moved = config.toast_position != self.config.toast_position;
        self.config = config;
        if toast_moved {
            self.show_toast(
                Notice::new(
                    Tone::Info,
                    Lucide::Check,
                    tr("提示会显示在这里", "Hints will show here"),
                )
                .detail(self.config.toast_position.label()),
                cx,
            );
        }
        self.config_error = None;
        self.apply_theme(window, cx);
        // 界面语言可能变了：输入框的占位文字是创建时设置的，要重新设置
        for (input, text) in [
            (&self.search, search_placeholder()),
            (&self.menu_search, menu_placeholder()),
            (&self.note_input, note_placeholder()),
            (&self.snippet_name, snippets::name_hint()),
        ] {
            input.update(cx, |state, cx| state.set_placeholder(text, window, cx));
        }
        cx.notify();
    }

    pub fn set_config_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.config_error = Some(error.into());
        cx.notify();
    }

    /// 切换分类、重新搜索或下次唤起时清除底栏提示
    pub fn set_status(&mut self, status: String, cx: &mut Context<Self>) {
        self.status = Some(status.into());
        cx.notify();
    }

    pub fn set_paused(&mut self, paused: bool, cx: &mut Context<Self>) {
        self.paused.store(paused, Ordering::Relaxed);
        (self.on_pause_changed)(paused);
        self.set_status(
            if paused {
                tr("已暂停记录", "Recording paused")
            } else {
                tr("已恢复记录", "Recording resumed")
            }
            .into(),
            cx,
        );
    }

    pub fn clear_history(&mut self, cx: &mut Context<Self>) {
        match self.store.clear_unpinned() {
            Ok(n) => self.status = Some(trf!("已清空 {n} 条历史", "Cleared {n} items").into()),
            Err(err) => {
                self.status =
                    Some(trf!("清空失败：{err}", "Could not clear the history: {err}").into())
            }
        }
        self.selected = 0;
        self.refresh(cx);
    }

    /// 读取第 `pos` 条的完整内容（列表里的是截断过的）
    fn full_clip(&self, pos: usize) -> Option<Clip> {
        let listed = self.items.get(pos)?;
        match self.store.get(&listed.uuid) {
            Ok(Some(clip)) => Some(clip),
            _ => Some(listed.clone()),
        }
    }

    fn filter(&self) -> Filter {
        Filter::ALL[self.filter_ix]
    }

    // 分类总数只随历史变化，输入关键词和切换分类时不必重新统计。
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.sync_snippet_slots();
        if let Ok(counts) = self.store.counts() {
            self.counts = counts;
        }
        self.load_results(cx);
    }

    fn restart_search(&mut self, cx: &mut Context<Self>) {
        self.status = None;
        self.selected = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.load_results(cx);
    }

    fn load_results(&mut self, cx: &mut Context<Self>) {
        let t0 = Instant::now();
        let phrase = snippets::phrase(&self.query);
        let (query, filter) = match phrase {
            Some(name) => (name, Filter::Snippets),
            None => (self.query.as_str(), self.filter()),
        };
        match self.store.search(query, filter, RESULT_LIMIT) {
            Ok(mut items) => {
                if let Some(name) = phrase.filter(|s| !s.is_empty()) {
                    // 精确名称优先，其余项保持原有时间顺序。
                    items.sort_by_key(|clip| {
                        !clip
                            .note
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(name))
                    });
                }
                self.items = items;
                // 记录可能被重新采集过（uuid 不变，但使用次数、时间、富格式会变）
                self.preview = None;
            }
            Err(err) => log_line(format!("[store] 搜索失败：{err}")),
        }
        if self.selected >= self.items.len() {
            self.selected = self.items.len().saturating_sub(1);
        }
        self.now = now_ms();
        debug_log(format!(
            "[store] 查询「{}」{} 条 · {:.2}ms",
            self.query,
            self.items.len(),
            t0.elapsed().as_secs_f64() * 1000.0
        ));
        cx.notify();
    }

    fn select_uuid(&mut self, uuid: &str) -> bool {
        let Some(pos) = self.items.iter().position(|clip| clip.uuid == uuid) else {
            return false;
        };
        if pos != self.selected {
            self.selected = pos;
            self.scroll.scroll_to_item(pos, ScrollStrategy::Nearest);
        }
        true
    }

    fn refresh_after_capture(&mut self, cx: &mut Context<Self>) {
        // 默认停在列表顶部时跟随最新一条，搜索、浏览旧记录或操作菜单时跟随原记录。
        let follow_latest =
            self.selected == 0 && self.query.is_empty() && !self.busy() && self.menu.is_none();
        let selected = self
            .items
            .get(self.selected)
            .filter(|_| !follow_latest)
            .map(|c| c.uuid.clone());
        self.refresh(cx);
        self.update_snippet_preview();
        if let Some(uuid) = selected {
            self.select_uuid(&uuid);
        }
    }

    pub fn set_toast(&mut self, toast: Entity<Toast>) {
        self.toast = Some(toast);
    }

    /// `saved`：启动时从文件读到的大小（已经用作窗口的初始大小）
    pub fn set_size_file(&mut self, path: std::path::PathBuf, saved: Option<(f32, f32)>) {
        self.size_file = Some(path);
        self.saved_size = saved;
    }

    /// 收起时：用户拖动改变过大小的话存下来
    fn save_size(&mut self) {
        let Some(path) = &self.size_file else {
            return;
        };
        let Some(now) = win::client_logical_size(self.hwnd) else {
            return;
        };
        let default = (design::WINDOW_W, design::WINDOW_H);
        let same =
            |a: (f32, f32), b: (f32, f32)| (a.0 - b.0).abs() < 1.0 && (a.1 - b.1).abs() < 1.0;
        if same(now, self.saved_size.unwrap_or(default)) {
            return;
        }
        let result = if same(now, default) {
            // 拖回了默认大小：删掉文件，以后跟着默认值走
            std::fs::remove_file(path).or_else(|e| match e.kind() {
                std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(e),
            })
        } else {
            std::fs::write(path, format!("{:.0}x{:.0}\n", now.0, now.1))
        };
        match result {
            Ok(()) => self.saved_size = Some(now),
            Err(e) => log_line(format!("[size] ⚠ 保存窗口大小失败：{e}")),
        }
    }

    /// 自动检查发现新版本：提示一次（去托盘菜单下载）
    pub fn show_update_notice(&self, version: &str, cx: &mut Context<Self>) {
        self.show_toast(
            Notice::new(
                Tone::Info,
                Lucide::Download,
                trf!(
                    "Tessel {version} 可以更新了",
                    "Tessel {version} is available"
                ),
            )
            .detail(tr(
                "在托盘菜单里点\"下载新版本\"",
                "Use \"Download\" in the tray menu",
            )),
            cx,
        );
    }

    fn show_toast(&self, notice: Notice, cx: &mut Context<Self>) {
        if let Some(toast) = &self.toast {
            let position = self.config.toast_position;
            toast.update(cx, |t, cx| t.show(notice, position, cx));
        }
    }

    /// 采集线程写入了新内容。`notify`：用户自己复制的（不是 Tessel 写回的），提示"已复制"；
    /// `copied`：用户复制（或手动读取）的记录 UUID，队列模式下排到粘贴队列末尾；
    /// `reflowed`：复制时自动修复了断行，把修复后的写回剪贴板
    pub fn on_clipboard_changed(
        &mut self,
        notify: bool,
        copied: Option<String>,
        reflowed: Option<Reflowed>,
        cx: &mut Context<Self>,
    ) {
        let reflowed = reflowed.filter(|r| {
            if tessel_clipboard::sequence_number() != r.sequence {
                debug_log("[reflow] 剪贴板又变了，不写回修复后的文字".into());
                return false;
            }
            match self.write_text(&r.fixed) {
                Ok(()) => true,
                Err(err) => {
                    log_line(format!("[reflow] 写回修复后的文字失败：{err}"));
                    false
                }
            }
        });
        let mut queued = None;
        if self.queue_mode
            && let Some(uuid) = &copied
        {
            enqueue_copy(&mut self.queue, &mut self.last_auto_copy, uuid.clone());
            queued = Some(self.queue.len());
            debug_log(format!(
                "[queue] 队列模式：已排队，共 {} 条",
                self.queue.len()
            ));
        }
        if self.visible {
            self.refresh_after_capture(cx);
            if let Some(n) = queued {
                self.status = Some(
                    trf!(
                        "已加入粘贴队列 · 第 {n} 条",
                        "Added to the paste queue · #{n}"
                    )
                    .into(),
                );
                cx.notify();
            }
            if reflowed.is_none() {
                return;
            }
        }
        // 修复了断行时总是提示一下（剪贴板里的文字被改过了，要让用户知道、能还原）
        if notify
            && (self.config.copy_toast || reflowed.is_some())
            && let Some(uuid) = copied
            && let Ok(Some(clip)) = self.store.get(&uuid)
        {
            let mut notice = Notice::copied(&clip);
            if let Some(r) = reflowed {
                notice.title = if queued.is_some() {
                    tr("已修复断行", "Line breaks fixed")
                } else {
                    tr("已复制，已修复断行", "Copied, line breaks fixed")
                }
                .into();
                let popup = cx.entity().downgrade();
                let queued_uuid = queued.map(|_| uuid.clone());
                notice = notice.action(tr("还原", "Undo"), move |cx| {
                    let _ = popup.update(cx, |this, cx| {
                        this.undo_reflow(&r, queued_uuid.as_deref(), cx)
                    });
                });
            } else if queued.is_some() {
                notice.title = tr("已复制，已排队", "Copied and queued").into();
            }
            if let Some(n) = queued {
                notice.tag = Some(trf!("队列第 {n} 条", "queue #{n}").into());
                // 只是想普通地复制粘贴一下：一键从队列里拿掉
                let popup = cx.entity().downgrade();
                notice = notice.action(tr("不排队", "Unqueue"), move |cx| {
                    let _ = popup.update(cx, |this, cx| this.unqueue_copied(&uuid, cx));
                });
            }
            self.show_toast(notice, cx);
        }
    }

    /// 提示上的"还原"：把复制的原文放回剪贴板，原文也记进历史（带上来源应用）
    fn undo_reflow(&mut self, r: &Reflowed, queued: Option<&str>, cx: &mut Context<Self>) {
        let original = r.original.as_str();
        let recorded = self.store.record(tessel_core::NewClip {
            payload: tessel_core::Payload::Text(r.original.clone()),
            rich: Default::default(),
            source: r.source.clone(),
            from_self: false,
        });
        let recorded = recorded.and_then(|seq| match seq {
            Some(seq) if queued.is_some() => self.store.uuid_at(seq),
            _ => Ok(None),
        });
        if let Err(err) = &recorded {
            log_line(format!("[reflow] 记录原文失败：{err}"));
        }
        let notice = match self.write_text(original) {
            Ok(()) => {
                // 只替换刚才排队的那条，保留队列里此前相同的文字。
                if let (Some(fixed), Ok(Some(id))) = (queued, recorded)
                    && let Some(tail) = self.queue.back_mut()
                    && tail == fixed
                {
                    self.last_auto_copy = Some(id.clone());
                    *tail = id;
                    cx.notify();
                }
                log_line("[reflow] 提示上点了还原".into());
                Notice::new(
                    Tone::Info,
                    Lucide::Undo2,
                    tr("已还原成复制的原文", "Restored the original text"),
                )
                .detail(toast::text_summary(original))
            }
            Err(err) => Notice::new(
                Tone::Warning,
                Lucide::TriangleAlert,
                tr("还原失败", "Could not restore"),
            )
            .detail(err),
        };
        self.show_toast(notice, cx);
    }

    /// 提示上的"不排队"：把刚排进去的这条（队列里最后出现的那次）拿掉
    fn unqueue_copied(&mut self, uuid: &str, cx: &mut Context<Self>) {
        let Some(i) = self.queue.iter().rposition(|u| u == uuid) else {
            return;
        };
        self.queue.remove(i);
        log_line(format!(
            "[queue] 提示上点了不排队 · 还剩 {} 条",
            self.queue.len()
        ));
        self.show_toast(
            Notice::new(
                Tone::Info,
                Lucide::ListX,
                tr("已移出粘贴队列", "Removed from the paste queue"),
            )
            .detail(if self.queue.is_empty() {
                tr("队列空了", "The queue is empty").to_string()
            } else {
                trf!("还剩 {} 条", "{} left", self.queue.len())
            }),
            cx,
        );
        cx.notify();
    }

    pub fn set_clipboard_now(&mut self, now: ClipboardNow) {
        self.clipboard_now = now;
    }

    /// 根据写入前的剪贴板序号选择恢复来源，未采集或带隐私标记的内容不能恢复。
    fn queue_original(&self) -> Option<String> {
        let recorded = self.clipboard_now.lock().ok();
        PendingRestore::original_for(
            self.restore.as_ref(),
            recorded.as_deref().and_then(Option::as_ref),
            tessel_clipboard::sequence_number(),
        )
    }

    /// 粘贴队列粘完一会儿后把剪贴板恢复成原来的内容（连续粘贴时等最后一次）
    fn schedule_restore(&mut self, pending: PendingRestore, cx: &mut Context<Self>) {
        self.restore = Some(pending);
        self.restore_generation += 1;
        let generation = self.restore_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RESTORE_DELAY).await;
            let _ = this.update(cx, |this, _| {
                if this.restore_generation == generation {
                    this.restore_clipboard();
                }
            });
        })
        .detach();
    }

    fn restore_clipboard(&mut self) {
        let Some(pending) = self.restore.take() else {
            return;
        };
        if !pending.changed {
            return;
        }
        // 粘贴之后用户又复制了别的：那才是用户现在想要的，不覆盖
        if tessel_clipboard::sequence_number() != pending.written {
            debug_log("[queue] 粘贴后剪贴板又变了，不恢复".into());
            return;
        }
        let Ok(Some(clip)) = self.store.get(&pending.original) else {
            return;
        };
        match self.write_to_clipboard(&clip, false) {
            Ok(()) => debug_log(format!("[queue] 已恢复剪贴板 · {}", clip.kind.label())),
            Err(err) => log_line(format!("[queue] 恢复剪贴板失败：{err}")),
        }
    }

    /// 托盘"读取当前剪贴板"的结果
    pub fn on_manual_capture(&mut self, outcome: CaptureOutcome, cx: &mut Context<Self>) {
        let warn = |title: &'static str, detail: &'static str| {
            Notice::new(Tone::Warning, Lucide::ClipboardPaste, title).detail(detail)
        };
        let notice = match outcome {
            CaptureOutcome::Recorded => {
                let mut notice = Notice::new(
                    Tone::Success,
                    Lucide::ClipboardPaste,
                    tr("已读取当前剪贴板", "Captured the clipboard"),
                );
                if let Ok(latest) = self.store.search("", Filter::All, 1)
                    && let Some(clip) = latest.first()
                {
                    notice = notice.tag(clip.kind.label()).detail(toast::summary(clip));
                }
                notice
            }
            CaptureOutcome::Empty => warn(
                tr("剪贴板是空的", "The clipboard is empty"),
                tr("没有可以记录的内容", "There is nothing to capture"),
            ),
            CaptureOutcome::Private => warn(
                tr("没有记录：内容带隐私标记", "Not captured: marked private"),
                tr(
                    "密码管理器等程序要求不记录这条内容",
                    "The app that copied it (e.g. a password manager) asked not to record it",
                ),
            ),
            CaptureOutcome::Ignored => warn(
                tr("没有记录：来自忽略的应用", "Not captured: ignored app"),
                tr(
                    "可以在设置的\"忽略的应用\"里修改",
                    "You can change this under \"Ignored apps\" in Settings",
                ),
            ),
            CaptureOutcome::Paused => warn(
                tr("暂停记录中", "Recording is paused"),
                tr(
                    "在托盘菜单里恢复记录",
                    "Resume recording from the tray menu",
                ),
            ),
            CaptureOutcome::Unsupported => warn(
                tr("没有可记录的内容", "Nothing to capture"),
                tr(
                    "剪贴板是空的或格式不支持",
                    "The clipboard is empty or holds an unsupported format",
                ),
            ),
            CaptureOutcome::Busy => warn(
                tr("剪贴板正被其他程序占用", "The clipboard is busy"),
                tr("请稍后再试", "Please try again in a moment"),
            ),
        };
        if self.visible {
            self.refresh_after_capture(cx);
            self.status = Some(notice.title.clone());
            cx.notify();
        } else {
            self.show_toast(notice, cx);
        }
    }

    /// 托盘里的"队列模式"勾选项：界面里切换时同步它
    pub fn on_queue_mode_changed(&mut self, hook: Box<dyn Fn(bool)>) {
        self.queue_mode_hook = Some(hook);
    }

    /// 开关队列模式（托盘、Ctrl+Shift+Q、标题栏按钮）
    pub fn set_queue_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        self.queue_mode = on;
        self.last_auto_copy = None;
        if let Some(hook) = &self.queue_mode_hook {
            hook(on);
        }
        let (title, detail) = if on {
            (
                tr("队列模式已开启", "Queue mode on"),
                trf!(
                    "之后复制的内容会自动排进粘贴队列 · {}",
                    "Everything you copy now joins the paste queue · {}",
                    self.queue_hotkey_hint()
                ),
            )
        } else {
            (
                tr("队列模式已关闭", "Queue mode off"),
                if self.queue.is_empty() {
                    tr("复制的内容不再自动排队", "Copies no longer join the queue").to_string()
                } else {
                    trf!(
                        "队列里还有 {} 条，仍可按热键粘贴",
                        "{} still in the queue; the hotkey still pastes them",
                        self.queue.len()
                    )
                },
            )
        };
        log_line(format!("[queue] 队列模式 {}", if on { "开" } else { "关" }));
        if self.visible {
            // 底栏放不下完整说明（旁边的"队列模式 · N"标签已经说明了状态）
            self.status = Some(title.into());
            cx.notify();
        } else {
            self.show_toast(
                Notice::new(Tone::Info, Lucide::ListPlus, title).detail(detail),
                cx,
            );
        }
    }

    /// 弹窗的窗口句柄（隐藏时也有效）
    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    /// 弹窗正在显示时返回它的窗口句柄（设置窗口要在它的位置打开）
    pub fn visible_hwnd(&self) -> Option<isize> {
        self.visible.then_some(self.hwnd)
    }

    /// 托盘"重置窗口位置和大小"：回到默认位置（鼠标所在屏幕的偏上位置）和默认大小
    pub fn reset_position(&mut self) {
        self.user_pos = None;
        win::set_client_logical_size(self.hwnd, design::WINDOW_W, design::WINDOW_H);
        if let Some(path) = &self.size_file
            && let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            log_line(format!("[size] ⚠ 删除保存的窗口大小失败：{e}"));
        }
        self.saved_size = None;
    }

    /// 从设置窗口返回：弹窗出现在设置窗口现在的位置，看起来是同一个窗口在翻页。
    /// `remember`：用户拖动过设置窗口，当作拖动了弹窗，以后也用这个位置；
    /// 否则只有这一次，下次按热键还在原来的地方弹出。
    pub fn take_position_of(&mut self, other: isize, remember: bool) {
        // 设置窗口是按弹窗的大小打开的；用户改过它的大小，弹窗也跟着变（看起来是同一个窗口）
        win::copy_size(self.hwnd, other);
        let Some(target) = win::pos_centered_over(self.hwnd, other) else {
            return;
        };
        if remember {
            self.user_pos = Some(target);
        } else {
            self.next_pos = Some(target);
        }
        // 弹窗可能还显示着（被设置窗口挡住），直接挪过去
        if self.visible {
            win::move_to(self.hwnd, target);
            self.placed_at = Some(target);
            self.next_pos = None;
        }
    }

    /// 托盘点击、再次启动：只负责显示，已经显示时保持不动
    /// 已经显示但没有被激活（唤起方没有前台权限时 SetForegroundWindow 会失败）也重新显示，
    /// 否则弹窗既拿不到键盘，也收不到"失去激活"事件，会一直挂在那里
    pub fn show_if_hidden(&mut self, t0: Instant, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible && self.keep_on_top {
            // 钉住时一直显示着，只是切回来，不清空正在看的内容
            win::show_and_focus(self.hwnd);
        } else if !self.visible || !window.is_window_active() {
            self.show(t0, window, cx);
        }
    }

    pub fn toggle(&mut self, t0: Instant, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible && self.keep_on_top && !window.is_window_active() {
            // 钉住的弹窗在别的窗口后面等着：热键把它切回前台，而不是收起
            win::show_and_focus(self.hwnd);
        } else if self.visible {
            self.hide(true, cx);
        } else {
            self.show(t0, window, cx);
        }
    }

    fn show(&mut self, t0: Instant, window: &mut Window, cx: &mut Context<Self>) {
        let prev = win::foreground();
        self.prev_foreground = (prev != self.hwnd && prev != 0).then_some(prev);
        self.visible = true;
        self.menu = None;
        self.editing = None;
        self.snippet_draft = None;
        self.note_for = None;
        self.selected = 0;
        self.filter_ix = 0;
        self.status = None;
        self.show_count += 1;
        self.query.clear();
        self.highlight.clear();
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.refresh(cx);

        // 用户拖动过就沿用那个位置（如果还在某块屏幕上），否则放在鼠标所在屏幕的偏上位置
        let once = self.next_pos.take().filter(|&p| win::is_on_screen(p));
        match once.or(self.user_pos.filter(|&p| win::is_on_screen(p))) {
            Some(pos) => win::move_to(self.hwnd, pos),
            None => {
                self.user_pos = None;
                win::center_on_cursor_monitor(self.hwnd);
            }
        }
        self.placed_at = win::window_pos(self.hwnd);

        // 注意：不要调用 window.activate_window()。GPUI 在 Windows 上的实现是异步的，
        // 会重新应用创建时的窗口位置状态，还会注入一次 Alt 键。收到 WM_HOTKEY 时我们本身就有前台权限。
        if !win::show_and_focus(self.hwnd) {
            log_line("[show] ⚠ SetFocus 之后键盘焦点仍不在弹窗上".into());
        }
        self.search.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus(window, cx);
        });

        let shown = t0.elapsed();
        let view = cx.entity().downgrade();
        window.on_next_frame(move |_window, cx| {
            let frame = t0.elapsed();
            let _ = view.update(cx, |_, _| {
                log_line(format!(
                    "[show] 热键→ShowWindow {:.1}ms · 热键→首帧 {:.1}ms",
                    shown.as_secs_f64() * 1000.0,
                    frame.as_secs_f64() * 1000.0,
                ));
            });
        });
        cx.notify();
    }

    fn remember_position(&mut self) {
        let current = win::window_pos(self.hwnd);
        if current.is_some() && current != self.placed_at {
            self.user_pos = current;
        }
    }

    /// `restore_focus`：Esc / 热键关闭时把焦点还给之前的窗口；点击外部时不需要
    fn hide(&mut self, restore_focus: bool, cx: &mut Context<Self>) {
        if !self.visible {
            return;
        }
        self.remember_position();
        self.save_size();
        self.visible = false;
        self.menu = None;
        // 没保存的修改直接丢弃（点到外面、按热键关闭时）
        self.editing = None;
        self.snippet_draft = None;
        self.note_for = None;
        self.qr = None;
        win::hide(self.hwnd);
        if restore_focus && let Some(prev) = self.prev_foreground {
            win::focus(prev);
        }
        let (ws, private) = win::memory_mb();
        debug_log(format!("[hide] 工作集 {ws:.1}MB · 私有 {private:.1}MB"));
        cx.notify();
    }

    /// `plain`：只写纯文本，丢掉 HTML / RTF 格式
    fn write_to_clipboard(&self, clip: &Clip, plain: bool) -> Result<(), String> {
        let owner = Some(self.hwnd);
        match clip.kind {
            Kind::File => {
                tessel_clipboard::write(owner, WriteContent::Files(clip.files().collect()))
            }
            Kind::Image => {
                let path = &clip
                    .image
                    .as_ref()
                    .ok_or(tr("图片文件丢失", "Image file is missing"))?
                    .path;
                let png = std::fs::read(path)
                    .map_err(|e| trf!("读取图片失败：{e}", "Could not read the image: {e}"))?;
                tessel_clipboard::write(owner, WriteContent::ImagePng(&png))
            }
            _ if clip.has_rich && !plain => {
                let rich = self
                    .store
                    .rich_formats(&clip.uuid)
                    .map_err(|e| trf!("读取格式失败：{e}", "Could not read the formatting: {e}"))?;
                tessel_clipboard::write(
                    owner,
                    WriteContent::RichText {
                        text: &clip.content,
                        html: rich.html.as_deref(),
                        rtf: rich.rtf.as_deref(),
                    },
                )
            }
            _ => tessel_clipboard::write(owner, WriteContent::Text(&clip.content)),
        }
    }

    fn paste(&mut self, pos: usize, plain: bool, cx: &mut Context<Self>) {
        if let Some(clip) = self.full_clip(pos) {
            self.paste_clip(&clip, plain, cx);
        }
    }

    fn paste_clip(&mut self, clip: &Clip, plain: bool, cx: &mut Context<Self>) {
        if let Some(e) = self.snippet_expansion(clip) {
            self.paste_text_at(&e.text, "片段", e.cursor_back, cx);
            return;
        }
        let t0 = Instant::now();
        let written = self.write_to_clipboard(clip, plain);
        let what = format!(
            "{}{}",
            clip.kind.label(),
            if plain { "（纯文本）" } else { "" }
        );
        self.deliver(written, &what, t0, 0, cx);
    }

    /// 粘贴一段生成的文本（转换结果、文件路径）
    fn paste_text(&mut self, text: &str, what: &str, cx: &mut Context<Self>) {
        self.paste_text_at(text, what, 0, cx);
    }

    /// `cursor_back`：粘贴后按几次 ←（片段里的 `{cursor}`）
    fn paste_text_at(
        &mut self,
        text: &str,
        what: &str,
        cursor_back: usize,
        cx: &mut Context<Self>,
    ) {
        let t0 = Instant::now();
        let written = self.write_text(text);
        self.deliver(written, what, t0, cursor_back, cx);
    }

    /// 写入纯文本。Windows 剪贴板文本惯用 CRLF。
    fn write_text(&self, text: &str) -> Result<(), String> {
        let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        tessel_clipboard::write(Some(self.hwnd), WriteContent::Text(&text))
    }

    /// 片段带变量时，展开后的文本；其他记录返回 `None`（按原样粘贴，保留格式）
    fn snippet_expansion(&self, clip: &Clip) -> Option<Expanded> {
        self.render_snippet(clip, template::expand)
    }

    fn render_snippet<T>(
        &self,
        clip: &Clip,
        render: impl FnOnce(&str, &template::Context) -> T,
    ) -> Option<T> {
        if !clip.snippet || !template::has_variables(&clip.content) {
            return None;
        }
        let clipboard = if clip.content.contains("{clipboard}") || clip.content.contains("{剪贴板}")
        {
            self.store
                .latest_template_text(&clip.uuid)
                .ok()
                .flatten()
                .unwrap_or_default()
        } else {
            String::new()
        };
        Some(render(
            &clip.content,
            &template::Context {
                now: win::local_time(),
                clipboard: &clipboard,
            },
        ))
    }

    /// 只复制到剪贴板，关闭弹窗，由用户自己粘贴
    fn copy_only(&mut self, pos: usize, cx: &mut Context<Self>) {
        let Some(clip) = self.full_clip(pos) else {
            return;
        };
        let written = match self.snippet_expansion(&clip) {
            Some(e) => self.write_text(&e.text),
            None => self.write_to_clipboard(&clip, false),
        };
        match written {
            Ok(()) if self.keep_on_top => {
                self.status = Some(tr("已复制到剪贴板", "Copied to clipboard").into());
                cx.notify();
            }
            Ok(()) => self.hide(true, cx),
            Err(err) => {
                self.status = Some(
                    trf!(
                        "写入剪贴板失败：{err}",
                        "Could not write to the clipboard: {err}"
                    )
                    .into(),
                );
                cx.notify();
            }
        }
    }

    /// 已经写好剪贴板之后：切回原窗口并粘贴（或者按设置只复制）
    fn deliver(
        &mut self,
        written: Result<(), String>,
        what: &str,
        t0: Instant,
        cursor_back: usize,
        cx: &mut Context<Self>,
    ) -> Delivery {
        if let Err(err) = written {
            self.status = Some(
                trf!(
                    "写入剪贴板失败：{err}",
                    "Could not write to the clipboard: {err}"
                )
                .into(),
            );
            cx.notify();
            return Delivery::Failed;
        }
        // 设置为"只复制"时：关闭弹窗、把焦点还回去，由用户自己粘贴
        if !self.config.auto_paste && !self.keep_on_top {
            self.hide(true, cx);
            return Delivery::Copied;
        }
        // 钉住时粘到用户最近在用的窗口，弹窗留在原处
        let target = if !self.config.auto_paste {
            None
        } else if self.keep_on_top {
            win::last_other_foreground().or(self.prev_foreground)
        } else {
            self.prev_foreground.take()
        };
        let Some(target) = target else {
            self.status = Some(tr("已复制到剪贴板", "Copied to clipboard").into());
            cx.notify();
            return Delivery::Copied;
        };
        if !self.keep_on_top {
            self.remember_position();
            self.visible = false;
            win::hide(self.hwnd);
        }
        let report = win::restore_and_paste(target);
        if report.sent && cursor_back > 0 && win::foreground() == target {
            win::send_left(cursor_back);
        }
        log_line(format!(
            "[paste] {} {} → 「{}」· 切换焦点 {:.1}ms · 总耗时 {:.1}ms",
            if report.sent {
                "✅"
            } else {
                "❌ 未能向目标窗口发送粘贴按键"
            },
            what,
            report.target_title,
            report.focus_ms,
            t0.elapsed().as_secs_f64() * 1000.0,
        ));
        cx.notify();
        if report.sent {
            Delivery::Pasted
        } else {
            self.show_toast(
                Notice::new(
                    Tone::Warning,
                    Lucide::TriangleAlert,
                    tr("未能自动粘贴", "Could not paste automatically"),
                )
                .detail(tr(
                    "请确认目标窗口后重试",
                    "Check the target window and try again",
                )),
                cx,
            );
            Delivery::Failed
        }
    }

    // ── 粘贴队列 ──

    /// 队列热键的文字（提示用）
    fn queue_hotkey_hint(&self) -> String {
        if self.config.queue_hotkey.is_empty() {
            tr(
                "先在设置里设定粘贴队列热键",
                "set a paste-queue hotkey in Settings first",
            )
            .into()
        } else {
            trf!("{} 粘贴", "{} to paste", self.config.queue_hotkey)
        }
    }

    /// 把第 `pos` 条加入 / 移出粘贴队列
    fn toggle_queue(&mut self, pos: usize, cx: &mut Context<Self>) {
        let Some(clip) = self.items.get(pos) else {
            return;
        };
        let status = if let Some(i) = self.queue.iter().position(|u| *u == clip.uuid) {
            self.queue.remove(i);
            if self.queue.is_empty() {
                tr("已移出，粘贴队列空了", "Removed; the paste queue is empty").to_string()
            } else {
                trf!(
                    "已移出粘贴队列 · 还有 {} 条",
                    "Removed from the queue · {} left",
                    self.queue.len()
                )
            }
        } else {
            self.queue.push_back(clip.uuid.clone());
            trf!(
                "已排队第 {} 条 · {}",
                "Queued as #{} · {}",
                self.queue.len(),
                self.queue_hotkey_hint()
            )
        };
        self.status = Some(status.into());
        cx.notify();
    }

    fn on_toggle_queue_mode(
        &mut self,
        _: &ToggleQueueMode,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_queue_mode(!self.queue_mode, cx);
    }

    /// 整个粘贴队列合并成一次粘贴（动作菜单）。文字和文件路径合并；
    /// 图片合并不进文字，留在队列里继续用队列热键粘贴
    fn paste_whole_queue(&mut self, layout: Layout, cx: &mut Context<Self>) {
        self.queue_requests.cancel();
        let t0 = Instant::now();
        let mut texts = Vec::new();
        let mut images = VecDeque::new();
        for uuid in &self.queue {
            // 排队之后被删掉的记录直接跳过
            let clip = match self.store.get(uuid) {
                Ok(Some(clip)) => clip,
                Ok(None) => continue,
                Err(err) => {
                    return self.set_status(
                        trf!(
                            "合并失败，队列已保留 · {err}",
                            "Merge failed, queue kept · {err}"
                        ),
                        cx,
                    );
                }
            };
            match clip.kind {
                Kind::Image => images.push_back(uuid.clone()),
                Kind::File => texts.push(clip.files().collect::<Vec<_>>().join("\n")),
                _ => texts.push(
                    self.snippet_expansion(&clip)
                        .map_or_else(|| clip.content.clone(), |e| e.text),
                ),
            }
        }
        if texts.is_empty() {
            self.queue = images;
            self.status = Some(if self.queue.is_empty() {
                tr("粘贴队列是空的", "The paste queue is empty").into()
            } else {
                tr(
                    "队列里只有图片，图片不能合并成文字；请用队列热键逐条粘贴",
                    "Only images are queued; images can't be merged, paste them one by one with the queue hotkey",
                )
                .into()
            });
            cx.notify();
            return;
        }
        let combined = combine::combine(&texts, layout);
        let text = combined.text.replace('\n', "\r\n");
        let html = combined.html.as_deref().map(combine::cf_html);
        let original = self.queue_original();
        let written = tessel_clipboard::write(
            Some(self.hwnd),
            WriteContent::RichText {
                text: &text,
                html: html.as_deref(),
                rtf: None,
            },
        );
        // 切换焦点和发送按键需要时间，期间的新复制不能当成本次写入。
        let sequence = tessel_clipboard::sequence_number();
        let what = match layout {
            Layout::Lines => "合并的队列",
            Layout::Row => "队列（表格一行）",
            Layout::Column => "队列（表格一列）",
        };
        let delivery = self.deliver(written, what, t0, 0, cx);
        if delivery == Delivery::Failed {
            return;
        }
        if delivery == Delivery::Pasted
            && let Some(original) = original
        {
            self.schedule_restore(PendingRestore::after_paste(original, sequence, None), cx);
        }
        let n = texts.len();
        log_line(format!(
            "[queue] 合并 {n} 条（{layout:?}）· 留下 {} 张图片",
            images.len()
        ));
        self.queue = images;
        cx.notify();
        if !self.queue.is_empty() {
            self.show_toast(
                Notice::new(
                    Tone::Info,
                    Lucide::ListOrdered,
                    if delivery == Delivery::Pasted {
                        trf!("已合并粘贴 {n} 条", "Pasted {n} items at once")
                    } else {
                        trf!("已合并复制 {n} 条", "Copied {n} items at once")
                    },
                )
                .detail(trf!(
                    "{} 张图片不能合并，还留在队列里",
                    "{} images can't be merged and stay queued",
                    self.queue.len()
                )),
                cx,
            );
        }
    }

    fn clear_queue(&mut self, cx: &mut Context<Self>) {
        self.queue.clear();
        self.queue_requests.cancel();
        self.status = Some(tr("已清空粘贴队列", "Paste queue cleared").into());
        cx.notify();
    }

    /// 队列热键：粘贴队列里的下一条到当前窗口。
    /// 按下热键就粘贴，不等用户松开修饰键（见 `win::send_paste_over_held_modifiers`）。
    /// 连续按的话一条一条来，中间隔一小段时间，让目标程序先读完剪贴板。
    pub fn paste_next(&mut self, pressed: Instant, foreground: isize, cx: &mut Context<Self>) {
        if foreground == 0 || win::foreground() != foreground {
            return self.queue_failed(tr("前台窗口已切换", "The active window changed"), cx);
        }
        let target = if foreground == self.hwnd {
            // 在弹窗按下时，先把焦点还给原窗口。不能把弹窗自己当作粘贴目标。
            let target = if self.keep_on_top {
                win::last_other_foreground().or(self.prev_foreground)
            } else {
                self.prev_foreground
            };
            let Some(target) = target.filter(|&t| self.visible && t != 0 && t != self.hwnd) else {
                return self.queue_failed(tr("没有粘贴目标", "No target window"), cx);
            };
            if self.keep_on_top {
                win::focus(target);
            } else {
                self.hide(true, cx);
            }
            target
        } else {
            if self.visible && !self.keep_on_top {
                self.hide(false, cx);
            }
            foreground
        };
        if !self.queue_requests.start_or_defer(target) {
            return;
        }
        debug_log(format!(
            "[queue] 热键 → 主线程收到 {}ms",
            pressed.elapsed().as_millis()
        ));
        self.paste_queue_head(target, cx);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(300))
                    .await;
                let again = this
                    .update(cx, |this, cx| {
                        let Some(target) = this.queue_requests.take_next() else {
                            return false;
                        };
                        this.paste_queue_head(target, cx);
                        true
                    })
                    .unwrap_or(false);
                if !again {
                    break;
                }
            }
        })
        .detach();
    }

    fn queue_failed(&mut self, err: impl std::fmt::Display, cx: &mut Context<Self>) {
        // 连按时也停在失败的这一条，避免后面的内容填错位置。
        self.queue_requests.cancel();
        log_line(format!("[queue] 粘贴失败：{err}"));
        self.show_toast(
            Notice::new(
                Tone::Warning,
                Lucide::ListOrdered,
                tr("粘贴失败，队列已保留", "Paste failed, queue kept"),
            )
            .detail(trf!(
                "再按队列热键重试 · {err}",
                "Retry with the queue hotkey · {err}"
            )),
            cx,
        );
        cx.notify();
    }

    fn paste_queue_head(&mut self, target: isize, cx: &mut Context<Self>) {
        // 连按的下一条可能已等了几百毫秒，切换窗口后不动剪贴板和队首。
        if win::foreground() != target {
            return self.queue_failed(tr("前台窗口已切换", "The active window changed"), cx);
        }
        while let Some(uuid) = self.queue.front() {
            let clip = match self.store.get(uuid) {
                Ok(Some(clip)) => clip,
                Ok(None) => {
                    self.queue.pop_front();
                    continue;
                }
                Err(err) => return self.queue_failed(err, cx),
            };
            // 文件：排队之后被删除、移走的不再粘贴（粘出去的会是一个打不开的引用）
            let (present, missing): (Vec<&str>, Vec<&str>) = if clip.kind == Kind::File {
                clip.files().partition(|p| std::path::Path::new(p).exists())
            } else {
                Default::default()
            };
            if clip.kind == Kind::File && present.is_empty() {
                self.queue.pop_front();
                self.show_toast(
                    Notice::new(
                        Tone::Warning,
                        Lucide::ListOrdered,
                        tr("文件已经不在了，跳过这一条", "Files are gone; skipped"),
                    )
                    .detail(toast::summary(&clip))
                    .tag(trf!("还剩 {} 条", "{} left", self.queue.len())),
                    cx,
                );
                cx.notify();
                return;
            }
            let expansion = self.snippet_expansion(&clip);
            // 跳过失效文件或写入失败时，不打断上一次粘贴的恢复定时器。
            let original = self.queue_original();
            let t_write = Instant::now();
            let written = match &expansion {
                Some(e) => self.write_text(&e.text),
                None if !missing.is_empty() => {
                    tessel_clipboard::write(Some(self.hwnd), WriteContent::Files(present))
                }
                None => self.write_to_clipboard(&clip, false),
            };
            if written.is_ok()
                && let Some(original) = original
            {
                let unmodified =
                    (expansion.is_none() && missing.is_empty()).then_some(clip.uuid.as_str());
                let pending = PendingRestore::after_paste(
                    original,
                    tessel_clipboard::sequence_number(),
                    unmodified,
                );
                self.schedule_restore(pending, cx);
            }
            debug_log(format!(
                "[queue] 写剪贴板 {}ms",
                t_write.elapsed().as_millis()
            ));
            let notice = match written {
                Ok(()) => {
                    if !win::send_paste_over_held_modifiers(
                        target,
                        expansion.as_ref().map_or(0, |e| e.cursor_back),
                    ) {
                        return self.queue_failed(
                            tr(
                                "未能向目标窗口发送粘贴按键",
                                "Could not send paste to the target window",
                            ),
                            cx,
                        );
                    }
                    self.queue.pop_front();
                    log_line(format!(
                        "[queue] 粘贴{} → 「{}」· 还剩 {} 条",
                        clip.kind.label(),
                        win::window_title(target),
                        self.queue.len()
                    ));
                    let left = self.queue.len();
                    Notice::new(
                        if left == 0 { Tone::Success } else { Tone::Info },
                        Lucide::ListOrdered,
                        if left == 0 {
                            tr("队列已全部粘贴", "Queue finished")
                        } else {
                            tr("已粘贴", "Pasted")
                        },
                    )
                    .tag(if left == 0 {
                        tr("最后一条", "last one").to_string()
                    } else {
                        trf!("还剩 {left} 条", "{left} left")
                    })
                    .detail(toast::summary(&clip))
                }
                Err(err) => return self.queue_failed(err, cx),
            };
            self.show_toast(notice, cx);
            cx.notify();
            return;
        }
        self.queue_requests.cancel();
        cx.notify();
        self.show_toast(
            Notice::new(
                Tone::Warning,
                Lucide::ListOrdered,
                tr("粘贴队列是空的", "The paste queue is empty"),
            )
            .detail(if self.queue_mode {
                tr(
                    "队列模式开着：复制的内容会自动排队",
                    "Queue mode is on: what you copy is queued automatically",
                )
            } else {
                tr(
                    "在 Tessel 里选中记录按 Ctrl+Q，或开启队列模式（Ctrl+Shift+Q）",
                    "Press Ctrl+Q on an item in Tessel, or turn on queue mode (Ctrl+Shift+Q)",
                )
            }),
            cx,
        );
    }

    // ── 编辑 ──

    fn start_edit(&mut self, pos: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = self.full_clip(pos) else {
            return;
        };
        if matches!(clip.kind, Kind::Image | Kind::File) {
            self.status = Some(tr("图片和文件不能编辑", "Images and files can't be edited").into());
            cx.notify();
            return;
        }
        self.menu = None;
        self.selected = pos;
        self.editing = Some(clip.uuid.clone());
        self.status = None;
        if clip.snippet {
            self.begin_snippet(
                &clip.uuid,
                clip.note.as_deref().unwrap_or_default(),
                window,
                cx,
            );
        }
        self.editor.update(cx, |state, cx| {
            state.set_value(clip.content.replace("\r\n", "\n"), window, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = None;
        self.snippet_draft = None;
        self.search.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    /// 保存修改；`then_paste`：保存后直接粘贴
    fn save_edit(&mut self, then_paste: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(uuid) = self.editing.clone() else {
            return;
        };
        if uuid == NEW_SNIPPET {
            self.save_new_snippet(then_paste, window, cx);
            return;
        }
        let Ok(Some(original)) = self.store.get(&uuid) else {
            self.status = Some(tr("这条记录已经不存在了", "This item no longer exists").into());
            self.cancel_edit(window, cx);
            return;
        };
        let mut text = self.editor.read(cx).value().to_string();
        if text.trim().is_empty() {
            self.status = Some(
                tr(
                    "内容不能为空（要删除这条记录，请按 Esc 后再按 Shift+Del）",
                    "The content can't be empty (to delete the item, press Esc and then Shift+Del)",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        // 编辑框里统一用 \n；原文是 Windows 换行就还原回去
        if original.content.contains("\r\n") {
            text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        if text != original.content {
            match self.store.update_text(&uuid, &text) {
                Ok(Some(_)) => self.status = Some(tr("已保存修改", "Changes saved").into()),
                Ok(None) => {
                    self.status = Some(tr("这条记录不能修改", "This item can't be edited").into());
                    cx.notify();
                    return;
                }
                Err(err) => {
                    self.status = Some(trf!("保存失败：{err}", "Could not save: {err}").into());
                    cx.notify();
                    return;
                }
            }
        }
        if !self.save_snippet_details(&uuid, false, cx) {
            return;
        }
        self.editing = None;
        self.refresh(cx);
        self.select_uuid(&uuid);
        self.search.update(cx, |state, cx| state.focus(window, cx));
        if then_paste && let Ok(Some(clip)) = self.store.get(&uuid) {
            self.paste_clip(&clip, false, cx);
        }
    }

    // ── 片段 ──

    /// 新建片段：预览区变成空白的编辑框，保存后出现在"片段"分类里
    fn start_new_snippet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.editing = Some(NEW_SNIPPET.to_string());
        self.status = None;
        self.begin_snippet(NEW_SNIPPET, "", window, cx);
        self.editor.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    fn save_new_snippet(&mut self, then_paste: bool, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        if text.trim().is_empty() {
            self.status = Some(tr("片段内容不能为空", "The snippet can't be empty").into());
            cx.notify();
            return;
        }
        let uuid = match self.store.create_snippet(&text.replace('\n', "\r\n")) {
            Ok(Some(uuid)) => uuid,
            Ok(None) => return,
            Err(err) => {
                self.status = Some(trf!("保存失败：{err}", "Could not save: {err}").into());
                cx.notify();
                return;
            }
        };
        if !self.save_snippet_details(&uuid, true, cx) {
            return;
        }
        self.editing = None;
        self.refresh(cx);
        if !self.select_uuid(&uuid) {
            // 当前搜索或分类排除了新片段，切到片段列表，确保 F2 编辑的是刚保存的内容。
            self.search
                .update(cx, |state, cx| state.set_value("", window, cx));
            self.query.clear();
            self.highlight.clear();
            let snippets = Filter::ALL
                .iter()
                .position(|f| *f == Filter::Snippets)
                .unwrap();
            self.select_filter(snippets, cx);
            self.select_uuid(&uuid);
        }
        self.status = Some(
            tr(
                "已保存片段 · 输入 / 加名称快速查找",
                "Snippet saved · type / and its name to find it",
            )
            .into(),
        );
        self.search.update(cx, |state, cx| state.focus(window, cx));
        if then_paste && let Ok(Some(clip)) = self.store.get(&uuid) {
            self.paste_clip(&clip, false, cx);
        }
    }

    fn toggle_snippet(&mut self, pos: usize, cx: &mut Context<Self>) {
        let Some(clip) = self.items.get(pos) else {
            return;
        };
        let snippet = !clip.snippet;
        self.status = Some(match self.store.set_snippet(&clip.uuid, snippet) {
            Ok(()) if snippet => tr(
                "已存为片段 · Ctrl+E 插入变量、设置名称和快捷键",
                "Snippet saved · Ctrl+E to add variables, a name or a shortcut",
            )
            .into(),
            Ok(()) => tr("已取消片段", "No longer a snippet").into(),
            Err(err) => trf!("操作失败：{err}", "Failed: {err}").into(),
        });
        self.refresh(cx);
    }

    fn on_new_snippet(&mut self, _: &NewSnippet, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy() {
            self.start_new_snippet(window, cx);
        }
    }

    /// 正在编辑正文或备注：这时不响应列表上的快捷键
    fn busy(&self) -> bool {
        self.editing.is_some() || self.note_for.is_some() || self.qr.is_some()
    }

    // ── 备注 ──

    fn start_note(&mut self, pos: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = self.items.get(pos) else {
            return;
        };
        let (uuid, note) = (clip.uuid.clone(), clip.note.clone().unwrap_or_default());
        self.menu = None;
        self.selected = pos;
        self.note_for = Some(uuid);
        self.note_input.update(cx, |state, cx| {
            state.set_value(note, window, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    fn close_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.note_for = None;
        self.search.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn save_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(uuid) = self.note_for.clone() else {
            return;
        };
        let note = self.note_input.read(cx).value().to_string();
        self.status = Some(
            match self.store.set_note(&uuid, &note) {
                Ok(()) if note.trim().is_empty() => tr("已删除备注", "Note removed").to_string(),
                Ok(()) => tr("已保存备注", "Note saved").to_string(),
                Err(err) => trf!("保存备注失败：{err}", "Could not save the note: {err}"),
            }
            .into(),
        );
        self.close_note(window, cx);
        self.refresh(cx);
        self.select_uuid(&uuid);
    }

    fn on_edit_note(&mut self, _: &EditNote, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy() {
            self.start_note(self.selected, window, cx);
        }
    }

    fn on_save_note(&mut self, _: &SaveNote, window: &mut Window, cx: &mut Context<Self>) {
        self.save_note(window, cx);
    }

    fn on_cancel_note(&mut self, _: &CancelNote, window: &mut Window, cx: &mut Context<Self>) {
        self.close_note(window, cx);
    }

    fn on_toggle_queue(&mut self, _: &ToggleQueue, _: &mut Window, cx: &mut Context<Self>) {
        if !self.busy() {
            self.toggle_queue(self.selected, cx);
        }
    }

    /// Ctrl+C：预览区里选中了文字时，只复制选中的部分。
    /// 搜索框里有选中文字时由搜索框自己处理；两边都没选中时什么也不做。
    fn on_copy_selection(
        &mut self,
        _: &gpui_kit::base::input::Copy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = TextSelection::selected_text(window, cx);
        if text.trim().is_empty() {
            cx.propagate();
            return;
        }
        self.status = Some(match self.write_text(&text) {
            Ok(()) => trf!(
                "已复制选中的 {} 个字符",
                "Copied {} selected characters",
                text.chars().count()
            )
            .into(),
            Err(err) => trf!(
                "写入剪贴板失败：{err}",
                "Could not write to the clipboard: {err}"
            )
            .into(),
        });
        cx.notify();
    }

    fn on_start_edit(&mut self, _: &StartEdit, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy() {
            self.start_edit(self.selected, window, cx);
        }
    }

    fn on_save_edit(&mut self, _: &SaveEdit, window: &mut Window, cx: &mut Context<Self>) {
        self.save_edit(false, window, cx);
    }

    fn on_save_edit_and_paste(
        &mut self,
        _: &SaveEditAndPaste,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.save_edit(true, window, cx);
    }

    fn on_cancel_edit(&mut self, _: &CancelEdit, window: &mut Window, cx: &mut Context<Self>) {
        if !self.close_variables(cx) {
            self.cancel_edit(window, cx);
        }
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.items.len();
        if len == 0 || self.busy() || self.menu.is_some() {
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(len as isize) as usize;
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn move_page(&mut self, down: bool, cx: &mut Context<Self>) {
        if self.items.is_empty() || self.busy() || self.menu.is_some() {
            return;
        }
        let height = self.scroll.0.borrow().base_handle.bounds().size.height;
        self.selected = page_target(self.selected, self.items.len(), height, down);
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn on_focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy() && self.menu.is_none() {
            self.search.update(cx, |s, cx| {
                s.focus(window, cx);
                s.select_all(window, cx);
            });
        }
    }

    fn active_filter_ix(&self) -> usize {
        if snippets::phrase(&self.query).is_some() {
            Filter::ALL
                .iter()
                .position(|f| *f == Filter::Snippets)
                .unwrap()
        } else {
            self.filter_ix
        }
    }

    fn change_filter(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(name) = snippets::phrase(&self.query) {
            self.query = name.to_owned();
            self.search
                .update(cx, |s, cx| s.set_value(self.query.clone(), window, cx));
        }
        self.select_filter(ix, cx);
    }
    fn select_filter(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.filter_ix = ix % Filter::ALL.len();
        self.restart_search(cx);
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        let paused = !self.paused.load(Ordering::Relaxed);
        self.set_paused(paused, cx);
    }

    /// Ctrl+1–9 快速粘贴。数字键没有被其他组件绑定，用捕获阶段的按键监听即可。
    fn on_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if key != "escape" {
            self.close_variables(cx);
        }
        let mods = &event.keystroke.modifiers;
        debug_log(format!("[event] key_down {key:?} {mods:?}"));
        // 显示二维码时按任意键关闭（Esc 交给 Dismiss 处理，免得连弹窗一起关掉）
        if self.qr.is_some() && key != "escape" {
            self.qr = None;
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.menu.is_none()
            && !self.busy()
            && mods.control
            && !mods.alt
            && key.len() == 1
            && (b'1'..=b'9').contains(&key.as_bytes()[0])
        {
            self.paste((key.as_bytes()[0] - b'1') as usize, mods.shift, cx);
            cx.stop_propagation();
        }
    }

    fn on_select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(-1, cx);
    }

    fn on_select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(1, cx);
    }

    fn on_next_filter(&mut self, _: &NextFilter, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.change_filter(self.active_filter_ix() + 1, window, cx);
    }

    fn on_prev_filter(&mut self, _: &PrevFilter, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.change_filter(self.active_filter_ix() + Filter::ALL.len() - 1, window, cx);
    }

    fn on_dismiss(&mut self, _: &Dismiss, _: &mut Window, cx: &mut Context<Self>) {
        // 先关掉二维码，再按一次才关弹窗
        if self.qr.take().is_some() {
            cx.notify();
            return;
        }
        self.hide(true, cx);
    }

    // ── 二维码 ──

    fn show_qr(&mut self, pos: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = self.full_clip(pos) else {
            return;
        };
        // 带变量的片段：展开后的文字
        let text = self
            .snippet_expansion(&clip)
            .map_or_else(|| clip.content.clone(), |e| e.text);
        let viewport = window.viewport_size();
        let target = (f32::from(viewport.height) - 170.0).clamp(160.0, 320.0);
        match qr::render(text.trim(), target, window.scale_factor()) {
            Some(image) => {
                debug_log(format!("[qr] {} 字节 · {:.0}px", text.len(), image.size));
                self.qr = Some(QrView {
                    image,
                    link: clip.kind == Kind::Link,
                    summary: toast::text_summary(&text).into(),
                });
            }
            None => {
                self.status = Some(
                    tr(
                        "内容太长，放不进二维码（大约 1200 个英文字母或 400 个汉字以内）",
                        "Too long for a QR code (about 1,200 letters at most)",
                    )
                    .into(),
                );
            }
        }
        cx.notify();
    }

    fn render_qr(&self, qr: &QrView, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("qr-scrim")
            .absolute()
            .inset_0()
            .occlude()
            .bg(p.scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.qr = None;
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("qr-panel")
                    .items_center()
                    .gap_2()
                    .p_4()
                    .max_w(px(420.))
                    .rounded(design::RADIUS_LG)
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .child(
                        // 深色主题下也用白底：手机扫码要黑白分明
                        div()
                            .p_1()
                            .rounded(design::RADIUS_MD)
                            .bg(gpui_kit::white())
                            .child(img(qr.image.image.clone()).size(px(qr.image.size))),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .text_color(p.text)
                            .child(Icon::new(Lucide::QrCode).small())
                            .child(if qr.link {
                                tr(
                                    "用手机扫一扫，在手机上打开",
                                    "Scan to open it on your phone",
                                )
                            } else {
                                tr(
                                    "用手机扫一扫，把这段内容带走",
                                    "Scan to take it with your phone",
                                )
                            }),
                    )
                    .child(
                        div()
                            .max_w_full()
                            .truncate()
                            .text_xs()
                            .text_color(p.text_muted)
                            .child(qr.summary.clone()),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .text_xs()
                            .text_color(p.text_faint)
                            .child(div().child(tr(
                                "内容就在二维码里，不经过网络",
                                "The content is in the code itself; nothing goes online",
                            )))
                            .child(hint(&["Esc"], tr("关闭", "Close"), p)),
                    ),
            )
    }

    fn on_paste(&mut self, _: &PasteSelected, _: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.paste(self.selected, false, cx);
    }

    fn on_paste_plain(&mut self, _: &PastePlainText, _: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.paste(self.selected, true, cx);
    }

    fn on_toggle_pin(&mut self, _: &TogglePin, _: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.toggle_pin(self.selected, cx);
    }

    fn toggle_pin(&mut self, pos: usize, cx: &mut Context<Self>) {
        let Some(clip) = self.items.get(pos) else {
            return;
        };
        let pinned = !clip.pinned;
        if let Err(err) = self.store.set_pinned(&clip.uuid, pinned) {
            self.status = Some(trf!("操作失败：{err}", "Failed: {err}").into());
        } else {
            self.status = Some(
                if pinned {
                    tr("已收藏", "Pinned")
                } else {
                    tr("已取消收藏", "Unpinned")
                }
                .into(),
            );
        }
        self.refresh(cx);
    }

    fn on_delete(&mut self, _: &DeleteClip, _: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.delete(self.selected, cx);
    }

    fn delete(&mut self, pos: usize, cx: &mut Context<Self>) {
        let Some(clip) = self.items.get(pos) else {
            return;
        };
        if let Err(err) = self.store.delete(&clip.uuid) {
            self.status = Some(trf!("删除失败：{err}", "Could not delete: {err}").into());
        } else {
            self.status = Some(tr("已删除", "Deleted").into());
        }
        self.refresh(cx);
    }

    fn on_open_settings(&mut self, _: &OpenSettings, _: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(cx);
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        // 不先收起弹窗：设置窗口在弹窗原来的位置打开，拿到焦点后弹窗自然收起，
        // 看起来是弹窗"变成"了设置窗口，而不是消失之后再从屏幕中间冒出来
        let _ = cx;
        let _ = self.tx.try_send(AppCommand::OpenSettingsWindow);
    }

    /// 设置窗口已经盖在弹窗上面显示出来了：弹窗收起（钉住时不会因为失去焦点自动收起）。
    /// 等设置窗口显示之后再收，中间不会露出桌面。
    pub fn yield_to_settings(&mut self, cx: &mut Context<Self>) {
        self.hide(false, cx);
    }

    fn on_toggle_keep_on_top(
        &mut self,
        _: &ToggleKeepOnTop,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_keep_on_top(cx);
    }

    fn toggle_keep_on_top(&mut self, cx: &mut Context<Self>) {
        self.keep_on_top = !self.keep_on_top;
        self.status = Some(
            if self.keep_on_top {
                tr(
                    "已钉在前台：点击别处、粘贴之后都不会收起",
                    "Pinned on top: stays open when you click elsewhere or paste",
                )
            } else {
                tr("已取消钉在前台", "No longer pinned on top")
            }
            .into(),
        );
        cx.notify();
    }

    fn on_open_menu(&mut self, _: &OpenActionMenu, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu_for(self.selected, None, window, cx);
    }

    /// 打开第 `pos` 条的动作菜单。`anchor`：右键、"更多"按钮的鼠标位置；键盘打开时为空
    fn open_menu_for(
        &mut self,
        pos: usize,
        anchor: Option<Point<Pixels>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy() {
            return;
        }
        let Some(clip) = self.full_clip(pos) else {
            return;
        };
        self.selected = pos;
        self.menu_search
            .update(cx, |state, cx| state.set_value("", window, cx));
        let queued = self.queue.iter().position(|u| *u == clip.uuid);
        let menu = ActionMenu::new(&clip, queued, self.queue.len());
        self.menu = Some(match anchor {
            Some(at) => menu.at(at),
            None => menu,
        });
        self.menu_search
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.search.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn on_menu_prev(&mut self, _: &action_menu::MenuPrev, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.menu {
            menu.move_selection(-1);
            cx.notify();
        }
    }

    fn on_menu_next(&mut self, _: &action_menu::MenuNext, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.menu {
            menu.move_selection(1);
            cx.notify();
        }
    }

    fn on_menu_close(
        &mut self,
        _: &action_menu::MenuClose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_menu(window, cx);
    }

    fn on_menu_confirm(
        &mut self,
        _: &action_menu::MenuConfirm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_menu_entry(window, cx);
    }

    /// 鼠标点了菜单里第 `pos` 个可见条目
    fn pick_menu_entry(&mut self, pos: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.menu {
            menu.select(pos);
        }
        self.run_menu_entry(window, cx);
    }

    fn run_menu_entry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        let Some(entry) = menu.current() else {
            self.menu = Some(menu);
            return;
        };
        let (action, output) = (entry.action, entry.output.clone());
        self.close_menu(window, cx);
        // 菜单打开期间列表可能刷新过（采集到新内容），按 uuid 重新定位
        let Some(pos) = self.items.iter().position(|c| c.uuid == menu.uuid) else {
            self.status = Some(tr("这条记录已经不存在了", "This item no longer exists").into());
            return;
        };
        self.selected = pos;
        match action {
            MenuAction::Paste => self.paste(pos, false, cx),
            MenuAction::PastePlain => self.paste(pos, true, cx),
            MenuAction::CopyOnly => self.copy_only(pos, cx),
            MenuAction::PasteOcr => {
                if let Some(text) = output {
                    self.paste_text(&text, "图片文字", cx);
                }
            }
            MenuAction::PastePaths => {
                if let Some(clip) = self.full_clip(pos) {
                    let paths = clip.files().collect::<Vec<_>>().join("\n");
                    self.paste_text(&paths, "文件路径", cx);
                }
            }
            MenuAction::Open => self.open(pos, cx),
            MenuAction::Transform(t) => {
                if let Some(output) = output {
                    self.paste_text(&output, t.label(), cx);
                }
            }
            MenuAction::TogglePin => self.toggle_pin(pos, cx),
            MenuAction::Delete => self.delete(pos, cx),
            MenuAction::Edit => self.start_edit(pos, window, cx),
            MenuAction::EditNote => self.start_note(pos, window, cx),
            MenuAction::ToggleSnippet => self.toggle_snippet(pos, cx),
            MenuAction::ToggleQueue => self.toggle_queue(pos, cx),
            MenuAction::ClearQueue => self.clear_queue(cx),
            MenuAction::PasteQueue(layout) => self.paste_whole_queue(layout, cx),
            MenuAction::ShowQr => self.show_qr(pos, window, cx),
        }
    }

    fn on_open(&mut self, _: &OpenClip, _: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.open(self.selected, cx);
    }

    fn open(&mut self, pos: usize, cx: &mut Context<Self>) {
        let Some(clip) = self.items.get(pos) else {
            return;
        };
        match clip.kind {
            Kind::Link => {
                let url = clip.content.trim();
                let url = if url.starts_with("www.") {
                    format!("https://{url}")
                } else {
                    url.to_string()
                };
                cx.open_url(&url);
            }
            Kind::File => {
                if let Some(first) = clip.files().next() {
                    cx.reveal_path(std::path::Path::new(first));
                }
            }
            Kind::Image => {
                if let Some(img) = &clip.image {
                    cx.open_with_system(&img.path);
                }
            }
            _ => {}
        }
    }
}

// ───────────────────────────── 渲染 ─────────────────────────────

fn kind_icon(kind: Kind) -> IconName {
    match kind {
        Kind::Text => IconName::FileText,
        Kind::Link => IconName::Globe,
        Kind::Code => IconName::SquareTerminal,
        Kind::Color => IconName::Palette,
        Kind::Image => IconName::Frame,
        Kind::File => IconName::Folder,
    }
}

/// 列表左侧的类型徽标：颜色显示色块，图片显示缩略图，其他显示类型图标
fn kind_badge(clip: &Clip, p: &Palette, size: Pixels) -> Div {
    let base = div()
        .size(size)
        .flex_none()
        .rounded(design::RADIUS_MD)
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center();
    if clip.kind == Kind::Color
        && let Some(color) = parse_hex_color(&clip.content)
    {
        return base.bg(color).border_1().border_color(p.border);
    }
    if let Some(img_info) = &clip.image {
        return base.border_1().border_color(p.border).child(
            img(img_info.path.clone())
                .size_full()
                .object_fit(ObjectFit::Cover),
        );
    }
    base.bg(p.kind_soft(clip.kind)).child(
        Icon::new(kind_icon(clip.kind))
            .small()
            .text_color(p.kind_color(clip.kind)),
    )
}

/// 小图标按钮（悬停时显示说明）
fn icon_button(
    id: impl Into<ElementId>,
    icon: Lucide,
    tip: &'static str,
    p: Palette,
) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(26.))
        .flex_none()
        .rounded(design::RADIUS_SM)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_color(p.text_muted)
        .hover(move |s| s.bg(p.hover).text_color(p.text))
        .child(Icon::new(icon).small())
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
}

/// 键帽样式的快捷键提示
pub(crate) fn kbd(label: impl Into<SharedString>, p: &Palette) -> Div {
    div()
        .flex_none()
        .h(px(18.))
        .min_w(px(18.))
        .px(px(5.))
        .rounded(px(4.))
        .bg(p.kbd_bg)
        .border_1()
        .border_color(p.kbd_border)
        .text_size(px(11.))
        .text_color(p.text_muted)
        .flex()
        .items_center()
        .justify_center()
        .child(label.into())
}

fn hint(keys: &[&'static str], label: &'static str, p: &Palette) -> Div {
    h_flex()
        .gap_1()
        .children(keys.iter().map(|k| kbd(*k, p)))
        .child(div().ml_0p5().child(label))
}

/// 查找所有匹配位置（ASCII 不区分大小写，CJK 原样匹配，字节偏移保持不变）
fn match_ranges(text: &str, query: &str) -> Vec<Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    let hay = text.to_ascii_lowercase();
    let mut ranges = Vec::new();
    for term in query.split_whitespace() {
        let term = term.to_ascii_lowercase();
        let mut start = 0;
        while let Some(pos) = hay[start..].find(&term) {
            let s = start + pos;
            let e = s + term.len();
            if text.is_char_boundary(s) && text.is_char_boundary(e) {
                ranges.push(s..e);
            }
            start = e;
        }
    }
    // 拼音：hyjy → 会议纪要
    if !text.is_ascii() {
        for term in query.split_whitespace() {
            ranges.extend(tessel_core::pinyin_index::match_ranges(text, term));
        }
    }
    ranges.sort_by_key(|r| r.start);
    // 合并重叠区间，StyledText 要求高亮区间有序且不重叠
    let mut merged: Vec<Range<usize>> = Vec::new();
    for r in ranges {
        match merged.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => merged.push(r),
        }
    }
    merged
}

// 标题开头放不下的匹配，在第二行展示命中位置附近的正文或 OCR 文字。
fn match_excerpt(title: &str, body: &str, query: &str) -> Option<String> {
    let (text, hit) = query.split_whitespace().find_map(|term| {
        if let Some(r) = match_ranges(title, term).first() {
            return (title[..r.start].chars().count() >= 12).then_some((title, r.start));
        }
        match_ranges(body, term).first().map(|r| (body, r.start))
    })?;
    let start = text[..hit]
        .char_indices()
        .rev()
        .take(6)
        .take_while(|(_, c)| !matches!(c, '\r' | '\n'))
        .last()
        .map_or(hit, |(i, _)| i);
    let line = text[start..].split(['\r', '\n']).next()?.trim();
    let mut excerpt: String = line.chars().take(120).collect();
    if start > 0 {
        excerpt.insert(0, '…');
    }
    Some(excerpt)
}

fn highlighted(text: String, query: &str, p: &Palette) -> StyledText {
    let style = HighlightStyle {
        color: Some(p.accent_text),
        background_color: Some(p.highlight_bg),
        ..Default::default()
    };
    let ranges = match_ranges(&text, query);
    StyledText::new(text).with_highlights(ranges.into_iter().map(move |r| (r, style)))
}

/// 预览区里可以用鼠标选中的文字：拖动选择、双击选词，Ctrl+C 复制选中的部分。
/// 字体、字号、颜色沿用外层 div 的设置。
fn selectable(id: impl Into<ElementId>, text: String, query: &str, p: &Palette) -> SelectableText {
    let style = HighlightStyle {
        color: Some(p.accent_text),
        background_color: Some(p.highlight_bg),
        ..Default::default()
    };
    let ranges = match_ranges(&text, query);
    let mut selection = p.accent;
    selection.a = if p.dark { 0.38 } else { 0.28 };
    SelectableText::new(id, text)
        .highlights(ranges.into_iter().map(move |r| (r, style)))
        .selection_color(selection)
}

/// "3 行" / "3 lines" / "1 line"
fn count(n: usize, zh_unit: &str, en_one: &str, en_many: &str) -> String {
    if tessel_core::i18n::is_en() {
        format!("{n} {}", if n == 1 { en_one } else { en_many })
    } else {
        format!("{n} {zh_unit}")
    }
}

fn human_bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.0} KB", n as f64 / 1024.0),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

fn preview_text(content: &str) -> String {
    if content.chars().count() > PREVIEW_CHARS {
        let head: String = content.chars().take(PREVIEW_CHARS).collect();
        trf!(
            "{head}\n\n…（内容较长，预览只显示前 {PREVIEW_CHARS} 个字符）",
            "{head}\n\n… (long content: the preview shows the first {PREVIEW_CHARS} characters)"
        )
    } else {
        content.to_string()
    }
}

impl Popup {
    fn render_header(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let paused = self.paused.load(Ordering::Relaxed);
        let p = *p;
        h_flex()
            .id("header")
            .h(px(64.))
            .px_4()
            .gap_3()
            // 顶部空白处可以拖动窗口；搜索框和徽标用 occlude() 挡住，点击它们不会触发拖动
            .window_control_area(WindowControlArea::Drag)
            .child(img(self.logo.clone()).size(px(26.)).flex_none())
            // 搜索框：白底圆角 + 品牌色描边和柔和光晕，表示"正在等你输入"
            .child(
                h_flex()
                    .id("search-field")
                    .occlude()
                    .flex_1()
                    .h(px(40.))
                    .pl_3()
                    .pr_2()
                    .gap_2()
                    .rounded(design::RADIUS_MD)
                    .bg(p.search_bg)
                    .border_1()
                    .border_color(p.search_border)
                    .shadow(vec![BoxShadow {
                        color: p.search_glow,
                        offset: point(px(0.), px(0.)),
                        blur_radius: px(0.),
                        spread_radius: px(3.),
                        inset: false,
                    }])
                    .child(Icon::new(IconName::Search).small().text_color(p.accent))
                    .child(
                        div()
                            .flex_1()
                            // 编辑期间点进搜索框，底栏的保存和放弃快捷键仍作用于草稿。
                            .key_context(if self.editing.is_some() {
                                EDITOR_CONTEXT
                            } else {
                                SEARCH_CONTEXT
                            })
                            .child(Input::new(&self.search).appearance(false).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(p.text_faint)
                            .child(format!("{} / {}", self.items.len(), self.counts.total)),
                    ),
            )
            // 记录状态：点击切换 暂停 / 恢复
            .child(
                h_flex()
                    .id("live-badge")
                    .occlude()
                    .flex_none()
                    .h(px(26.))
                    .px_2p5()
                    .gap_1p5()
                    .rounded_full()
                    .cursor_pointer()
                    .text_xs()
                    .map(|d| {
                        if paused {
                            d.bg(p.hover)
                                .text_color(p.text_muted)
                                .child(div().size(px(6.)).rounded_full().bg(p.text_faint))
                                .child(tr("已暂停", "Paused"))
                        } else {
                            d.bg(p.live_bg)
                                .text_color(p.live_text)
                                .child(div().size(px(6.)).rounded_full().bg(p.live_dot))
                                .child(tr("记录中", "Recording"))
                        }
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.toggle_pause(cx)),
                    ),
            )
            // 队列模式：开着时复制的内容自动排队
            .child(
                div()
                    .id("queue-mode")
                    .occlude()
                    .flex_none()
                    .size(px(30.))
                    .rounded(design::RADIUS_MD)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .map(|d| {
                        if self.queue_mode {
                            d.bg(p.hover).text_color(p.accent)
                        } else {
                            d.text_color(p.text_muted)
                                .hover(move |s| s.bg(p.hover).text_color(p.text))
                        }
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.set_queue_mode(!this.queue_mode, cx)),
                    )
                    .tooltip(move |window, cx| {
                        Tooltip::new(tr(
                            "队列模式（Ctrl+Shift+Q）：开启后复制的内容自动排进粘贴队列",
                            "Queue mode (Ctrl+Shift+Q): everything you copy joins the paste queue",
                        ))
                        .build(window, cx)
                    })
                    .child(Icon::new(Lucide::ListPlus).small()),
            )
            // 钉在前台：按下后点击别处、粘贴之后都不收起
            .child(
                div()
                    .id("keep-on-top")
                    .occlude()
                    .flex_none()
                    .size(px(30.))
                    .rounded(design::RADIUS_MD)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .map(|d| {
                        if self.keep_on_top {
                            d.bg(p.hover).text_color(p.accent)
                        } else {
                            d.text_color(p.text_muted)
                                .hover(move |s| s.bg(p.hover).text_color(p.text))
                        }
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.toggle_keep_on_top(cx)),
                    )
                    .tooltip(move |window, cx| {
                        Tooltip::new(tr(
                            "钉在前台（Ctrl+T）：点击别处、粘贴之后都不收起",
                            "Pin on top (Ctrl+T): stays open when you click elsewhere or paste",
                        ))
                        .build(window, cx)
                    })
                    .child(Icon::new(Lucide::Pin).small()),
            )
            .child(
                div()
                    .id("open-settings")
                    .occlude()
                    .flex_none()
                    .size(px(30.))
                    .rounded(design::RADIUS_MD)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_color(p.text_muted)
                    .hover(move |s| s.bg(p.hover).text_color(p.text))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.open_settings(cx)),
                    )
                    .child(Icon::new(IconName::Settings).small()),
            )
    }

    fn render_filters(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *p;
        h_flex()
            .id("filters")
            .px_3()
            .pb_2()
            .gap_1()
            .window_control_area(WindowControlArea::Drag)
            .children(Filter::ALL.iter().enumerate().map(|(i, filter)| {
                let active = i == self.active_filter_ix();
                let count = self.counts.get(*filter);
                h_flex()
                    .id(("filter", i))
                    .occlude()
                    .gap_1()
                    .px_2p5()
                    .py_1()
                    .rounded(design::RADIUS_SM)
                    .text_xs()
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(p.accent_soft)
                            .text_color(p.accent_text)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |d| {
                        d.text_color(p.text_muted).hover(move |s| s.bg(p.hover))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, w, cx| this.change_filter(i, w, cx)),
                    )
                    .child(filter.label())
                    .when(i != 0, |d| {
                        d.child(
                            div()
                                .text_color(if active { p.accent_text } else { p.text_faint })
                                .child(count.to_string()),
                        )
                    })
            }))
    }

    fn render_row(&self, pos: usize, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let p = *p;
        let clip = &self.items[pos];
        let is_selected = pos == self.selected;
        let queue_pos = self.queue.iter().position(|u| *u == clip.uuid);
        // 有备注时：第一行显示备注，第二行显示内容
        let (title, meta) = match &clip.note {
            Some(note) => (
                note.clone(),
                format!(
                    "{} · {}",
                    clip.title(),
                    relative_time(clip.last_used_at, self.now)
                ),
            ),
            None => (
                clip.title(),
                format!(
                    "{} · {}",
                    clip.source
                        .as_deref()
                        .unwrap_or(tr("未知来源", "Unknown app")),
                    relative_time(clip.last_used_at, self.now)
                ),
            ),
        };
        let body = clip.ocr.as_deref().unwrap_or(&clip.content);
        let meta = match match_excerpt(&title, body, &self.highlight) {
            Some(excerpt) => highlighted(excerpt, &self.highlight, &p),
            None => StyledText::new(meta),
        };
        let has_note = clip.note.is_some();
        let is_snippet = clip.snippet;

        h_flex()
            .id(("row", clip.seq as usize))
            .relative()
            .h(design::ROW_HEIGHT)
            // 虚拟列表不会把列表宽度传给行，这里显式给出（左右各留 8px 外边距）
            .w(design::LIST_WIDTH - px(16.))
            .flex_none()
            .mx_2()
            .px_2()
            .gap_3()
            .rounded(design::RADIUS_MD)
            .cursor_pointer()
            .when(is_selected, |d| {
                d.bg(p.selected).child(
                    div()
                        .absolute()
                        .left(px(-2.))
                        .top(px(16.))
                        .bottom(px(16.))
                        .w(px(3.))
                        .rounded_full()
                        .bg(p.accent),
                )
            })
            .when(!is_selected, |d| d.hover(move |s| s.bg(p.hover)))
            .group("row")
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.open_menu_for(pos, Some(event.position), window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if this.editing.is_some() {
                        this.status = Some(
                            tr(
                                "正在编辑：Ctrl+S 保存，Esc 放弃修改",
                                "Editing: Ctrl+S to save, Esc to discard",
                            )
                            .into(),
                        );
                        cx.notify();
                    } else if event.click_count >= 2 {
                        this.paste(pos, false, cx);
                    } else {
                        this.selected = pos;
                        cx.notify();
                    }
                }),
            )
            .child(kind_badge(clip, &p, px(32.)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1()
                            .when(is_snippet, |d| {
                                d.child(Icon::new(Lucide::Scissors).xsmall().text_color(p.accent))
                            })
                            .when(has_note, |d| {
                                d.child(Icon::new(Lucide::StickyNote).xsmall().text_color(p.accent))
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .text_sm()
                                    .text_color(p.text)
                                    .truncate()
                                    .child(highlighted(title, &self.highlight, &p)),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_faint)
                            .truncate()
                            .child(meta),
                    ),
            )
            // 右侧：队列序号、收藏星标、编号；鼠标移上来时换成操作按钮。
            // 操作按钮叠在这一块上面，所以鼠标移上来时它至少要和按钮一样宽，否则按钮会盖住左边的文字。
            // 左边额外留出 ROW_TRAIL_PAD，星标不会贴着文字。
            .child(
                h_flex()
                    .relative()
                    .flex_none()
                    .pl(ROW_TRAIL_PAD)
                    .group_hover("row", |s| s.min_w(ROW_ACTIONS_W + ROW_TRAIL_PAD))
                    .h_full()
                    .justify_end()
                    // 队列序号、收藏标记和编号：鼠标移上来时让位给操作按钮
                    .child(
                        h_flex()
                            .gap_2()
                            .group_hover("row", |s| s.invisible())
                            .when_some(queue_pos, |d, n| {
                                d.child(
                                    h_flex()
                                        .flex_none()
                                        .h(px(18.))
                                        .px_1()
                                        .gap_0p5()
                                        .rounded(px(4.))
                                        .bg(p.accent_soft)
                                        .text_color(p.accent_text)
                                        .text_size(px(11.))
                                        .child(Icon::new(Lucide::ListOrdered).xsmall())
                                        .child(format!("{}", n + 1)),
                                )
                            })
                            .when(clip.pinned, |d| {
                                d.child(
                                    Icon::new(IconName::StarFill)
                                        .xsmall()
                                        .text_color(rgb(0xF5A524)),
                                )
                            })
                            .when(pos < 9, |d| d.child(kbd(format!("{}", pos + 1), &p))),
                    )
                    .child(self.render_row_actions(pos, clip.pinned, p, cx)),
            )
            .into_any_element()
    }

    /// 行尾的操作按钮（收藏、更多），鼠标移到行上时显示
    fn render_row_actions(
        &self,
        pos: usize,
        pinned: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .absolute()
            .right_0()
            .top_0()
            .bottom_0()
            .gap_0p5()
            .invisible()
            .group_hover("row", |s| s.visible())
            .child(
                icon_button(
                    ("row-pin", pos),
                    if pinned {
                        Lucide::StarOff
                    } else {
                        Lucide::Star
                    },
                    if pinned {
                        tr("取消收藏 · Ctrl+P", "Unpin · Ctrl+P")
                    } else {
                        tr("收藏 · Ctrl+P", "Pin · Ctrl+P")
                    },
                    p,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if !this.busy() {
                            this.toggle_pin(pos, cx);
                        }
                    }),
                ),
            )
            .child(
                icon_button(
                    ("row-more", pos),
                    Lucide::Ellipsis,
                    tr("更多动作 · Ctrl+K", "More actions · Ctrl+K"),
                    p,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_menu_for(pos, Some(event.position), window, cx);
                    }),
                ),
            )
    }

    fn viewing_snippets(&self) -> bool {
        Filter::ALL[self.active_filter_ix()] == Filter::Snippets
    }

    fn new_snippet_button(&self, p: &Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = *p;
        h_flex()
            .id("new-snippet")
            .flex_none()
            .rounded(design::RADIUS_MD)
            .px_3()
            .py_1p5()
            .gap_2()
            .bg(p.accent_soft)
            .text_color(p.accent_text)
            .text_sm()
            .cursor_pointer()
            .hover(move |s| s.bg(p.selected))
            .child(Icon::new(Lucide::SquarePlus).small())
            .child(tr("新建片段", "New snippet"))
            .when(!self.items.is_empty(), |d| d.child(div().flex_1()))
            .child(kbd("Ctrl+N", &p))
            .on_click(cx.listener(|this, _, w, cx| this.on_new_snippet(&NewSnippet, w, cx)))
    }

    fn render_empty(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, subtitle) = if snippets::phrase(&self.query).is_some() {
            (
                tr("没有匹配的片段", "No matching snippets"),
                tr(
                    "按 Ctrl+N 从翻译、润色或工作日志模板开始",
                    "Press Ctrl+N to start with a template",
                ),
            )
        } else if self.filter() == Filter::Snippets && self.query.is_empty() {
            (
                tr("还没有片段", "No snippets yet"),
                tr(
                    "按 Ctrl+N 试用翻译、润色、工作日志等模板，或在 Ctrl+K 菜单中存为片段",
                    "Try templates with Ctrl+N, or save an item as a snippet with Ctrl+K",
                ),
            )
        } else if self.counts.total == 0 {
            (
                tr("还没有任何记录", "Nothing here yet"),
                tr(
                    "复制任意内容，它就会出现在这里",
                    "Copy anything and it will show up here",
                ),
            )
        } else {
            (
                tr("没有找到匹配的内容", "No matches"),
                tr(
                    "换个关键词，或按 Tab 切换分类",
                    "Try a different keyword or press Tab to switch categories",
                ),
            )
        };
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_2()
            .text_color(p.text_faint)
            .child(Icon::new(IconName::Inbox).large())
            .child(div().text_sm().child(title))
            .child(div().text_xs().child(subtitle))
            .when(self.viewing_snippets(), |d| {
                d.child(self.new_snippet_button(p, cx))
            })
            .when(
                self.filter() != Filter::All
                    && self.counts.total > 0
                    && snippets::phrase(&self.query).is_none(),
                |d| {
                    let p = *p;
                    d.child(
                        h_flex()
                            .id("search-all")
                            .mt_2()
                            .gap_1p5()
                            .px_3()
                            .py_1p5()
                            .rounded(design::RADIUS_MD)
                            .bg(p.accent_soft)
                            .text_color(p.accent_text)
                            .text_xs()
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.hover))
                            .child(Icon::new(IconName::Search).xsmall())
                            .child(if self.query.is_empty() {
                                tr("查看全部记录", "Show all items")
                            } else {
                                tr("在全部分类中搜索", "Search all categories")
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.select_filter(0, cx);
                                this.search.update(cx, |s, cx| s.focus(window, cx));
                            })),
                    )
                },
            )
    }

    fn render_preview(&self, clip: &Clip, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let pos = self.selected;
        let mono = "Cascadia Mono";
        let seq = clip.seq as usize;
        let body: AnyElement = match clip.kind {
            Kind::Text => div()
                .text_base()
                .line_height(relative(1.65))
                .text_color(p.text)
                .child(selectable(
                    ("preview-text", seq),
                    preview_text(&clip.content),
                    &self.highlight,
                    p,
                ))
                .into_any_element(),
            Kind::Code => div()
                .p_3()
                .rounded(design::RADIUS_MD)
                .bg(p.code_bg)
                .border_1()
                .border_color(p.divider)
                .font_family(mono)
                .text_size(px(12.5))
                .line_height(relative(1.55))
                .text_color(p.text)
                .child(selectable(
                    ("preview-code", seq),
                    preview_text(&clip.content),
                    &self.highlight,
                    p,
                ))
                .into_any_element(),
            Kind::Link => v_flex()
                .gap_2()
                .child(
                    div()
                        .text_xl()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(clip.domain().to_string()),
                )
                .child(div().text_sm().text_color(p.accent_text).child(selectable(
                    ("preview-link", seq),
                    clip.content.trim().to_string(),
                    &self.highlight,
                    p,
                )))
                .child(
                    h_flex()
                        .mt_2()
                        .gap_1p5()
                        .text_xs()
                        .text_color(p.text_muted)
                        .child(Icon::new(IconName::ExternalLink).xsmall())
                        .child(tr("Ctrl+O 在浏览器中打开", "Ctrl+O to open in the browser")),
                )
                .into_any_element(),
            Kind::Color => {
                let color = parse_hex_color(&clip.content).unwrap_or(p.accent);
                let rgb = gpui_kit::Rgba::from(color);
                let (r, g, b) = (
                    (rgb.r * 255.0).round() as u8,
                    (rgb.g * 255.0).round() as u8,
                    (rgb.b * 255.0).round() as u8,
                );
                let row = |label: &'static str, value: String| {
                    h_flex()
                        .justify_between()
                        .py_1p5()
                        .border_b_1()
                        .border_color(p.divider)
                        .child(div().text_color(p.text_muted).child(label))
                        .child(div().font_family(mono).text_color(p.text).child(value))
                };
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .h(px(120.))
                            .rounded(design::RADIUS_LG)
                            .bg(color)
                            .border_1()
                            .border_color(p.border),
                    )
                    .child(
                        v_flex()
                            .text_sm()
                            .child(row(tr("原值", "Original"), clip.content.trim().to_string()))
                            .child(row("HEX", format!("#{r:02X}{g:02X}{b:02X}")))
                            .child(row("RGB", format!("{r}, {g}, {b}")))
                            .child(row(
                                "HSL",
                                format!(
                                    "{:.0}°, {:.0}%, {:.0}%",
                                    color.h * 360.0,
                                    color.s * 100.0,
                                    color.l * 100.0
                                ),
                            )),
                    )
                    .into_any_element()
            }
            Kind::Image => match &clip.image {
                Some(info) => v_flex()
                    .gap_2()
                    .child(
                        div()
                            // 有识别出的文字时图片框矮一些，文字不用滚动就能看到
                            .h(px(if clip.ocr.is_some() { 150. } else { 228. }))
                            .rounded(design::RADIUS_LG)
                            .border_1()
                            .border_color(p.border)
                            .bg(p.code_bg)
                            .overflow_hidden()
                            .p_2()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                // GPUI 的 img 会把图片自身的宽高比设为布局的 aspect_ratio，
                                // 同时给宽和高时高度会被宽度推算覆盖，方图就被裁掉了。
                                // 所以只限制最大宽高，让图片按比例缩进框里。
                                img(info.path.clone())
                                    .max_w_full()
                                    .max_h(px(if clip.ocr.is_some() { 134. } else { 212. }))
                                    .object_fit(ObjectFit::Contain),
                            ),
                    )
                    .when(clip.ocr.is_none(), |d| {
                        d.child(div().text_xs().text_color(p.text_muted).child(tr(
                            "Ctrl+O 用系统查看器打开",
                            "Ctrl+O to open in the default viewer",
                        )))
                    })
                    // 识别出的文字（OCR）：可以搜索，也可以在动作菜单里直接粘贴
                    .when_some(clip.ocr.clone(), |d, text| {
                        d.child(
                            v_flex()
                                .mt_1()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.text_faint)
                                        .child(tr("图片里的文字", "Text in the image")),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(relative(1.55))
                                        .text_color(p.text)
                                        .child(selectable(
                                            ("preview-ocr", seq),
                                            preview_text(&text),
                                            &self.highlight,
                                            p,
                                        )),
                                ),
                        )
                    })
                    .into_any_element(),
                None => div()
                    .child(tr("图片文件丢失", "Image file is missing"))
                    .into_any_element(),
            },
            Kind::File => v_flex()
                .gap_1()
                .children(clip.files().map(|path| {
                    let (dir, name) = path.rsplit_once(['\\', '/']).unwrap_or(("", path));
                    let exists = std::path::Path::new(path).exists();
                    h_flex()
                        .gap_2p5()
                        .py_1p5()
                        .child(
                            Icon::new(IconName::File)
                                .small()
                                .text_color(p.kind_color(Kind::File)),
                        )
                        .child(
                            v_flex()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(if exists { p.text } else { p.text_faint })
                                        .child(if exists {
                                            name.to_string()
                                        } else {
                                            trf!("{name}（已不存在）", "{name} (missing)")
                                        }),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.text_faint)
                                        .truncate()
                                        .child(dir.to_string()),
                                ),
                        )
                }))
                .into_any_element(),
        };

        let stats = match clip.kind {
            Kind::Image => clip
                .image
                .as_ref()
                .map(|i| {
                    format!(
                        "{} × {} · PNG · {}",
                        i.width,
                        i.height,
                        human_bytes(i.bytes)
                    )
                })
                .unwrap_or_default(),
            Kind::File => count(clip.files().count(), "个文件", "file", "files"),
            Kind::Code => format!(
                "{} · {} · {}",
                // 识别不出具体语言时存的是"代码"
                clip.lang
                    .as_deref()
                    .filter(|l| *l != "代码")
                    .unwrap_or(tr("代码", "Code")),
                count(clip.line_count(), "行", "line", "lines"),
                count(clip.char_count(), "字符", "char", "chars")
            ),
            _ => format!(
                "{} · {}",
                count(clip.line_count(), "行", "line", "lines"),
                count(clip.char_count(), "字符", "char", "chars")
            ),
        };
        let stats = if clip.use_count > 1 {
            trf!(
                "{stats} · 复制过 {} 次",
                "{stats} · copied {} times",
                clip.use_count
            )
        } else {
            stats
        };
        let stats = if clip.has_rich {
            trf!(
                "{stats} · Shift+↵ 粘贴为纯文本",
                "{stats} · Shift+↵ to paste as plain text"
            )
        } else {
            stats
        };

        v_flex()
            .flex_1()
            .min_w_0()
            .p_4()
            .gap_3()
            .bg(p.surface)
            .child(
                h_flex()
                    .gap_2()
                    .child(kind_badge(clip, p, px(22.)))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child(clip.kind.label()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(p.text_faint)
                            .child(format!(
                                "{} · {}",
                                clip.source
                                    .as_deref()
                                    .unwrap_or(tr("未知来源", "Unknown app")),
                                relative_time(clip.last_used_at, self.now)
                            )),
                    )
                    .child(div().flex_1())
                    .when(clip.snippet, |d| {
                        d.child(
                            h_flex()
                                .id("edit-snippet")
                                .cursor_pointer()
                                .tooltip(|w, cx| {
                                    Tooltip::new(tr(
                                        "编辑片段、变量和快捷键 · Ctrl+E",
                                        "Edit snippet, variables and shortcut · Ctrl+E",
                                    ))
                                    .build(w, cx)
                                })
                                .on_click(cx.listener(|this, _, w, cx| {
                                    this.on_start_edit(&StartEdit, w, cx)
                                }))
                                .flex_none()
                                .gap_1()
                                .px_1p5()
                                .py_0p5()
                                .rounded(design::RADIUS_SM)
                                .bg(p.accent_soft)
                                .text_xs()
                                .text_color(p.accent_text)
                                .child(Icon::new(Lucide::Scissors).xsmall())
                                .child(self.slot_for(&clip.uuid).map_or_else(
                                    || tr("片段", "Snippet").to_owned(),
                                    |i| format!("Ctrl+Alt+{}", i + 1),
                                )),
                        )
                    })
                    .when(clip.has_rich, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .px_1p5()
                                .py_0p5()
                                .rounded(design::RADIUS_SM)
                                .bg(p.accent_soft)
                                .text_xs()
                                .text_color(p.accent_text)
                                .child(tr("含格式", "Formatted")),
                        )
                    })
                    .when(clip.pinned, |d| {
                        d.child(
                            h_flex()
                                .flex_none()
                                .gap_1()
                                .text_xs()
                                .text_color(rgb(0xD97706))
                                .child(Icon::new(IconName::StarFill).xsmall())
                                .child(tr("已收藏", "Pinned")),
                        )
                    }),
            )
            .when_some(clip.note.clone(), |d, note| {
                d.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .rounded(design::RADIUS_MD)
                        .bg(p.accent_soft)
                        .text_sm()
                        .text_color(p.text)
                        .child(Icon::new(Lucide::StickyNote).small().text_color(p.accent))
                        .child(div().flex_1().min_w_0().child(highlighted(
                            note,
                            &self.highlight,
                            p,
                        )))
                        .child(div().flex_none().child(kbd("F2", p))),
                )
            })
            .when_some(
                self.render_snippet(clip, |text, ctx| {
                    template::preview(text, ctx, PREVIEW_CHARS)
                }),
                |d, e| {
                    d.child(
                        v_flex()
                            .gap_1()
                            .px_3()
                            .py_2()
                            .rounded(design::RADIUS_MD)
                            .border_1()
                            .border_color(p.divider)
                            .bg(p.code_bg)
                            .child(div().text_xs().text_color(p.text_faint).child(tr(
                                "粘贴预览 · ▏表示光标位置",
                                "Preview · ▏ marks the cursor",
                            )))
                            .child(
                                div()
                                    .id(("snippet-output", seq))
                                    .max_h(px(112.))
                                    .overflow_y_scroll()
                                    .text_sm()
                                    .text_color(p.text)
                                    .child(e),
                            ),
                    )
                },
            )
            .child(
                div()
                    .id(("preview-body", seq))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    // 文字可以用鼠标选中（双击选词），编辑用 Ctrl+E 或下面的编辑按钮；
                    // 右键打开动作菜单
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.open_menu_for(pos, Some(event.position), window, cx);
                        }),
                    )
                    .child(body),
            )
            .child(self.render_preview_bar(clip, stats, p, cx))
    }

    /// 预览区底部：统计信息 + 常用操作按钮
    fn render_preview_bar(
        &self,
        clip: &Clip,
        stats: String,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = *p;
        let pos = self.selected;
        let text_like = !matches!(clip.kind, Kind::Image | Kind::File);
        let openable = matches!(clip.kind, Kind::Link | Kind::File | Kind::Image);
        type Handler = fn(&mut Popup, usize, &mut Window, &mut Context<Popup>);
        let button = |id: &'static str,
                      icon: Lucide,
                      tip: &'static str,
                      f: Handler,
                      cx: &mut Context<Self>| {
            icon_button(id, icon, tip, p).on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    if !this.busy() {
                        f(this, pos, window, cx);
                    }
                }),
            )
        };
        h_flex()
            .gap_1()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(p.text_faint)
                    .child(stats),
            )
            .child(button(
                "pv-copy",
                Lucide::Copy,
                tr("只复制，不粘贴", "Copy without pasting"),
                |this, pos, _, cx| this.copy_only(pos, cx),
                cx,
            ))
            .when(text_like, |d| {
                d.child(button(
                    "pv-edit",
                    Lucide::SquarePen,
                    tr("编辑 · Ctrl+E", "Edit · Ctrl+E"),
                    |this, pos, window, cx| this.start_edit(pos, window, cx),
                    cx,
                ))
            })
            .child(button(
                "pv-note",
                Lucide::StickyNote,
                tr("备注 · F2", "Note · F2"),
                |this, pos, window, cx| this.start_note(pos, window, cx),
                cx,
            ))
            .child(button(
                "pv-pin",
                if clip.pinned {
                    Lucide::StarOff
                } else {
                    Lucide::Star
                },
                if clip.pinned {
                    tr("取消收藏 · Ctrl+P", "Unpin · Ctrl+P")
                } else {
                    tr("收藏 · Ctrl+P", "Pin · Ctrl+P")
                },
                |this, pos, _, cx| this.toggle_pin(pos, cx),
                cx,
            ))
            .when(openable, |d| {
                d.child(button(
                    "pv-open",
                    Lucide::ExternalLink,
                    tr("打开 · Ctrl+O", "Open · Ctrl+O"),
                    |this, pos, _, cx| this.open(pos, cx),
                    cx,
                ))
            })
            .child(
                icon_button(
                    "pv-more",
                    Lucide::Ellipsis,
                    tr(
                        "更多动作 · Ctrl+K（或右键）",
                        "More actions · Ctrl+K (or right-click)",
                    ),
                    p,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_menu_for(pos, Some(event.position), window, cx);
                    }),
                ),
            )
    }

    /// 备注输入框（浮在弹窗底部右侧，和动作菜单同一位置）
    fn render_note(&self, uuid: &str, p: &Palette) -> impl IntoElement {
        let title = self
            .items
            .iter()
            .find(|c| c.uuid == uuid)
            .map(|c| c.title())
            .unwrap_or_default();
        v_flex()
            .id("note-panel")
            .key_context(NOTE_CONTEXT)
            .absolute()
            .right(px(14.))
            .bottom(px(46.))
            .w(px(420.))
            .p_3()
            .gap_2()
            .rounded(design::RADIUS_LG)
            .bg(p.popover)
            .border_1()
            .border_color(p.border)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                h_flex()
                    .gap_1p5()
                    .text_xs()
                    .text_color(p.text_faint)
                    .child(Icon::new(Lucide::StickyNote).xsmall())
                    .child(div().flex_none().child(tr("备注", "Note")))
                    .child(div().flex_none().child("·"))
                    .child(div().min_w_0().truncate().child(title)),
            )
            .child(
                div()
                    .px_2()
                    .h(px(34.))
                    .flex()
                    .items_center()
                    .rounded(design::RADIUS_MD)
                    .bg(p.search_bg)
                    .border_1()
                    .border_color(p.search_border)
                    .child(Input::new(&self.note_input).appearance(false).small()),
            )
            .child(
                h_flex()
                    .gap_3()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(hint(&["↵"], tr("保存", "Save"), p))
                    .child(hint(&["Esc"], tr("取消", "Cancel"), p))
                    .child(div().flex_1())
                    .child(div().text_color(p.text_faint).child(tr(
                        "清空后保存 = 删除备注",
                        "Save it empty to remove the note",
                    ))),
            )
    }

    fn render_editor(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        if let Some(draft) = &self.snippet_draft {
            return self.render_snippet_editor(draft, p, cx).into_any_element();
        }
        let target = self
            .preview
            .as_ref()
            .filter(|c| Some(&c.uuid) == self.editing.as_ref());
        let rich = target.is_some_and(|c| c.has_rich);
        v_flex()
            .flex_1()
            .min_w_0()
            .p_4()
            .gap_3()
            .bg(p.surface)
            .key_context(EDITOR_CONTEXT)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .size(px(22.))
                            .flex_none()
                            .rounded(design::RADIUS_MD)
                            .bg(p.accent_soft)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(Lucide::SquarePen).xsmall().text_color(p.accent)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child(tr("编辑", "Edit")),
                    )
                    .when_some(target, |d, clip| {
                        d.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(p.text_faint)
                                .child(format!(
                                    "{} · {}",
                                    clip.kind.label(),
                                    clip.source.as_deref().unwrap_or(tr("未知来源", "Unknown app"))
                                )),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_2()
                    .rounded(design::RADIUS_MD)
                    .bg(p.search_bg)
                    .border_1()
                    .border_color(p.search_border)
                    .child(
                        Textarea::new(&self.editor)
                            .appearance(false)
                            .h(relative(1.)),
                    ),
            )
            .child(div().text_xs().text_color(p.text_faint).child(if rich {
                tr("保存后替换这条记录。原来带的格式（字体、颜色等）会去掉，只保留文字。", "Saving replaces this item. Its formatting (fonts, colors…) is dropped; only the text is kept.")
            } else {
                tr("保存后替换这条记录，位置和收藏状态不变。", "Saving replaces this item; its position and pin stay the same.")
            }))
            .into_any_element()
    }

    /// 可以点的快捷键提示
    fn action_hint(
        &self,
        id: &'static str,
        keys: &[&'static str],
        label: &'static str,
        p: &Palette,
        cx: &mut Context<Self>,
        f: fn(&mut Self, &mut Window, &mut Context<Self>),
    ) -> Stateful<Div> {
        let p = *p;
        hint(keys, label, &p)
            .id(id)
            .px_1()
            .py_0p5()
            .rounded(px(5.))
            .cursor_pointer()
            .hover(move |s| s.bg(p.hover).text_color(p.text))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    f(this, window, cx);
                }),
            )
    }

    fn render_footer(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let queued = self
            .items
            .get(self.selected)
            .is_some_and(|clip| self.queue.contains(&clip.uuid));
        h_flex()
            .h(px(38.))
            .flex_none()
            .px_4()
            .gap_4()
            .border_t_1()
            .border_color(p.divider)
            .text_xs()
            .text_color(p.text_muted)
            .map(|d| {
                if self.editing.is_some() {
                    d.child(self.action_hint(
                        "f-save",
                        &["Ctrl", "S"],
                        tr("保存", "Save"),
                        p,
                        cx,
                        |this, w, cx| this.save_edit(false, w, cx),
                    ))
                    .child(self.action_hint(
                        "f-save-paste",
                        &["Ctrl", "↵"],
                        tr("保存并粘贴", "Save & paste"),
                        p,
                        cx,
                        |this, w, cx| this.save_edit(true, w, cx),
                    ))
                    .child(self.action_hint(
                        "f-discard",
                        &["Esc"],
                        tr("放弃修改", "Discard"),
                        p,
                        cx,
                        |this, w, cx| this.cancel_edit(w, cx),
                    ))
                } else if self.items.is_empty() {
                    d.child(self.action_hint(
                        "f-search",
                        &["Ctrl", "F"],
                        tr("搜索", "Search"),
                        p,
                        cx,
                        |this, w, cx| this.on_focus_search(&FocusSearch, w, cx),
                    ))
                } else {
                    d.child(self.action_hint(
                        "f-paste",
                        &["↵"],
                        tr("粘贴", "Paste"),
                        p,
                        cx,
                        |this, _, cx| {
                            if !this.busy() {
                                this.paste(this.selected, false, cx)
                            }
                        },
                    ))
                    .child(self.action_hint(
                        "f-menu",
                        &["Ctrl", "K"],
                        tr("更多动作", "Actions"),
                        p,
                        cx,
                        |this, w, cx| this.open_menu_for(this.selected, None, w, cx),
                    ))
                    .child(self.action_hint(
                        "f-edit",
                        &["Ctrl", "E"],
                        tr("编辑", "Edit"),
                        p,
                        cx,
                        |this, w, cx| {
                            if !this.busy() {
                                this.start_edit(this.selected, w, cx)
                            }
                        },
                    ))
                    .child(self.action_hint(
                        "f-queue",
                        &["Ctrl", "Q"],
                        if queued {
                            tr("移出队列", "Unqueue")
                        } else {
                            tr("加入队列", "Queue")
                        },
                        p,
                        cx,
                        |this, _, cx| {
                            if !this.busy() {
                                this.toggle_queue(this.selected, cx)
                            }
                        },
                    ))
                    .child(self.action_hint(
                        "f-filter",
                        &["Tab"],
                        tr("分类", "Category"),
                        p,
                        cx,
                        |this, w, cx| {
                            if !this.busy() {
                                this.change_filter(this.active_filter_ix() + 1, w, cx)
                            }
                        },
                    ))
                }
            })
            .child(div().flex_1())
            .when(!self.queue.is_empty() || self.queue_mode, |d| {
                d.child(
                    h_flex()
                        .flex_none()
                        .h(px(20.))
                        .px_1p5()
                        .gap_1()
                        .rounded(px(4.))
                        .bg(p.accent_soft)
                        .text_color(p.accent_text)
                        .child(Icon::new(Lucide::ListOrdered).xsmall())
                        .child(if self.queue_mode {
                            trf!("队列模式 · {}", "Queue mode · {}", self.queue.len())
                        } else {
                            trf!("队列 {}", "Queue {}", self.queue.len())
                        }),
                )
            })
            .map(|d| match (&self.config_error, &self.status) {
                (Some(err), _) => d.child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .text_color(rgb(0xDC2626))
                        .child(Icon::new(IconName::TriangleAlert).xsmall())
                        .child(div().truncate().child(err.clone())),
                ),
                (None, Some(status)) => d.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(p.accent_text)
                        .child(status.clone()),
                ),
                (None, None) if self.editing.is_none() => d.child(self.action_hint(
                    "f-close",
                    &["Esc"],
                    tr("关闭", "Close"),
                    p,
                    cx,
                    |this, _, cx| this.hide(true, cx),
                )),
                (None, None) => d,
            })
    }
}

impl Render for Popup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::new(cx.theme().is_dark());
        let window_size = window.viewport_size();

        // 选中项变化时读取它的完整内容（列表里的内容是截断过的）
        let selected_uuid = self.items.get(self.selected).map(|c| c.uuid.clone());
        if self.preview.as_ref().map(|c| &c.uuid) != selected_uuid.as_ref() {
            self.preview = self.full_clip(self.selected);
        }
        let preview = if self.editing.is_some() {
            Some(self.render_editor(&p, cx))
        } else {
            self.preview
                .as_ref()
                .map(|clip| self.render_preview(clip, &p, cx).into_any_element())
        };
        let empty = self.items.is_empty();
        let note_panel = self
            .note_for
            .as_ref()
            .map(|uuid| self.render_note(uuid, &p));
        let qr_panel = self
            .qr
            .as_ref()
            .map(|qr| self.render_qr(qr, &p, cx).into_any_element());
        let menu = self.menu.as_ref().map(|menu| {
            let view = cx.entity().downgrade();
            menu.render(
                &self.menu_search,
                &p,
                window_size,
                move |pos, window, cx| {
                    let _ = view.update(cx, |this, cx| this.pick_menu_entry(pos, window, cx));
                },
            )
        });

        // 虚拟列表：只渲染可见的那几行，历史再多滚动也流畅
        let list = uniform_list(
            "list",
            self.items.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                range
                    .map(|pos| this.render_row(pos, &p, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .min_h_0()
        .py_2()
        .track_scroll(&self.scroll);
        // 新建与选中项无关，固定在片段列表之上，不参与虚拟滚动和键盘选中。
        let list = v_flex()
            .w(design::LIST_WIDTH)
            .flex_none()
            .when(!empty && self.viewing_snippets() && !self.busy(), |d| {
                d.child(div().px_2().pt_2().child(self.new_snippet_button(&p, cx)))
            })
            .child(list);

        let content = h_flex()
            .flex_1()
            .min_h_0()
            .items_stretch()
            .when(empty && self.editing.is_none(), |d| {
                d.child(self.render_empty(&p, cx))
            })
            .when(!empty && self.snippet_draft.is_none(), |d| {
                d.child(list).child(div().w(px(1.)).bg(p.divider))
            })
            .children(preview);

        v_flex()
            .size_full()
            .relative()
            .bg(p.panel)
            .text_color(p.text)
            .text_sm()
            .key_context(CONTEXT)
            .on_action(cx.listener(Self::on_select_prev))
            .on_action(cx.listener(Self::on_select_next))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.move_page(false, cx)))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.move_page(true, cx)))
            .on_action(cx.listener(Self::on_focus_search))
            .on_action(cx.listener(Self::on_next_filter))
            .on_action(cx.listener(Self::on_prev_filter))
            .on_action(cx.listener(Self::on_dismiss))
            .on_action(cx.listener(Self::on_paste))
            .on_action(cx.listener(Self::on_paste_plain))
            .on_action(cx.listener(Self::on_toggle_pin))
            .on_action(cx.listener(Self::on_toggle_keep_on_top))
            .on_action(cx.listener(Self::on_toggle_queue_mode))
            .on_action(cx.listener(Self::on_delete))
            .on_action(cx.listener(Self::on_open))
            .on_action(cx.listener(Self::on_open_settings))
            .on_action(cx.listener(Self::on_open_menu))
            .on_action(cx.listener(Self::on_menu_prev))
            .on_action(cx.listener(Self::on_menu_next))
            .on_action(cx.listener(Self::on_menu_close))
            .on_action(cx.listener(Self::on_menu_confirm))
            .on_action(cx.listener(Self::on_toggle_queue))
            .on_action(cx.listener(Self::on_start_edit))
            .on_action(cx.listener(Self::on_copy_selection))
            .on_action(cx.listener(Self::on_save_edit))
            .on_action(cx.listener(Self::on_save_edit_and_paste))
            .on_action(cx.listener(Self::on_cancel_edit))
            .on_action(cx.listener(Self::on_edit_note))
            .on_action(cx.listener(Self::on_new_snippet))
            .on_action(cx.listener(Self::on_save_note))
            .on_action(cx.listener(Self::on_cancel_note))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                this.on_key_down(event, cx);
            }))
            .child(
                v_flex()
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(p.header_wash, 0.),
                        linear_color_stop(transparent_black(), 1.),
                    ))
                    .child(self.render_header(&p, cx))
                    .when(self.snippet_draft.is_none(), |d| {
                        d.child(self.render_filters(&p, cx))
                    }),
            )
            .child(div().h(px(1.)).bg(p.divider))
            .child(content)
            .child(self.render_footer(&p, cx))
            .when_some(menu, |d, menu| {
                d.child(
                    // 遮罩：挡住下面的列表和拖动区域，点一下关闭菜单
                    div()
                        .id("menu-scrim")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .bg(p.scrim)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| this.close_menu(window, cx)),
                        ),
                )
                .child(menu)
            })
            .when_some(qr_panel, |d, panel| d.child(panel))
            .when_some(note_panel, |d, panel| {
                d.child(
                    div()
                        .id("note-scrim")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .bg(p.scrim)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| this.close_note(window, cx)),
                        ),
                )
                .child(panel)
            })
            .with_animation(
                ("panel-show", self.show_count),
                Animation::new(design::SHOW_ANIMATION).with_easing(ease_out_quint()),
                |el, delta| {
                    el.opacity(delta)
                        .top(px((1.0 - delta) * design::SHOW_OFFSET))
                },
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PendingRestore, QueueRequests, VecDeque, design, enqueue_copy, match_excerpt, page_target,
    };

    #[test]
    fn search_excerpt_shows_the_hit_missing_from_the_title() {
        let text = "会议记录\r\n  报销单 INV-0042\r\n下一行";
        assert_eq!(match_excerpt("会议记录", text, "会议"), None);
        assert_eq!(match_excerpt("会议记录", text, ""), None);
        assert_eq!(
            match_excerpt("会议记录", text, "会议 inv").as_deref(),
            Some("…报销单 INV-0042")
        );
        assert_eq!(
            match_excerpt("图片", "识别文字\n会议纪要", "hyjy").as_deref(),
            Some("…会议纪要")
        );
        let title = "这是一个相当长的中文标题 📎 发票";
        assert_eq!(
            match_excerpt(title, "", "发票").as_deref(),
            Some("…文标题 📎 发票")
        );
    }

    #[test]
    fn paging_uses_whole_visible_rows_and_stops_at_the_ends() {
        let row = design::ROW_HEIGHT;
        assert_eq!(page_target(2, 20, row * 5.8, true), 7);
        assert_eq!(page_target(7, 20, row * 5.8, false), 2);
        assert_eq!(page_target(18, 20, row * 8., true), 19);
        assert_eq!(page_target(1, 20, row * 8., false), 0);
        assert_eq!(page_target(0, 3, row * 0., true), 1);
        assert_eq!(page_target(0, 0, row * 8., true), 0);
    }

    #[test]
    fn only_consecutive_copies_are_deduplicated() {
        let mut queue = VecDeque::new();
        let mut last = None;
        for id in ["A", "A", "B"] {
            enqueue_copy(&mut queue, &mut last, id.into());
        }
        assert_eq!(queue, ["A", "B"]);
        queue.pop_back(); // 对 B 点“不排队”
        enqueue_copy(&mut queue, &mut last, "A".into());
        assert_eq!(queue, ["A", "A"]);
        queue.clear();
        for id in ["A", "B", "A"] {
            enqueue_copy(&mut queue, &mut last, id.into());
        }
        assert_eq!(queue, ["A", "B", "A"]);
    }

    #[test]
    fn queued_presses_stay_with_their_target() {
        let mut requests = QueueRequests::default();
        assert!(requests.start_or_defer(10));
        assert!(!requests.start_or_defer(10));
        assert!(!requests.start_or_defer(10));
        assert_eq!(requests.take_next(), Some(10));
        // 新窗口主动按了一次，只能执行这一次，不能继承旧窗口剩下的一次。
        assert!(!requests.start_or_defer(20));
        assert_eq!(requests.take_next(), Some(20));
        assert_eq!(requests.take_next(), None);
        assert!(requests.start_or_defer(20));
    }

    #[test]
    fn cancelling_pending_presses_keeps_one_timer() {
        let mut requests = QueueRequests::default();
        assert!(requests.start_or_defer(10));
        assert!(!requests.start_or_defer(10));
        requests.cancel();
        assert!(!requests.start_or_defer(20));
        assert_eq!(requests.take_next(), Some(20));
        assert_eq!(requests.take_next(), None);
    }

    #[test]
    fn merged_paste_restores_the_first_copy_unless_replaced() {
        let merged = PendingRestore::after_paste("A".into(), 42, None);
        assert!(merged.changed);
        let original = |recorded: Option<&(u32, String)>, seq| {
            PendingRestore::original_for(Some(&merged), recorded, seq)
        };
        // 采集到了合并结果，也要恢复最初的 A。
        let combined = (42, "B + C".into());
        assert_eq!(original(Some(&combined), 42).as_deref(), Some("A"));
        assert_eq!(original(None, 42).as_deref(), Some("A"));
        // 用户又复制了别的。新的记录已采集时以它为准，未采集时不恢复。
        assert_eq!(original(Some(&(43, "D".into())), 43).as_deref(), Some("D"));
        assert_eq!(original(Some(&combined), 43), None);
        assert_eq!(original(None, 43), None);
    }

    #[test]
    fn expanding_the_original_snippet_still_requires_restore() {
        let paste = |id, expanded: bool| {
            PendingRestore::after_paste("A".into(), 42, (!expanded).then_some(id))
        };
        assert!(paste("A", true).changed);
        assert!(!paste("A", false).changed);
        assert!(paste("B", false).changed);
    }
}
