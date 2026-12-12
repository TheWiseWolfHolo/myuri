//! Explicit short-lived choices for a series of translations. No sentence or
//! command history, and never carry the glossary to a different destination.
use super::*;
use gpui_kit::component::input::{Input, InputState};
use std::{cell::RefCell, collections::BTreeMap};

pub(super) struct TermEditor {
    source: Entity<InputState>,
    translation: Entity<InputState>,
}

struct Glossary {
    owner: String,
    destination: String,
    entries: BTreeMap<String, Term>,
}

struct Term {
    translation: String,
    ticket: crate::events::Temporary,
    expires: Instant,
}

thread_local! {
    static TERMS: RefCell<Option<Glossary>> = const { RefCell::new(None) };
}

pub(crate) fn forget_temporary_terms() -> bool {
    TERMS.with_borrow_mut(|terms| {
        let Some(g) = terms else { return false };
        let old = g.entries.len();
        let now = Instant::now();
        g.entries.retain(|_, term| !term.ticket.revoked() && term.expires > now);
        let changed = g.entries.len() != old;
        if g.entries.is_empty() { *terms = None; }
        changed
    })
}

impl ChatView {
    pub fn session_locked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trusted.clear();
        let completed = self.delayed_dictation.take();
        self.cancel_dictation();
        self.delayed_dictation = completed;
        if self.quick_result.is_some_and(|r| r.ticket.revoked()) {
            self.retire_quick(window, cx);
        } else {
            // Keep unsent input and the user's in-progress term edit.
            cx.notify();
        }
    }

    fn temporary_terms(&self, destination: &str) -> BTreeMap<String, String> {
        forget_temporary_terms();
        TERMS.with_borrow(|terms| {
            terms
                .as_ref()
                .filter(|g| g.owner == self.assistant.stable_id() && g.destination == destination)
                .map(|g| g.entries.iter().map(|(key, term)| (key.clone(), term.translation.clone())).collect())
                .unwrap_or_default()
        })
    }

    pub(super) fn prompt_for(&self, route: &Route, text: &str, instruction: &str) -> String {
        let mut assistant = self.assistant.clone();
        if assistant.task() == "translate" {
            assistant
                .preferences
                .glossary
                .extend(self.temporary_terms(&route.destination_id()));
        }
        config::task_prompt(&self.system, &assistant, text, instruction)
    }

    pub(super) fn edit_terms(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.term_editor.take().is_none() {
            let source = cx.new(|cx| InputState::new(window, cx).placeholder("原词"));
            let translation = cx.new(|cx| InputState::new(window, cx).placeholder("译法"));
            source.update(cx, |input, cx| input.focus(window, cx));
            self.term_editor = Some(TermEditor { source, translation });
        }
        cx.notify();
    }

    fn store_term(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.term_editor else {
            return;
        };
        let Ok(route) = &self.route else { return };
        let source = editor.source.read(cx).value().trim().to_string();
        let translation = editor.translation.read(cx).value().trim().to_string();
        if source.is_empty() || translation.is_empty() || source.len() > 256 || translation.len() > 512 {
            return self.show_notice("请填写简短的原词与译法", cx);
        }
        let destination = route.destination_id();
        let owner = self.assistant.stable_id();
        let term = Term {
            translation,
            ticket: crate::events::Temporary::new(),
            expires: Instant::now() + Duration::from_secs(1800),
        };
        // A late restriction must not erase a later choice, and adding a word
        // must not extend the lifetime of earlier entries.
        forget_temporary_terms();
        TERMS.with_borrow_mut(|terms| {
            let _ = terms.take_if(|g| g.owner != owner || g.destination != destination);
            let g = terms.get_or_insert_with(|| Glossary { owner, destination, entries: BTreeMap::new() });
            g.entries.insert(source, term);
        });
        self.term_editor = None;
        self.input.update(cx, |input, cx| input.focus(window, cx));
        self.show_notice("仅此助手与模型，30 分钟有效", cx);
    }

    pub(super) fn terms_form(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let editor = self.term_editor.as_ref()?;
        let route = self.route.as_ref().ok()?;
        let entries = self.temporary_terms(&route.destination_id());
        let p = self.palette;
        Some(
            div()
                .flex()
                .flex_col()
                .px(px(14.0))
                .gap(px(4.0))
                .text_size(px(12.0))
                .child(
                    div()
                        .text_color(p.muted)
                        .child(format!("{} · 仅发送本段命中项 · 30 分钟", route.model)),
                )
                .children((!entries.is_empty()).then(|| {
                    div().id("terms").max_h(px(72.0)).overflow_y_scroll().children(
                        entries
                            .into_iter()
                            .map(|(word, translation)| div().child(format!("{word} → {translation}"))),
                    )
                }))
                .child(
                    div()
                        .flex()
                        .gap(px(6.0))
                        .items_center()
                        .child(div().flex_1().min_w(px(0.0)).child(Input::new(&editor.source)))
                        .child(div().flex_1().min_w(px(0.0)).child(Input::new(&editor.translation)))
                        .child(
                            media_button("set-term", "记住", p)
                                .on_click(cx.listener(|this, _, window, cx| this.store_term(window, cx))),
                        )
                        .child(
                            media_button("clear-terms", "清空临时词", p).on_click(cx.listener(|this, _, _, cx| {
                                TERMS.set(None);
                                this.term_editor = None;
                                this.show_notice("已清空临时词", cx);
                            })),
                        ),
                ),
        )
    }
}
