//! 片段工作区。只有保存才会修改历史、名称和全局按键。
use super::*;

pub(super) struct Draft {
    clipboard: String,
    slot: Option<usize>,
    variables_open: bool,
}

pub(super) fn name_hint() -> &'static str {
    tr("名称或备注，例如：翻译", "Name or note, e.g. Translate")
}

fn presets() -> [(&'static str, &'static str); 4] {
    [
        (
            tr("翻译", "Translate"),
            tr(
                "请将下面的内容翻译成中文，保留原文的段落、代码和专有名词。只输出译文。\n\n{clipboard}",
                "Translate the following into English. Preserve paragraphs, code and proper nouns. Return only the translation.\n\n{clipboard}",
            ),
        ),
        (
            tr("润色", "Polish"),
            tr(
                "请润色以下文字，使表达简洁自然。保留原意、数据和专业术语，不补充原文没有的信息。\n\n{clipboard}",
                "Edit this text for clarity and concision. Preserve its meaning, numbers and terminology. Do not add new claims.\n\n{clipboard}",
            ),
        ),
        (
            tr("总结", "Summarize"),
            tr(
                "请把下面的内容整理成要点，最后单独列出待办事项、负责人和截止日期。原文没有提到的请标为未说明。\n\n{clipboard}",
                "Summarize the key points, then list actions, owners and deadlines. Mark missing details as unspecified.\n\n{clipboard}",
            ),
        ),
        (
            tr("工作日志", "Daily log"),
            tr(
                "工作日志 · {date} {weekday}\n\n今日完成\n- {cursor}\n\n遇到的问题\n- \n\n明日计划\n- ",
                "Daily log · {date} {weekday}\n\nCompleted\n- {cursor}\n\nBlockers\n- \n\nTomorrow\n- ",
            ),
        ),
    ]
}

fn variables() -> [(&'static str, &'static str); 6] {
    [
        (tr("剪贴板", "Clipboard"), "{clipboard}"),
        (tr("光标", "Cursor"), "{cursor}"),
        (tr("日期", "Date"), "{date}"),
        (tr("时间", "Time"), "{time}"),
        (tr("星期", "Weekday"), "{weekday}"),
        (tr("日期时间", "Date & time"), "{datetime}"),
    ]
}

impl Popup {
    pub(super) fn begin_snippet(
        &mut self,
        uuid: &str,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.snippet_name
            .update(cx, |s, cx| s.set_value(name.to_owned(), window, cx));
        self.snippet_draft = Some(Draft {
            clipboard: self.preview_clipboard(uuid),
            slot: self.slot_for(uuid),
            variables_open: false,
        });
    }

    fn preview_clipboard(&self, uuid: &str) -> String {
        self.store
            .latest_template_text(uuid)
            .ok()
            .flatten()
            .unwrap_or_default()
            .chars()
            .take(PREVIEW_CHARS * 2 + 1)
            .collect()
    }

    pub(super) fn update_snippet_preview(&mut self) {
        if self.snippet_draft.is_some()
            && let Some(uuid) = self.editing.as_deref()
        {
            let clipboard = self.preview_clipboard(uuid);
            if let Some(draft) = &mut self.snippet_draft {
                draft.clipboard = clipboard;
            }
        }
    }

    fn insert_snippet_text(
        &mut self,
        text: &'static str,
        name: Option<&'static str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_draft.is_none() {
            return;
        }
        let inserted = self.editor.update(cx, |s, cx| {
            if s.marked_text_range(window, cx).is_some() {
                return false;
            }
            s.replace(text, window, cx);
            s.focus(window, cx);
            true
        });
        if inserted {
            if let Some(name) = name
                && self.snippet_name.read(cx).value().trim().is_empty()
            {
                self.snippet_name
                    .update(cx, |s, cx| s.set_value(name, window, cx));
            }
            self.status = None;
            cx.notify();
        }
    }

    pub(super) fn close_variables(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(draft) = &mut self.snippet_draft
            && std::mem::take(&mut draft.variables_open)
        {
            cx.notify();
            return true;
        }
        false
    }

    fn variable_button(open: bool, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .id("insert-variable")
            .gap_1()
            .px_2()
            .h(px(28.))
            .rounded(design::RADIUS_SM)
            .cursor_pointer()
            .bg(if open { p.selected } else { p.accent_soft })
            .text_color(p.accent_text)
            .hover(move |s| s.bg(p.selected))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, w, cx| {
                    // 按下按钮时保留正文选区。点第二次时菜单的外部点击监听也会收到同一事件。
                    w.prevent_default();
                    if let Some(draft) = &mut this.snippet_draft {
                        draft.variables_open = !open;
                        cx.notify();
                    }
                }),
            )
            .child(Icon::new(Lucide::Braces).small())
            .child(tr("插入变量", "Insert variable"))
            .child(if open { "▴" } else { "▾" })
    }

    fn variable_menu(p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let ctx = template::Context {
            now: win::local_time(),
            clipboard: "",
        };
        let mut menu = v_flex()
            .id("snippet-variables")
            .absolute()
            .top(px(32.))
            .right_0()
            .w(px(302.))
            .occlude()
            .rounded(design::RADIUS_MD)
            .bg(p.popover)
            .shadow_lg()
            .border_1()
            .border_color(p.border)
            .p_1()
            .text_xs()
            .on_mouse_down(MouseButton::Left, |_, w, cx| {
                w.prevent_default();
                cx.stop_propagation();
            })
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.close_variables(cx);
            }));
        for (i, (label, token)) in variables().into_iter().enumerate() {
            // 只展示格式示例，避免在菜单里直接显示最近复制的文本。
            let example = match token {
                "{clipboard}" => tr("最近的文字", "Recent text").to_owned(),
                "{cursor}" => tr("▏输入位置", "▏Caret").to_owned(),
                _ => template::expand(token, &ctx).text,
            };
            menu = menu.child(
                h_flex()
                    .id(("variable", i))
                    .h(px(28.))
                    .px_2()
                    .gap_2()
                    .rounded(design::RADIUS_SM)
                    .cursor_pointer()
                    .hover(move |s| s.bg(p.accent_soft))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.close_variables(cx);
                        this.insert_snippet_text(token, None, w, cx);
                    }))
                    .child(div().w(px(68.)).text_color(p.text).child(label))
                    .child(div().text_color(p.accent_text).child(token))
                    .child(div().flex_1())
                    .child(div().text_color(p.text_muted).child(example)),
            );
        }
        menu
    }

    pub(super) fn render_snippet_editor(
        &self,
        draft: &Draft,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = *p;
        let value = self.editor.read(cx).value();
        let expanded = template::preview(
            &value,
            &template::Context {
                now: win::local_time(),
                clipboard: &draft.clipboard,
            },
            PREVIEW_CHARS,
        );
        let blank = value.is_empty();
        let missing = draft.clipboard.is_empty()
            && (value.contains("{clipboard}") || value.contains("{剪贴板}"));
        let is_new = self.editing.as_deref() == Some(NEW_SNIPPET);
        let mut head = h_flex()
            .gap_2()
            .flex_none()
            .child(Icon::new(Lucide::Scissors).small().text_color(p.accent))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(if is_new {
                        tr("新建片段", "New snippet")
                    } else {
                        tr("编辑片段", "Edit snippet")
                    }),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .rounded(design::RADIUS_MD)
                    .bg(p.search_bg)
                    .border_1()
                    .border_color(p.search_border)
                    .px_2()
                    .py_1()
                    .child(div().text_color(p.accent).child("/"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.snippet_name).small().appearance(false)),
                    ),
            );
        if is_new && blank {
            head = head.child(
                div()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(tr("从模板开始", "Start with")),
            );
            for (i, (name, body)) in presets().into_iter().enumerate() {
                head = head.child(
                    div()
                        .id(("preset", i))
                        .px_2()
                        .py_1()
                        .rounded(design::RADIUS_MD)
                        .text_xs()
                        .bg(p.accent_soft)
                        .text_color(p.accent_text)
                        .cursor_pointer()
                        .hover(move |s| s.bg(p.selected))
                        .on_mouse_down(MouseButton::Left, |_, w, _| w.prevent_default())
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.insert_snippet_text(body, Some(name), w, cx)
                        }))
                        .child(name),
                );
            }
        } else {
            head = head.child(
                div()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(tr("保存后在搜索框输入 /名称", "Search /name after saving")),
            );
        }
        let source = v_flex()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .gap_2()
            .child(
                h_flex()
                    .text_xs()
                    .text_color(p.text_muted)
                    .justify_between()
                    .child(tr("片段内容", "Template"))
                    .child(Self::variable_button(draft.variables_open, p, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .rounded(design::RADIUS_MD)
                    .p_2()
                    .bg(p.search_bg)
                    .border_1()
                    .border_color(p.search_border)
                    .child(
                        Textarea::new(&self.editor)
                            .appearance(false)
                            .h(relative(1.)),
                    ),
            )
            .when(draft.variables_open, |d| {
                d.child(Self::variable_menu(p, cx))
            });
        let preview = v_flex().flex_1().min_w_0().min_h_0().gap_2()
            .child(h_flex().h(px(28.)).gap_2().text_xs().text_color(p.text_muted)
                .child(div().text_color(p.accent_text).child(tr("粘贴预览","Live preview")))
                .child(div().min_w_0().truncate().child(if missing {
                    tr("暂无可用的剪贴板文字", "No recent text")
                } else { tr("▏表示光标位置","▏ marks the cursor") })))
            .child(div().id("snippet-preview").flex_1().min_h_0().overflow_y_scroll()
                .p_3().rounded(design::RADIUS_MD).bg(p.code_bg).text_sm()
                .line_height(relative(1.55)).text_color(if blank { p.text_muted } else { p.text })
                .child(if blank {
                    tr("在左侧输入文字，或从上方选择模板。\n\n剪贴板变量会填入最近的文字。模板只生成文本，不会发送给 AI。",
                       "Type on the left or choose a template above.\n\nClipboard inserts recent text. Templates do not send anything to AI.").to_owned()
                } else { expanded }));
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .p_3()
            .gap_2()
            .bg(p.surface)
            .key_context(EDITOR_CONTEXT)
            .child(head)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .gap_3()
                    .child(source)
                    .child(preview),
            )
            .child(self.render_snippet_slots(draft, &p, cx))
    }
}

pub(super) fn phrase(query: &str) -> Option<&str> {
    let name = query.strip_prefix(['/', '／'])?;
    // 让多段路径和网址继续走普通历史搜索。
    (!name.contains(['/', '\\'])).then(|| name.trim())
}

impl Popup {
    pub(super) fn slot_for(&self, uuid: &str) -> Option<usize> {
        self.snippet_slots
            .iter()
            .position(|v| v.as_deref() == Some(uuid))
    }

    pub(super) fn sync_snippet_slots(&mut self) {
        match self.store.snippet_slots() {
            Ok(slots) if slots != self.snippet_slots => {
                self.snippet_slots = slots.clone();
                let _ = self.tx.try_send(AppCommand::SnippetSlots(slots));
            }
            Err(err) => log_line(format!("[snippet] {err}")),
            _ => {}
        }
    }

    pub(super) fn save_snippet_details(
        &mut self,
        uuid: &str,
        new: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(draft) = &self.snippet_draft else {
            return true;
        };
        let value = self.snippet_name.read(cx).value();
        let name = value.trim();
        // 新建相同正文会复用已有记录，不用空字段抹掉它的备注和快捷键。
        if (!new || !name.is_empty())
            && let Err(err) = self.store.set_note(uuid, name)
        {
            self.set_status(
                trf!("名称保存失败：{err}", "Could not save name: {err}"),
                cx,
            );
            return false;
        }
        if (!new || draft.slot.is_some())
            && self.slot_for(uuid) != draft.slot
            && let Err(err) = self.store.set_snippet_slot(uuid, draft.slot)
        {
            self.sync_snippet_slots();
            self.set_status(
                trf!("快捷键保存失败：{err}", "Could not save shortcut: {err}"),
                cx,
            );
            return false;
        }
        self.snippet_draft = None;
        self.status = Some(tr("已保存片段", "Snippet saved").into());
        true
    }

    fn render_snippet_slots(
        &self,
        draft: &Draft,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = *p;
        let mut row = h_flex()
            .gap_1()
            .flex_none()
            .text_xs()
            .text_color(p.text_muted)
            .child(tr("全局快捷键", "Global shortcut"))
            .child(div().mx_1().text_color(p.text).child("Ctrl + Alt +"));
        for (i, owner) in self.snippet_slots.iter().enumerate() {
            let used = owner.is_some() && owner.as_ref() != self.editing.as_ref();
            let chosen = draft.slot == Some(i);
            row = row.child(
                div()
                    .id(("snippet-slot", i))
                    .w(px(25.))
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(design::RADIUS_SM)
                    .bg(p.code_bg)
                    .when(used, |d| {
                        d.text_color(p.text_faint).opacity(0.5).tooltip(|w, cx| {
                            Tooltip::new(tr("已分配给其他片段", "Assigned to another snippet"))
                                .build(w, cx)
                        })
                    })
                    .when(!used, |d| {
                        d.cursor_pointer()
                            .hover(move |s| s.bg(p.accent_soft).text_color(p.accent_text))
                            .on_mouse_down(MouseButton::Left, |_, w, _| w.prevent_default())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(draft) = &mut this.snippet_draft {
                                    draft.slot = (draft.slot != Some(i)).then_some(i);
                                    cx.notify();
                                }
                            }))
                    })
                    .when(chosen, |d| {
                        d.bg(p.accent_soft)
                            .text_color(p.accent_text)
                            .border_1()
                            .border_color(p.accent)
                    })
                    .child((i + 1).to_string()),
            );
        }
        row.child(
            div()
                .ml_1()
                .min_w_0()
                .truncate()
                .child(if draft.slot.is_some() {
                    tr("再点一次取消", "Click again to unset")
                } else {
                    tr("可选 · 保存后生效", "Optional · applies on save")
                }),
        )
    }

    pub fn snippet_hotkey_warning(&mut self, message: String, cx: &mut Context<Self>) {
        self.show_toast(
            Notice::new(
                Tone::Warning,
                Lucide::TriangleAlert,
                tr("片段快捷键不可用", "Snippet shortcut unavailable"),
            )
            .detail(message.clone()),
            cx,
        );
        self.set_status(message, cx);
    }

    pub fn paste_snippet_hotkey(&mut self, uuid: &str, target: isize, cx: &mut Context<Self>) {
        if target == 0
            || target == self.hwnd
            || self.busy()
            || self.menu.is_some()
            || win::foreground() != target
            || self.slot_for(uuid).is_none()
        {
            return;
        }
        let Ok(Some(clip)) = self.store.get(uuid) else {
            self.sync_snippet_slots();
            return;
        };
        if !clip.snippet {
            self.sync_snippet_slots();
            return;
        }
        let expanded = self.snippet_expansion(&clip);
        if win::foreground() != target {
            return;
        }
        let result = match &expanded {
            Some(e) => self.write_text(&e.text),
            None => self.write_to_clipboard(&clip, false),
        };
        if let Err(err) = result {
            self.snippet_hotkey_warning(err, cx);
        } else if !self.config.auto_paste {
            self.show_toast(
                Notice::new(
                    Tone::Success,
                    Lucide::Scissors,
                    tr("已复制片段", "Snippet copied"),
                ),
                cx,
            );
        } else if !win::send_paste_over_held_modifiers(
            target,
            expanded.map_or(0, |e| e.cursor_back),
        ) {
            self.snippet_hotkey_warning(
                tr(
                    "未能粘贴，请确认目标窗口",
                    "Could not paste. Check the target window.",
                )
                .into(),
                cx,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PREVIEW_CHARS, phrase, presets, template, variables};

    #[test]
    fn slash_is_scoped_to_the_popup_and_respects_paths() {
        assert_eq!(phrase("/"), Some(""));
        assert_eq!(phrase("／翻译"), Some("翻译"));
        assert_eq!(phrase("/Daily log "), Some("Daily log"));
        for query in ["https://example.org", "/usr/bin", "//server", "a/b", "翻译"] {
            assert_eq!(phrase(query), None);
        }
    }

    #[test]
    fn snippet_buttons_and_presets_expand_without_recursing() {
        let ctx = template::Context {
            now: Default::default(),
            clipboard: "📋{date}",
        };
        for (_, token) in variables() {
            assert!(template::has_variables(token));
        }
        for (i, (name, body)) in presets().into_iter().enumerate() {
            assert!(!name.is_empty());
            let preview = template::preview(body, &ctx, PREVIEW_CHARS);
            assert_eq!(preview.replace('▏', ""), template::expand(body, &ctx).text);
            assert!(if i == 3 {
                preview.contains('▏')
            } else {
                preview.contains(ctx.clipboard)
            });
        }
    }
}
