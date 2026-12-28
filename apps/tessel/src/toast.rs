//! 复制提示：屏幕底部中间（位置可以在设置里改）的小胶囊，显示一下就淡出。
//!
//! 是一个独立的小窗口：不抢焦点（WS_EX_NOACTIVATE）、不出现在任务栏里，
//! 所以不会打断正在进行的输入。粘贴队列的进度也用它来提示。
//! 带按钮的提示（"不排队"）显示得久一些，鼠标停在上面时不会消失。

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::h_flex;
use gpui_kit::component::{ActiveTheme, Icon};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use tessel_core::i18n::tr;
use tessel_core::trf;
use tessel_core::{Clip, Kind, ToastPosition};

use crate::design::{Palette, parse_hex_color};
use crate::win;

pub const WINDOW_W: f32 = 460.0;
/// 靠右显示时胶囊和窗口右边的距离（留出阴影的位置）
const RIGHT_INSET: f32 = 14.0;
pub const WINDOW_H: f32 = 84.0;
/// 完整显示的时长（不含淡入淡出）
const HOLD: Duration = Duration::from_millis(1500);
/// 带按钮的提示：留出时间去点
const ACTION_HOLD: Duration = Duration::from_millis(4000);
/// 鼠标停在提示上时，每隔这么久再看一次移开了没有
const HOVER_RECHECK: Duration = Duration::from_millis(400);
const ENTER: Duration = Duration::from_millis(260);
const LEAVE: Duration = Duration::from_millis(220);

#[derive(Clone, Copy, PartialEq)]
pub enum Tone {
    Success,
    Info,
    Warning,
}

/// 一条提示的内容
#[derive(Clone)]
pub struct Notice {
    pub tone: Tone,
    pub icon: IconName,
    pub title: SharedString,
    /// 标题旁边的小标签（类型、队列进度）
    pub tag: Option<SharedString>,
    pub detail: SharedString,
    /// 颜色记录显示一个色块
    pub swatch: Option<Hsla>,
    /// 同一条复制提示可以同时提供“还原”和“不排队”
    actions: Vec<NoticeAction>,
}

/// 提示上的按钮：点击后执行 `run`，提示随即被新的提示替换或隐藏
#[derive(Clone)]
struct NoticeAction {
    label: SharedString,
    run: Rc<dyn Fn(&mut App)>,
}

impl Notice {
    pub fn new(tone: Tone, icon: IconName, title: impl Into<SharedString>) -> Self {
        Self {
            tone,
            icon,
            title: title.into(),
            tag: None,
            detail: SharedString::default(),
            swatch: None,
            actions: Vec::new(),
        }
    }

    pub fn action(
        mut self,
        label: impl Into<SharedString>,
        run: impl Fn(&mut App) + 'static,
    ) -> Self {
        self.actions.push(NoticeAction {
            label: label.into(),
            run: Rc::new(run),
        });
        self
    }

    pub fn tag(mut self, tag: impl Into<SharedString>) -> Self {
        self.tag = Some(tag.into());
        self
    }

    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = detail.into();
        self
    }

    /// "已复制"：类型 + 内容摘要
    pub fn copied(clip: &Clip) -> Self {
        let mut notice = Self::new(Tone::Success, IconName::Check, tr("已复制", "Copied"))
            .tag(clip.kind.label())
            .detail(summary(clip));
        if clip.kind == Kind::Color {
            notice.swatch = parse_hex_color(&clip.content);
        }
        notice
    }
}

/// 一行内容摘要
pub fn summary(clip: &Clip) -> String {
    match clip.kind {
        Kind::Image => clip
            .image
            .as_ref()
            .map(|i| format!("{} × {}", i.width, i.height))
            .unwrap_or_default(),
        Kind::File => {
            let files: Vec<&str> = clip.files().collect();
            let first = files
                .first()
                .map(|p| tessel_core::model::file_name(p))
                .unwrap_or_default();
            if files.len() > 1 {
                trf!("{first} 等 {} 个文件", "{first} · {} files", files.len())
            } else {
                first.to_string()
            }
        }
        _ => text_summary(&clip.content),
    }
}

/// 文字的一行摘要：第一行非空的内容，多行时带上行数
pub fn text_summary(text: &str) -> String {
    const MAX: usize = 36;
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let mut s: String = line.chars().take(MAX).collect();
    let lines = text.lines().count().max(1);
    if line.chars().count() > MAX || lines > 1 {
        s.push('…');
    }
    if lines > 1 {
        trf!("{s}  · {lines} 行", "{s}  · {lines} lines")
    } else {
        s
    }
}

pub struct Toast {
    hwnd: isize,
    notice: Option<Notice>,
    position: ToastPosition,
    /// 鼠标停在提示上（带按钮的提示这时不消失）
    hovered: bool,
    /// 每显示一次加一：新提示顶掉旧提示时，旧提示的定时器失效
    generation: usize,
    leaving: bool,
}

impl Toast {
    pub fn new(hwnd: isize) -> Self {
        Self {
            hwnd,
            notice: None,
            position: ToastPosition::default(),
            hovered: false,
            generation: 0,
            leaving: false,
        }
    }

    pub fn show(&mut self, notice: Notice, position: ToastPosition, cx: &mut Context<Self>) {
        self.generation += 1;
        self.leaving = false;
        let hold = if notice.actions.is_empty() {
            HOLD
        } else {
            ACTION_HOLD
        };
        self.notice = Some(notice);
        self.position = position;
        win::place_toast(self.hwnd, position);
        win::show_no_activate(self.hwnd);
        cx.notify();

        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ENTER + hold).await;
            loop {
                // 鼠标停在带按钮的提示上：等它移开
                let wait = this
                    .update(cx, |t, _| {
                        t.generation == generation
                            && t.hovered
                            && t.notice.as_ref().is_some_and(|n| !n.actions.is_empty())
                    })
                    .unwrap_or(false);
                if !wait {
                    break;
                }
                cx.background_executor().timer(HOVER_RECHECK).await;
            }
            let still_current = this
                .update(cx, |t, cx| {
                    if t.generation == generation {
                        t.leaving = true;
                        cx.notify();
                    }
                    t.generation == generation
                })
                .unwrap_or(false);
            if !still_current {
                return;
            }
            cx.background_executor().timer(LEAVE).await;
            let _ = this.update(cx, |t, cx| {
                if t.generation == generation {
                    win::hide(t.hwnd);
                    t.notice = None;
                    t.hovered = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

impl Render for Toast {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::new(cx.theme().is_dark());
        // 靠右的位置：胶囊贴着窗口右边（窗口本身贴着屏幕右边）
        let root = div().size_full().flex().items_center().map(|d| {
            if self.position.is_right() {
                d.justify_end().pr(px(RIGHT_INSET))
            } else {
                d.justify_center()
            }
        });
        let Some(notice) = &self.notice else {
            return root.into_any_element();
        };
        let tint: Hsla = match notice.tone {
            Tone::Success => rgb(0x22C55E).into(),
            Tone::Info => p.accent,
            Tone::Warning => rgb(0xF59E0B).into(),
        };
        // 深色主题下用接近黑的底，浅色下用白底，都带一点透明，像系统的浮层
        let (bg, border, title_color, detail_color) = if p.dark {
            (
                hsla(240. / 360., 0.06, 0.12, 0.97),
                hsla(0., 0., 1., 0.08),
                hsla(0., 0., 0.98, 1.),
                hsla(0., 0., 0.98, 0.62),
            )
        } else {
            (
                hsla(0., 0., 1., 0.98),
                hsla(240. / 360., 0.1, 0.2, 0.08),
                hsla(240. / 360., 0.1, 0.12, 1.),
                hsla(240. / 360., 0.06, 0.25, 0.62),
            )
        };
        let shadow = vec![
            BoxShadow {
                color: hsla(0., 0., 0., if p.dark { 0.35 } else { 0.08 }),
                offset: point(px(0.), px(1.)),
                blur_radius: px(2.),
                spread_radius: px(0.),
                inset: false,
            },
            BoxShadow {
                color: hsla(0., 0., 0., if p.dark { 0.45 } else { 0.14 }),
                offset: point(px(0.), px(8.)),
                blur_radius: px(24.),
                spread_radius: px(-6.),
                inset: false,
            },
        ];
        let dot = match notice.swatch {
            Some(color) => div()
                .size(px(24.))
                .flex_none()
                .rounded_full()
                .bg(color)
                .border_2()
                .border_color(hsla(0., 0., 1., if p.dark { 0.25 } else { 0.9 })),
            None => div()
                .size(px(24.))
                .flex_none()
                .rounded_full()
                .bg(tint)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Icon::new(notice.icon)
                        .size(px(14.))
                        .text_color(hsla(0., 0., 1., 1.)),
                ),
        };
        let actions = notice.actions.iter().cloned().enumerate();
        let pill = h_flex()
            .id("toast-pill")
            .on_hover(cx.listener(|t, hovered: &bool, _, _| t.hovered = *hovered))
            .relative()
            .max_w(px(WINDOW_W - 40.))
            .h(px(40.))
            .pl(px(8.))
            .pr(px(if notice.actions.is_empty() { 16. } else { 7. }))
            .gap(px(10.))
            .rounded_full()
            .bg(bg)
            .border_1()
            .border_color(border)
            .shadow(shadow)
            .text_size(px(13.))
            .child(dot)
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(title_color)
                    .child(notice.title.clone()),
            )
            .when(!notice.detail.is_empty() && notice.actions.len() < 2, |d| {
                d.child(div().flex_none().w(px(1.)).h(px(14.)).bg(border))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(detail_color)
                            .child(notice.detail.clone()),
                    )
            })
            .when_some(notice.tag.clone(), |d, tag| {
                d.child(
                    div()
                        .flex_none()
                        .px(px(7.))
                        .py(px(1.))
                        .rounded_full()
                        .bg(if p.dark {
                            hsla(0., 0., 1., 0.08)
                        } else {
                            hsla(240. / 360., 0.1, 0.2, 0.06)
                        })
                        .text_size(px(11.))
                        .text_color(detail_color)
                        .child(tag),
                )
            })
            .children(actions.map(|(i, action)| {
                div()
                    .id(("toast-action", i))
                    .flex_none()
                    .ml(px(2.))
                    .px(px(10.))
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .rounded_full()
                    .cursor_pointer()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.accent_text)
                    .bg(p.accent_soft)
                    .hover(move |s| s.bg(p.accent).text_color(hsla(0., 0., 1., 1.)))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        // 回调会更新弹窗、再显示新提示（更新这个提示窗口）：放到这次事件处理之后
                        let run = action.run.clone();
                        cx.defer(move |cx| run(cx));
                    })
                    .child(action.label)
            }));

        // 进出场的移动方向：在屏幕上方时从上面滑进来
        let dir = if self.position.is_top() { -1. } else { 1. };
        let pill = if self.leaving {
            pill.with_animation(
                ("toast-leave", self.generation),
                Animation::new(LEAVE).with_easing(ease_in_out),
                move |el, t| el.opacity(1.0 - t).top(px(t * 4. * dir)),
            )
            .into_any_element()
        } else {
            pill.with_animation(
                ("toast-enter", self.generation),
                Animation::new(ENTER).with_easing(ease_out_quint()),
                move |el, t| el.opacity(t).top(px((1.0 - t) * 10. * dir)),
            )
            .into_any_element()
        };
        root.child(pill).into_any_element()
    }
}

/// 创建提示窗口（隐藏状态）
pub fn open(cx: &mut App) -> Option<Entity<Toast>> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let bounds = Bounds::centered(None, size(px(WINDOW_W), px(WINDOW_H)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        kind: WindowKind::PopUp,
        // 和主弹窗一样：以 show: true 创建，在构建闭包里立刻隐藏（首帧之前，不会闪烁）
        show: true,
        focus: false,
        is_resizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..Default::default()
    };
    // 不用 gpui_kit::open_window：它外面包的 Root 会铺一层主题背景色，窗口就不透明了。
    // 提示里没有输入框、弹出层，不需要 Root。
    cx.open_window(options, |window, cx| {
        let hwnd = match window.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
            _ => panic!("expected a Win32 window handle"),
        };
        win::hide(hwnd);
        win::make_overlay(hwnd);
        win::set_title(hwnd, "Tessel 提示");
        cx.new(|_| Toast::new(hwnd))
    })
    .and_then(|handle| handle.entity(cx))
    .inspect_err(|err| crate::log_line(format!("[warn] 创建提示窗口失败：{err}")))
    .ok()
}

#[cfg(test)]
mod tests {
    use super::{IconName, Notice, Tone};

    #[test]
    fn queued_reflow_keeps_both_actions() {
        let notice = Notice::new(Tone::Success, IconName::Check, "Line breaks fixed")
            .action("Undo", |_| {})
            .action("Unqueue", |_| {});
        let labels: Vec<&str> = notice.actions.iter().map(|a| a.label.as_ref()).collect();
        assert_eq!(labels, ["Undo", "Unqueue"]);
    }
}
