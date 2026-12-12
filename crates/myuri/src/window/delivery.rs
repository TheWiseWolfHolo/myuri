//! The same Markdown reader is used by instant, chat and history views. Code
//! and tables come from GPUI's parsed blocks, never a second ad-hoc parser.
use super::*;
use gpui_kit::component::text::TableData;

mod table;

fn web_link(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    Some(url.to_string())
}

fn block_button(id: &'static str, label: impl Into<gpui_kit::SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .cursor_pointer()
        .px(px(7.0))
        .py(px(3.0))
        .text_size(px(12.0))
        .rounded(px(5.0))
        .hover(|s| s.underline())
        .child(label.into())
}

pub(super) fn copy_button(
    label: impl Into<gpui_kit::SharedString>,
    text: gpui_kit::SharedString,
) -> Stateful<Div> {
    block_button("copy-block", label).on_click(move |_, _, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
    })
}

pub(crate) fn answer_view(state: &Entity<TextViewState>) -> TextView {
    let reply = state.entity_id();
    TextView::new(state)
        .selectable(true)
        .markdown_extensions(formula::extensions(state.downgrade()))
        // Model-provided image sources must never issue requests on display.
        // Explicitly captured/generated images have their own verified cards.
        .image_source(|_| gpui_kit::ImageSource::from("icons/image.svg"))
        .link(|link, _| web_link(&link.url).map(|url| link.clone().url(url)))
        .link_tooltip(|url, window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(url.to_string()).build(window, cx)
        })
        .code_block_actions(|block, _, _| {
            let label = block
                .lang()
                .filter(|name| {
                    !name.is_empty() && name.len() <= 24 && !name.contains(char::is_control)
                })
                .map_or_else(|| "复制源码".to_owned(), |lang| format!("复制 {lang}"));
            copy_button(label, block.code())
        })
        .table_actions(move |data, _, _| table::actions(data, reply))
}

impl ChatView {
    pub(super) fn quote_action(
        &self,
        index: usize,
        message: &Message,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if self.run.is_some()
            || self.waiting_material
            || self.applying
            || self.editing.is_some()
            || !self.attachments.is_empty()
            || !matches!(self.mode, Mode::Chat)
            || message.text.is_empty()
        {
            return None;
        }
        // Snapshot at pointer down, before the composer can steal the selection.
        let has_view = message.view.is_some();
        Some(
            div()
                .flex()
                .gap(px(2.0))
                .when(has_view, |row| {
                    row.child(
                        media_button(("quote-selection", index), "引用选中", self.palette)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    let text = this
                                        .messages
                                        .get(index)
                                        .and_then(|m| m.view.as_ref())
                                        .map(|view| view.read(cx).selected_text());
                                    if let Some(text) = text.filter(|text| !text.trim().is_empty())
                                    {
                                        this.quote_text(text, window, cx);
                                    } else {
                                        this.show_notice("先在这条回答中选择文字", cx);
                                    }
                                }),
                            ),
                    )
                })
                .child(
                    media_button(("quote-text", index), "引用全文", self.palette).on_click(
                        cx.listener(move |this, _, window, cx| {
                            if let Some(message) = this.messages.get(index) {
                                this.quote_text(message.text.clone(), window, cx);
                            }
                        }),
                    ),
                ),
        )
    }

    fn quote_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() || self.waiting_material || self.editing.is_some() || self.applying {
            return;
        }
        self.edit_target = None;
        self.proposal = None;
        self.retry_confirmation = None;
        self.quoting = true;
        self.source = "引用文字".to_owned();
        self.trusted.clear();
        self.waiting_material = true;
        self.show_context = true;
        self.push(Turn::user(text), Vec::new(), cx);
        self.scroll.set_follow_mode(FollowMode::Tail);
        self.input.update(cx, |input, cx| {
            input.set_placeholder("只引用上面这段文字，请输入问题", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn markdown_links_never_launch_local_handlers() {
        for link in [
            "file:///test.txt",
            "data:text/html,ignored",
            "custom:test",
            "https://user@host.test/",
        ] {
            assert!(web_link(link).is_none());
        }
        assert_eq!(
            web_link("https://EXAMPLE.test/a").as_deref(),
            Some("https://example.test/a")
        );
    }

    #[test]
    fn tables_preserve_empty_fields_and_escaped_delimiters() {
        let table_text =
            |data: &TableData| table::Grid::new(data).and_then(|grid| grid.copy_text().ok());
        let mut table = TableData {
            headers: vec!["A".into(), "B".into(), "C".into()],
            rows: vec![vec!["1".into(), String::new(), "A|B".into()]],
            ..Default::default()
        };
        assert_eq!(table_text(&table).as_deref(), Some("A\tB\tC\r\n1\t\tA|B"));
        table.rows[0].pop();
        assert!(table_text(&table).is_none());
    }
}
