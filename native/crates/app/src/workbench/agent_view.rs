use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use gpui::{AnyElement, Context, Div, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, ScrollHandle, Styled, Window, div, prelude::FluentBuilder, px};
use super::Workbench;
use super::input_box_view::{InputId, InputLook, InputView};
use super::layout::Part;
use super::markdown_view::MarkdownStyle;
use super::panel::PanelView;
use super::part_view::CachedPart;
use crate::agent::memory::{HARD_COMPACT_RATIO, SOFT_COMPACT_RATIO};
use crate::agent::{AgentState, ApprovalMode, ChatMessage, MAX_AGENT_STEPS, MODELS, Role, StreamEvent, ToolCall, env_key_name, execute_tool, is_mutating_tool, prepare_approval, stream_chat, transcribe_voice};
use crate::commands::Outcome;
use crate::input_box::InputBox;
use crate::markdown::{MarkdownString, parse};
use crate::markers::{ERROR, ReadOptions, WARNING};
pub(super) const AGENT_VIEW_ID: &str = "workbench.panel.agent";
pub(super) const AGENT_VIEW: &str = "workbench.view.agent";
pub(super) struct AgentViewState {
    pub(super) model: AgentState,
    pub(super) prompt: InputBox,
    pub(super) prompt_view: InputView,
    pub(super) prompt_focus: FocusHandle,
    pub(super) scroll: ScrollHandle,
    pub(super) model_menu_open: bool,
    pub(super) pinned_open: bool,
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
            pinned_open: false,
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
    fn agent_workspace_root(&self) -> PathBuf {
        self.folder
            .as_ref()
            .and_then(|f| f.workspace.folders.first())
            .map(|f| f.fs_path().to_path_buf())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
    }
    fn agent_diagnostics_snapshot(&self) -> String {
        let mut out = String::new();
        for marker in self.diagnostics.service.read(ReadOptions::default()).into_iter().take(50) {
            let sev = match marker.severity {
                ERROR => "ERROR",
                WARNING => "WARN",
                _ => "INFO",
            };
            out.push_str(&format!("[{sev}] {}:{}: {}\n", marker.resource, marker.start_line, marker.message));
        }
        out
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
        if self.agent.model.streaming || self.agent.model.pending_approval.is_some() {
            return;
        }
        let raw = self.agent.prompt.value.trim().to_owned();
        if raw.is_empty() {
            return;
        }
        let workspace = self.agent_workspace_root();
        self.agent.model.ensure_memory_loaded(&workspace);
        let text = self.agent.model.parse_prompt_mode(&raw);
        self.agent.prompt.set_value(String::new());
        self.agent.model.status = None;
        self.agent.model.step_count = 0;
        self.agent.model.memory.on_user_prompt(&text, &mut self.agent.model.messages, &workspace);
        self.agent.model.messages.push(ChatMessage::user(text));
        self.start_agent_turn(cx);
    }
    fn start_agent_turn(&mut self, cx: &mut Context<Self>) {
        if self.agent.model.streaming {
            return;
        }
        if self.agent.model.step_count >= MAX_AGENT_STEPS {
            self.agent.model.status = Some("Reached step limit".into());
            self.notify_agent_view(cx);
            return;
        }
        self.agent.model.step_count += 1;
        let workspace = self.agent_workspace_root();
        self.agent.model.ensure_memory_loaded(&workspace);
        let ratio = self.agent.model.context_ratio("");
        self.agent.model.memory.maybe_compact(ratio, &mut self.agent.model.messages, &workspace);
        let plan_mode = self.agent.model.plan_mode;
        let system_prompt = self.agent.model.memory.build_system_prompt(&workspace, plan_mode);
        let messages = self.agent.model.messages.clone();
        self.agent.model.messages.push(ChatMessage::assistant(String::new()));
        let model = self.agent.model.model();
        let effort = self.agent.model.effort;
        let api_key = self.agent_api_key(model.provider);
        let cancel = Arc::new(AtomicBool::new(false));
        self.agent.model.cancel = Some(cancel.clone());
        self.agent.model.streaming = true;
        self.notify_agent_view(cx);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || stream_chat(model, effort, system_prompt, messages, plan_mode, api_key, cancel, tx));
        cx.spawn(async move |workbench, cx| {
            let mut got_tools = false;
            loop {
                let mut closed = false;
                let mut changed = false;
                while let Ok(ev) = rx.try_recv() {
                    changed = true;
                    let _ = workbench.update(cx, |workbench, _| match ev {
                        StreamEvent::Delta(delta) => {
                            if let Some(last) = workbench.agent.model.messages.last_mut() {
                                if last.role == Role::Assistant {
                                    last.text.push_str(&delta);
                                }
                            }
                        }
                        StreamEvent::ToolCalls(calls) => {
                            if let Some(last) = workbench.agent.model.messages.last_mut() {
                                if last.role == Role::Assistant {
                                    last.tool_calls = calls.clone();
                                }
                            }
                            for call in calls {
                                workbench.agent.model.pending_queue.push_back(call);
                            }
                            got_tools = true;
                        }
                        StreamEvent::Usage(tokens) => {
                            workbench.agent.model.reported_tokens = tokens;
                        }
                        StreamEvent::Error(err) => {
                            workbench.agent.model.status = Some(err);
                            workbench.agent.model.memory.record_blocker(workbench.agent.model.status.as_deref().unwrap_or(""));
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
                    if got_tools {
                        let _ = workbench.update(cx, |workbench, cx| workbench.process_next_agent_tool(cx));
                    }
                    break;
                }
                cx.background_executor().timer(std::time::Duration::from_millis(16)).await;
            }
        })
        .detach();
    }
    fn process_next_agent_tool(&mut self, cx: &mut Context<Self>) {
        if self.agent.model.streaming || self.agent.model.pending_approval.is_some() {
            return;
        }
        let Some(call) = self.agent.model.pending_queue.pop_front() else {
            self.start_agent_turn(cx);
            return;
        };
        let workspace = self.agent_workspace_root();
        let needs_ask = is_mutating_tool(&call.name) && self.agent.model.approval_mode == ApprovalMode::Ask && !self.agent.model.plan_mode;
        if needs_ask {
            self.agent.model.pending_approval = Some(prepare_approval(&call, &workspace));
            self.notify_agent_view(cx);
            return;
        }
        self.run_agent_tool(call, cx);
    }
    fn resolve_agent_approval(&mut self, allow: bool, cx: &mut Context<Self>) {
        let Some(pending) = self.agent.model.pending_approval.take() else { return };
        if allow {
            self.run_agent_tool(pending.call, cx);
        } else {
            self.agent.model.messages.push(ChatMessage::tool_result(pending.call.id, pending.call.name, "Denied by user.".into(), None));
            self.notify_agent_view(cx);
            self.process_next_agent_tool(cx);
        }
    }
    fn run_agent_tool(&mut self, call: ToolCall, cx: &mut Context<Self>) {
        let workspace = self.agent_workspace_root();
        let diagnostics = self.agent_diagnostics_snapshot();
        let plan_mode = self.agent.model.plan_mode;
        let cancel = Arc::new(AtomicBool::new(false));
        self.agent.model.cancel = Some(cancel.clone());
        self.agent.model.status = Some(format!("Running {}...", call.name));
        self.notify_agent_view(cx);
        let call_clone = call.clone();
        let ws_clone = workspace.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let outcome = execute_tool(&call_clone, &ws_clone, &diagnostics, plan_mode);
            let _ = tx.send(outcome);
        });
        cx.spawn(async move |workbench, cx| {
            loop {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(outcome) = rx.try_recv() {
                    let _ = workbench.update(cx, |workbench, cx| {
                        workbench.agent.model.cancel = None;
                        workbench.agent.model.status = None;
                        if let Some((path, role)) = outcome.touched_file {
                            workbench.agent.model.memory.record_file_touch(&path, &role);
                        }
                        if let Some((cmd, ok)) = outcome.ran_command {
                            workbench.agent.model.memory.record_command(&cmd, ok);
                        }
                        if !outcome.ok {
                            workbench.agent.model.memory.record_blocker(&outcome.output);
                        }
                        if let Some(snap) = outcome.snapshot {
                            workbench.agent.model.snapshots.push(snap);
                        }
                        workbench.agent.model.memory.persist(&workspace);
                        workbench.agent.model.messages.push(ChatMessage::tool_result(call.id, call.name, outcome.output, outcome.diff_preview));
                        workbench.notify_agent_view(cx);
                        workbench.process_next_agent_tool(cx);
                    });
                    break;
                }
                cx.background_executor().timer(std::time::Duration::from_millis(20)).await;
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
    fn render_diff_box(&self, diff: &str) -> Div {
        let fg = self.foreground_or("foreground");
        let add_fg = self.color("gitDecoration.addedResourceForeground");
        let del_fg = self.color("errorForeground");
        let bg = self.color("textCodeBlock.background");
        let mut box_div = div().p(px(6.)).rounded(px(4.)).bg(bg).font_family("Menlo").text_size(px(11.)).flex().flex_col();
        for line in diff.lines().take(50) {
            let color = if line.starts_with('+') && !line.starts_with("+++") {
                add_fg
            } else if line.starts_with('-') && !line.starts_with("---") {
                del_fg
            } else {
                fg
            };
            box_div = box_div.child(div().text_color(color).child(line.to_owned()));
        }
        box_div
    }
    pub(super) fn agent_panel_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let fg = self.foreground_or("foreground");
        let muted = self.foreground_or("descriptionForeground");
        let border = self.color("panel.border");
        let input_bg = self.color("input.background");
        let input_fg = self.foreground_or("input.foreground");
        let badge_bg = self.color("badge.background");
        let badge_fg = self.foreground_or("badge.foreground");
        let warn_fg = self.color("editorWarning.foreground");
        let err_fg = self.color("errorForeground");
        let model = self.agent.model.model();
        let draft = self.agent.prompt.value.clone();
        let context_label = self.agent.model.context_label(&draft);
        let context_ratio = self.agent.model.context_ratio(&draft);
        let bar_color = if context_ratio >= HARD_COMPACT_RATIO {
            err_fg
        } else if context_ratio >= SOFT_COMPACT_RATIO {
            warn_fg
        } else {
            badge_bg
        };
        let always_allow = self.agent.model.approval_mode == ApprovalMode::AlwaysAllow;
        let has_snapshots = !self.agent.model.snapshots.is_empty();
        let header = div()
            .px(px(10.))
            .py(px(6.))
            .border_b_1()
            .border_color(border)
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(4.))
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
                    .child(
                        div()
                            .id("agent-approval-mode")
                            .cursor_pointer()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(if always_allow { badge_bg } else { input_bg })
                            .border_1()
                            .border_color(border)
                            .text_size(px(11.))
                            .text_color(if always_allow { badge_fg } else { fg })
                            .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                                workbench.agent.model.toggle_approval_mode();
                                if workbench.agent.model.approval_mode == ApprovalMode::AlwaysAllow && workbench.agent.model.pending_approval.is_some() {
                                    workbench.resolve_agent_approval(true, cx);
                                } else {
                                    workbench.notify_agent_view(cx);
                                }
                            }))
                            .child(self.agent.model.approval_mode.label()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(4.))
                    .child(div().text_size(px(11.)).text_color(muted).child(context_label))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .when(has_snapshots, |row| {
                                row.child(
                                    div()
                                        .id("agent-undo")
                                        .cursor_pointer()
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(3.))
                                        .bg(input_bg)
                                        .border_1()
                                        .border_color(border)
                                        .text_size(px(10.))
                                        .text_color(fg)
                                        .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                                            let msg = workbench.agent.model.rollback_last();
                                            workbench.agent.model.status = Some(msg);
                                            workbench.notify_agent_view(cx);
                                        }))
                                        .child("Undo"),
                                )
                            })
                            .child(
                                div()
                                    .id("agent-pinned-toggle")
                                    .cursor_pointer()
                                    .px(px(5.))
                                    .py(px(1.))
                                    .rounded(px(3.))
                                    .bg(if self.agent.pinned_open { badge_bg } else { input_bg })
                                    .border_1()
                                    .border_color(border)
                                    .text_size(px(10.))
                                    .text_color(if self.agent.pinned_open { badge_fg } else { muted })
                                    .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                                        workbench.agent.pinned_open = !workbench.agent.pinned_open;
                                        workbench.notify_agent_view(cx);
                                    }))
                                    .child("Pinned"),
                            )
                            .child(
                                div()
                                    .id("agent-compact-now")
                                    .cursor_pointer()
                                    .px(px(5.))
                                    .py(px(1.))
                                    .rounded(px(3.))
                                    .bg(input_bg)
                                    .border_1()
                                    .border_color(border)
                                    .text_size(px(10.))
                                    .text_color(muted)
                                    .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                                        let ws = workbench.agent_workspace_root();
                                        let msg = workbench.agent.model.compact_now(&ws);
                                        workbench.agent.model.status = Some(msg);
                                        workbench.notify_agent_view(cx);
                                    }))
                                    .child("Compact"),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h(px(2.))
                    .rounded(px(1.))
                    .bg(border)
                    .child(div().h_full().rounded(px(1.)).bg(bar_color).w(gpui::relative(context_ratio))),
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
        let pinned_box = self.agent.pinned_open.then(|| {
            let pinned_text = format!(
                "{}\n{}\nCheckpoints: {}",
                self.agent.model.memory.pinned_markdown(),
                self.agent.model.memory.working_summary(),
                self.agent.model.memory.checkpoints.len()
            );
            div()
                .mx(px(10.))
                .mt(px(4.))
                .p(px(6.))
                .rounded(px(4.))
                .bg(input_bg)
                .border_1()
                .border_color(border)
                .text_size(px(11.))
                .text_color(muted)
                .child(pinned_text)
        });
        let topic_banner = self.agent.model.memory.topic_warning.as_ref().map(|warn| {
            div().mx(px(10.)).mt(px(4.)).px(px(8.)).py(px(4.)).rounded(px(4.)).border_1().border_color(warn_fg).text_size(px(11.)).text_color(warn_fg).child(warn.clone())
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
            message_col = message_col.child(div().text_size(px(12.)).text_color(muted).child("Agent ready. Type a task or /plan <task>."));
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
                        let blocks = parse(&MarkdownString { value: text, is_trusted: &serde_json::Value::Bool(false), support_theme_icons: false, support_html: false });
                        self.markdown_blocks(&format!("agent-msg-{index}"), &blocks, md_style, "", cx).into_any_element()
                    }
                    Role::Tool => {
                        let title = msg.tool_name.as_deref().unwrap_or("tool");
                        let preview: String = msg.text.chars().take(280).collect();
                        let mut card = div()
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(5.))
                            .bg(input_bg)
                            .border_1()
                            .border_color(border)
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(div().text_size(px(11.)).text_color(muted).child(format!("Tool: {title}")))
                            .child(div().text_size(px(11.)).text_color(fg).child(preview));
                        if let Some(diff) = &msg.diff_preview {
                            card = card.child(self.render_diff_box(diff));
                        }
                        card.into_any_element()
                    }
                };
                message_col = message_col.child(item);
            }
        }
        let messages = self.scrollable("agent-messages", Some(&self.agent.scroll), message_col, cx).flex_1().min_h_0();
        let approval_card = self.agent.model.pending_approval.as_ref().map(|pending| {
            let mut card = div()
                .mx(px(10.))
                .mb(px(4.))
                .p(px(8.))
                .rounded(px(6.))
                .bg(input_bg)
                .border_1()
                .border_color(warn_fg)
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div().text_size(px(12.)).text_color(fg).child(pending.summary.clone()));
            if let Some(diff) = &pending.diff_preview {
                card = card.child(self.render_diff_box(diff));
            }
            card.child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("agent-deny")
                            .cursor_pointer()
                            .px(px(10.))
                            .py(px(3.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(err_fg)
                            .text_size(px(11.))
                            .text_color(err_fg)
                            .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                                workbench.resolve_agent_approval(false, cx);
                            }))
                            .child("Deny"),
                    )
                    .child(
                        div()
                            .id("agent-allow")
                            .cursor_pointer()
                            .px(px(10.))
                            .py(px(3.))
                            .rounded(px(4.))
                            .bg(badge_bg)
                            .text_size(px(11.))
                            .text_color(badge_fg)
                            .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, _, cx| {
                                workbench.resolve_agent_approval(true, cx);
                            }))
                            .child("Allow"),
                    ),
            )
        });
        let focused = self.agent.prompt_focus.is_focused(window);
        let busy = self.agent.model.streaming || self.agent.model.cancel.is_some();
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
            .child(div().min_h(px(38.)).max_h(px(120.)).child(self.input_text(InputId::AgentPrompt, InputLook { password: false, placeholder: Some("Ask or /plan ...".to_owned()), focused }, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(div().text_size(px(10.)).text_color(muted).child(if self.agent.model.plan_mode { "Plan" } else { "Agent" }))
                    .child(
                        div()
                            .flex()
                            .items_center()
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
                            .child(if busy {
                                div()
                                    .id("agent-stop")
                                    .cursor_pointer()
                                    .px(px(8.))
                                    .py(px(3.))
                                    .rounded(px(4.))
                                    .bg(err_fg)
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
                    ),
            );
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .children(model_dropdown)
            .children(pinned_box)
            .children(topic_banner)
            .child(messages)
            .children(approval_card)
            .children(status)
            .child(composer)
    }
}
