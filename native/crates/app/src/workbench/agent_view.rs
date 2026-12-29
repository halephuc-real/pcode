use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use gpui::{AnyElement, Context, Div, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, ScrollHandle, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px};
use super::Workbench;
use super::input_box_view::{InputId, InputLook, InputView};
use super::layout::Part;
use super::markdown_view::MarkdownStyle;
use super::panel::PanelView;
use super::part_view::CachedPart;
use crate::agent::{AgentState, ChatMessage, MODELS, Role, StreamEvent, env_key_name, stream_chat, transcribe_voice};
use crate::commands::Outcome;
use crate::input_box::InputBox;
use crate::markdown::{MarkdownString, parse};
pub(super) const AGENT_VIEW_ID: &str = "workbench.panel.agent";
pub(super) const AGENT_VIEW: &str = "workbench.view.agent";
pub(super) struct AgentViewState {
    pub(super) model: AgentState,
    pub(super) prompt: InputBox,
    pub(super) prompt_view: InputView,
    pub(super) prompt_focus: FocusHandle,
    pub(super) scroll: ScrollHandle,
    pub(super) model_menu_open: bool,
}
impl AgentViewState {
    pub(super) fn new(cx: &mut Context<Workbench>) -> Self {
        Self {
            model: AgentState::default(),
            prompt: InputBox::new(String::new()),
            prompt_view: InputView::default(),
            prompt_focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            model_menu_open: false,
        }
    }
}
impl Workbench {
    pub(super) fn register_agent_panel_view(&mut self) {
        self.register_panel_view(PanelView {
            id: AGENT_VIEW_ID,
            view_id: AGENT_VIEW,
            title: "Agent",
            open: |workbench, window, cx| workbench.open_agent_view(true, window, cx),
            render: |workbench, window, cx| workbench.agent_panel_body(window, cx).into_any_element(),
            actions: |workbench, _, cx| workbench.agent_title_actions(cx).into_any_element(),
            visible: |_| true,
            badge: |_| None,
        });
    }
    pub(super) fn register_agent_commands(&mut self) {
        self.commands.register("workbench.action.agent.toggle", |workbench, _, window, cx| {
            match workbench.panel_view_visible(AGENT_VIEW_ID) {
                true => workbench.close_panel_view(AGENT_VIEW_ID, cx),
                false => workbench.open_agent_view(true, window, cx),
            }
            Outcome::done()
        });
        self.commands.register("workbench.action.agent.newChat", |workbench, _, _, cx| {
            workbench.agent.model.clear();
            workbench.notify_agent_view(cx);
            Outcome::done()
        });
    }
    fn open_agent_view(&mut self, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.open_panel_view(AGENT_VIEW_ID, cx);
        if focus {
            let handle = self.agent.prompt_focus.clone();
            window.focus(&handle, cx);
        }
    }
    fn notify_agent_view(&self, cx: &mut Context<Self>) {
        self.notify_parts(&[CachedPart::Grid(Part::AuxiliaryBar)], cx);
    }
    fn agent_title_actions(&self, cx: &mut Context<Self>) -> Div {
        let fg = self.foreground_or("icon.foreground");
        div()
            .flex()
            .items_center()
            .child(
                div()
                    .id("agent-new-chat")
                    .cursor_pointer()
                    .p(px(4.))
                    .rounded(px(4.))
                    .hover(|s| s.bg(self.color("toolbar.hoverBackground")))
                    .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                        workbench.agent.model.clear();
                        workbench.notify_agent_view(cx);
                    }))
                    .child(self.icon("add", 16., 16., fg)),
            )
    }
    fn agent_api_key(&self, provider: crate::agent::Provider) -> String {
        if let Some(key) = self.setting("agent.apiKey").as_str() {
            if !key.trim().is_empty() {
                return key.to_owned();
            }
        }
        std::env::var(env_key_name(provider)).unwrap_or_default()
    }
    fn submit_agent_prompt(&mut self, cx: &mut Context<Self>) {
        if self.agent.model.streaming {
            return;
        }
        let text = self.agent.prompt.value.trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.agent.prompt.set_value(String::new());
        self.agent.model.status = None;
        self.agent.model.messages.push(ChatMessage { role: Role::User, text });
        self.agent.model.messages.push(ChatMessage { role: Role::Assistant, text: String::new() });
        let model = self.agent.model.model();
        let effort = self.agent.model.effort;
        let messages = self.agent.model.messages[..self.agent.model.messages.len() - 1].to_vec();
        let api_key = self.agent_api_key(model.provider);
        let cancel = Arc::new(AtomicBool::new(false));
        self.agent.model.cancel = Some(cancel.clone());
        self.agent.model.streaming = true;
        self.notify_agent_view(cx);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || stream_chat(model, effort, messages, api_key, cancel, tx));
        cx.spawn(async move |workbench, cx| {
            loop {
                let mut closed = false;
                let mut changed = false;
                while let Ok(ev) = rx.try_recv() {
                    changed = true;
                    let _ = workbench.update(cx, |workbench, cx| match ev {
                        StreamEvent::Delta(delta) => {
                            if let Some(last) = workbench.agent.model.messages.last_mut() {
                                if last.role == Role::Assistant {
                                    last.text.push_str(&delta);
                                }
                            }
                        }
                        StreamEvent::Usage(tokens) => {
                            workbench.agent.model.reported_tokens = tokens;
                        }
                        StreamEvent::Error(err) => {
                            workbench.agent.model.status = Some(err);
                        }
                        StreamEvent::Done => {
                            workbench.agent.model.streaming = false;
                            workbench.agent.model.cancel = None;
                            closed = true;
                        }
                    });
                }
                if changed {
                    let _ = workbench.update(cx, |workbench, cx| workbench.notify_agent_view(cx));
                }
                if closed {
                    break;
                }
                cx.background_executor().timer(std::time::Duration::from_millis(16)).await;
            }
        })
        .detach();
    }
    fn toggle_agent_voice(&mut self, cx: &mut Context<Self>) {
        if self.agent.model.listening {
            return;
        }
        self.agent.model.listening = true;
        self.agent.model.status = Some("Listening...".into());
        self.notify_agent_view(cx);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(transcribe_voice());
        });
        cx.spawn(async move |workbench, cx| {
            loop {
                if let Ok(result) = rx.try_recv() {
                    let _ = workbench.update(cx, |workbench, cx| {
                        workbench.agent.model.listening = false;
                        match result {
                            Ok(text) if !text.is_empty() => {
                                if !workbench.agent.prompt.value.is_empty() && !workbench.agent.prompt.value.ends_with(' ') {
                                    workbench.agent.prompt.insert(None, " ");
                                }
                                workbench.agent.prompt.insert(None, &text);
                                workbench.agent.model.status = None;
                            }
                            Ok(_) => {
                                workbench.agent.model.status = Some("No speech detected".into());
                            }
                            Err(err) => {
                                workbench.agent.model.status = Some(err);
                            }
                        }
                        workbench.notify_agent_view(cx);
                    });
                    break;
                }
                cx.background_executor().timer(std::time::Duration::from_millis(50)).await;
            }
        })
        .detach();
    }
    pub(super) fn agent_panel_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let fg = self.foreground_or("foreground");
        let muted = self.foreground_or("descriptionForeground");
        let border = self.color("panel.border");
        let input_bg = self.color("input.background");
        let input_fg = self.foreground_or("input.foreground");
        let badge_bg = self.color("badge.background");
        let badge_fg = self.foreground_or("badge.foreground");
        let model = self.agent.model.model();
        let draft = self.agent.prompt.value.clone();
        let context_label = self.agent.model.context_label(&draft);
        let context_ratio = self.agent.model.context_ratio(&draft);
        let header = div()
            .px(px(10.))
            .py(px(6.))
            .border_b_1()
            .border_color(border)
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                div()
                                    .id("agent-model-select")
                                    .cursor_pointer()
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(px(4.))
                                    .bg(input_bg)
                                    .border_1()
                                    .border_color(border)
                                    .text_size(px(11.))
                                    .text_color(fg)
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                                        workbench.agent.model_menu_open = !workbench.agent.model_menu_open;
                                        workbench.notify_agent_view(cx);
                                    }))
                                    .child(model.label)
                                    .child(self.icon("chevron-down", 12., 12., muted)),
                            )
                            .when(model.supports_effort, |row| {
                                row.child(
                                    div()
                                        .id("agent-effort-select")
                                        .cursor_pointer()
                                        .px(px(6.))
                                        .py(px(2.))
                                        .rounded(px(4.))
                                        .bg(input_bg)
                                        .border_1()
                                        .border_color(border)
                                        .text_size(px(11.))
                                        .text_color(muted)
                                        .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                                            workbench.agent.model.cycle_effort();
                                            workbench.notify_agent_view(cx);
                                        }))
                                        .child(format!("Effort: {}", self.agent.model.effort.label())),
                                )
                            }),
                    )
                    .child(div().text_size(px(11.)).text_color(muted).child(context_label)),
            )
            .child(
                div()
                    .w_full()
                    .h(px(2.))
                    .rounded(px(1.))
                    .bg(border)
                    .child(div().h_full().rounded(px(1.)).bg(badge_bg).w(gpui::relative(context_ratio))),
            );
        let model_dropdown = self.agent.model_menu_open.then(|| {
            let mut list = div()
                .mx(px(10.))
                .mt(px(4.))
                .p(px(4.))
                .rounded(px(4.))
                .bg(input_bg)
                .border_1()
                .border_color(border)
                .flex()
                .flex_col()
                .gap(px(2.));
            for (index, item) in MODELS.iter().enumerate() {
                let selected = index == self.agent.model.model_index;
                list = list.child(
                    div()
                        .id(("agent-model-opt", index))
                        .cursor_pointer()
                        .px(px(6.))
                        .py(px(4.))
                        .rounded(px(3.))
                        .when(selected, |el| el.bg(badge_bg).text_color(badge_fg))
                        .when(!selected, |el| el.text_color(fg).hover(|s| s.bg(self.color("list.hoverBackground"))))
                        .text_size(px(12.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .on_mouse_down(MouseButton::Left, cx.listener(move |workbench, _, _, cx| {
                            workbench.agent.model.set_model(index);
                            workbench.agent.model_menu_open = false;
                            workbench.notify_agent_view(cx);
                        }))
                        .child(item.label)
                        .child(div().text_size(px(10.)).text_color(if selected { badge_fg } else { muted }).child(if item.supports_effort { "effort" } else { "" })),
                );
            }
            list
        });
        let md_style = MarkdownStyle {
            font_size: 13.,
            line_height: 19.,
            foreground: fg,
            link_foreground: self.color("textLink.foreground"),
            action_handler: None,
            code_foreground: Some(self.color("textPreformat.foreground")),
            code_background: Some(self.color("textCodeBlock.background")),
            selectable: true,
            code_font: None,
        };
        let mut message_col = div().id("agent-messages").p(px(10.)).flex().flex_col().gap(px(10.));
        if self.agent.model.messages.is_empty() {
            message_col = message_col.child(div().text_size(px(12.)).text_color(muted).child("Ask anything..."));
        } else {
            for (index, msg) in self.agent.model.messages.iter().enumerate() {
                let item: AnyElement = match msg.role {
                    Role::User => div()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(6.))
                        .bg(input_bg)
                        .border_1()
                        .border_color(border)
                        .text_size(px(13.))
                        .text_color(input_fg)
                        .child(msg.text.clone())
                        .into_any_element(),
                    Role::Assistant => {
                        let text = if msg.text.is_empty() && self.agent.model.streaming { "..." } else { &msg.text };
                        let blocks = parse(&MarkdownString { value: text.to_owned(), ..Default::default() });
                        self.markdown_blocks(&format!("agent-msg-{index}"), &blocks, md_style, "", cx).into_any_element()
                    }
                };
                message_col = message_col.child(item);
            }
        }
        let messages = self.scrollable("agent-messages", Some(&self.agent.scroll), message_col, cx).flex_1().min_h_0();
        let focused = self.agent.prompt_focus.is_focused(window);
        let streaming = self.agent.model.streaming;
        let listening = self.agent.model.listening;
        let status = self.agent.model.status.as_ref().map(|text| {
            div().px(px(10.)).py(px(3.)).text_size(px(11.)).text_color(muted).child(text.clone())
        });
        let composer = div()
            .m(px(10.))
            .p(px(8.))
            .rounded(px(6.))
            .bg(input_bg)
            .border_1()
            .border_color(if focused { self.color("focusBorder") } else { border })
            .flex()
            .flex_col()
            .gap(px(6.))
            .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, window, cx| {
                let handle = workbench.agent.prompt_focus.clone();
                window.focus(&handle, cx);
                workbench.blink_caret(InputId::AgentPrompt, window, cx);
            }))
            .on_key_down(cx.listener(|workbench, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "enter" && !event.keystroke.modifiers.shift && !event.keystroke.modifiers.control && !event.keystroke.modifiers.alt && !event.keystroke.modifiers.platform {
                    cx.stop_propagation();
                    workbench.submit_agent_prompt(cx);
                }
            }))
            .child(div().min_h(px(38.)).max_h(px(120.)).child(self.input_text(InputId::AgentPrompt, InputLook { password: false, placeholder: Some("Ask anything..."), focused }, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("agent-mic")
                            .cursor_pointer()
                            .p(px(4.))
                            .rounded(px(4.))
                            .when(listening, |el| el.bg(badge_bg))
                            .when(!listening, |el| el.hover(|s| s.bg(self.color("toolbar.hoverBackground"))))
                            .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                                workbench.toggle_agent_voice(cx);
                            }))
                            .child(self.icon("mic", 16., 16., if listening { badge_fg } else { fg })),
                    )
                    .child(if streaming {
                        div()
                            .id("agent-stop")
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(4.))
                            .bg(self.color("errorForeground"))
                            .text_size(px(11.))
                            .text_color(badge_fg)
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                                workbench.agent.model.stop();
                                workbench.notify_agent_view(cx);
                            }))
                            .child(self.icon("debug-stop", 12., 12., badge_fg))
                            .child("Stop")
                            .into_any_element()
                    } else {
                        div()
                            .id("agent-send")
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(4.))
                            .bg(badge_bg)
                            .text_size(px(11.))
                            .text_color(badge_fg)
                            .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                                workbench.submit_agent_prompt(cx);
                            }))
                            .child("Send")
                            .into_any_element()
                    }),
            );
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .children(model_dropdown)
            .child(messages)
            .children(status)
            .child(composer)
    }
}
