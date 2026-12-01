//! Presentation and direct PTY input only. The supervisor owns each session;
//! dropping or hiding this view never stops its process.

use std::ops::Range;
use std::path::PathBuf;

use gpui_kit::base::Selectable as _;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme, Sizable, Theme, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use tervy_core::agent;
use tervy_core::config::Settings;
use tervy_core::supervisor::{Command, LaunchId, SessionId, SessionStatus, SupervisorHandle};
use tervy_term::keys::{self, Key, KeyEvent, KeyInput, MouseAction};
use tervy_term::search::{COUNT_CAP, Search};
use tervy_term::snapshot::{Palette, RenderSnapshot};
use tervy_term::{
    Dimensions, Event, Scroll, TermMode, TerminalEvents, TerminalHandle, TerminalSignal,
};

use crate::terminal_element::{CellMetrics, TerminalElement, color as terminal_color};

gpui_kit::actions!(tervy_terminal, [SendTab, SendBacktab]);

/// Action bindings resolve before raw keys. Handle Tab at the focused terminal
/// itself so root focus traversal cannot consume it, while inputs keep traversal.
pub fn key_bindings() -> [KeyBinding; 2] {
    [
        KeyBinding::new("tab", SendTab, Some("Terminal")),
        KeyBinding::new("shift-tab", SendBacktab, Some("Terminal")),
    ]
}

/// Cmd-F find bar. The query lives in the input; `search` is rebuilt on edit.
pub struct FindBar {
    pub(crate) input: Entity<InputState>,
    regex: bool,
    pub search: Option<Search>,
    error: Option<String>,
    /// The query text the current `search` was built from.
    query: String,
    /// The query changed and the debounced rebuild has not run yet.
    dirty: bool,
    /// Debounce timer; replacing it cancels the previous one.
    pending: Option<Task<()>>,
    _subscription: Subscription,
}

pub struct RenderedTerminal {
    pub handle: TerminalHandle,
}

pub struct TerminalView {
    id: SessionId,
    launch: LaunchId,
    provider: Option<agent::Provider>,
    core: SupervisorHandle,
    visible: bool,
    pub font_size: f32,
    pub focus: FocusHandle,
    pub session: Option<RenderedTerminal>,
    pub size: Dimensions,
    pub palette: Palette,
    pub bounds: Bounds<Pixels>,
    pub metrics: CellMetrics,
    pub snapshot: Option<RenderSnapshot>,
    pub preedit: String,
    pub font_family: SharedString,
    pub probe: Option<crate::terminal_perf::TerminalProbe>,
    pub find: Option<FindBar>,
    preedit_selection: Range<usize>,
    warning: Option<String>,
    status: String,
    exited: bool,
    focused: bool,
    active: bool,
    bell: bool,
    clipboard_notice: bool,
    selecting: bool,
    scroll_remainder: f32,
    option_as_meta: bool,
    subscriptions: Vec<Subscription>,
    tasks: Vec<Task<()>>,
}

impl TerminalView {
    pub fn configure(&mut self, settings: &Settings, cx: &mut Context<Self>) {
        self.font_size = settings.font_size;
        self.font_family = std::env::var("TERVY_FONT_FAMILY")
            .unwrap_or_else(|_| settings.font_family.clone())
            .into();
        self.option_as_meta =
            settings.option_as_meta || std::env::var("TERVY_OPTION_AS_META").as_deref() == Ok("1");
        self.palette = crate::theme::terminal_palette(cx);
        if let Some(session) = &self.session {
            session.handle.invalidate();
        }
        cx.notify();
    }

    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        id: SessionId,
        core: SupervisorHandle,
        settings: &Settings,
    ) -> Self {
        let _phase = crate::perf::phase("terminal view init");
        let focus = cx.focus_handle();
        let mut view = Self {
            id,
            launch: LaunchId(0),
            provider: None,
            core,
            visible: false,
            font_size: settings.font_size,
            focus,
            session: None,
            size: Dimensions::default(),
            palette: crate::theme::terminal_palette(cx),
            bounds: Bounds::default(),
            metrics: CellMetrics::default(),
            snapshot: None,
            preedit: String::new(),
            probe: crate::terminal_perf::TerminalProbe::from_env(),
            find: None,
            font_family: std::env::var("TERVY_FONT_FAMILY")
                .unwrap_or_else(|_| settings.font_family.clone())
                .into(),
            preedit_selection: 0..0,
            warning: None,
            status: "Starting login shell…".into(),
            exited: false,
            focused: true,
            active: window.is_window_active(),
            bell: false,
            clipboard_notice: false,
            selecting: false,
            scroll_remainder: 0.,
            option_as_meta: settings.option_as_meta
                || std::env::var("TERVY_OPTION_AS_META").as_deref() == Ok("1"),
            subscriptions: Vec::new(),
            tasks: Vec::new(),
        };
        view.subscriptions
            .push(cx.observe_global::<Theme>(|view, cx| {
                let palette = crate::theme::terminal_palette(cx);
                if view.palette != palette {
                    view.palette = palette;
                    // No process restart or terminal reset: snapshots resolve
                    // existing cells through the new palette on the next paint.
                    if let Some(session) = &view.session {
                        session.handle.invalidate();
                    }
                    cx.notify();
                }
            }));
        view.subscriptions
            .push(cx.on_focus(&view.focus, window, |view, _, cx| {
                view.focused = true;
                view.send_focus(view.active && view.visible);
                cx.notify();
            }));
        view.subscriptions
            .push(cx.on_blur(&view.focus, window, |view, _, cx| {
                view.focused = false;
                view.send_focus(false);
                cx.notify();
            }));
        view.subscriptions
            .push(cx.observe_window_activation(window, |view, window, cx| {
                view.active = window.is_window_active();
                view.send_focus(view.active && view.focused && view.visible);
                cx.notify();
            }));
        view
    }

    pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        self.send_focus(visible && self.active);
        if visible {
            self.focus.focus(window, cx);
            if let Some(session) = &self.session {
                session.handle.invalidate();
            }
            cx.notify();
        }
    }

    pub fn attach(
        &mut self,
        handle: TerminalHandle,
        events: TerminalEvents,
        warning: Option<String>,
        spawn_started: Option<std::time::Instant>,
        cx: &mut Context<Self>,
    ) {
        self.tasks.clear();
        self.snapshot = None;
        self.preedit.clear();
        self.exited = false;
        self.warning = warning;
        self.status = "Login shell".into();
        if let Some(probe) = self.probe.as_mut()
            && let Some(started) = spawn_started
        {
            probe.record_spawn_started(started);
        }
        handle.resize(self.size);
        self.session = Some(RenderedTerminal { handle });
        self.listen(events, cx);
        if self.visible {
            cx.notify();
        }
    }

    pub fn set_status(&mut self, status: &SessionStatus, cx: &mut Context<Self>) {
        self.exited = matches!(
            status,
            SessionStatus::Stopped | SessionStatus::Exited { .. } | SessionStatus::Failed(_)
        );
        self.status = match status {
            SessionStatus::Stopped => "Stopped — Return to start".into(),
            SessionStatus::Starting => "Starting…".into(),
            SessionStatus::Running => "Running".into(),
            SessionStatus::Stopping => "Stopping…".into(),
            SessionStatus::Exited { code } => format!(
                "Exited with {} — Return to restart",
                code.map_or_else(|| "signal".into(), |code| code.to_string())
            ),
            SessionStatus::Failed(error) => {
                format!("{error} — Return to retry")
            }
        };
        if self.visible {
            cx.notify();
        }
    }

    pub fn set_agent(&mut self, info: Option<&agent::Info>, launch: LaunchId) {
        self.launch = launch;
        self.provider = info.map(|info| info.record.provider);
        if info.is_some_and(|info| {
            info.record.provider == agent::Provider::Codex
                && info.status != agent::Status::Attention
        }) {
            self.bell = false;
        }
    }
    pub fn set_agent_stub(&mut self, cx: &mut Context<Self>) {
        self.exited = true;
        self.status = format!(
            "{} conversation · Return to resume",
            self.provider.map_or("Agent", agent::Provider::label)
        );
        if self.visible {
            cx.notify();
        }
    }

    fn listen(&mut self, events: TerminalEvents, cx: &mut Context<Self>) {
        let launch = self.launch;
        self.tasks.push(cx.spawn(async move |view, cx| {
            while let Ok(query) = events.queries.recv().await {
                if view
                    .update(cx, |view, _| {
                        if view.launch != launch {
                            return;
                        }
                        if let Some(session) = &view.session {
                            session
                                .handle
                                .answer_query(&query, &view.palette, view.size);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
        self.tasks.push(cx.spawn(async move |view, cx| {
            while let Ok(signal) = events.signals.recv().await {
                let done = matches!(signal, TerminalSignal::Exit);
                if view
                    .update(cx, |view, cx| {
                        if view.launch != launch {
                            return;
                        }
                        if done
                            && view.provider == Some(agent::Provider::Codex)
                            && let Some(session) = &view.session
                            && let Some(session_id) =
                                exit_summary_id(&session.handle.snapshot(&view.palette))
                        {
                            view.core.send(Command::AgentExitSummary {
                                id: view.id,
                                launch,
                                session_id,
                            });
                        }
                        // Core owns lifecycle state, including session cleanup after
                        // leader exit. This stream only coalesces output redraws.
                        if view.visible {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
                if done {
                    break;
                }
            }
        }));
        self.tasks.push(cx.spawn(async move |view, cx| {
            while let Ok(event) = events.events.recv().await {
                if view
                    .update(cx, |view, cx| {
                        if view.launch != launch {
                            return;
                        }
                        if let Some(session) = &view.session
                            && session
                                .handle
                                .answer_query(&event, &view.palette, view.size)
                        {
                            return;
                        }
                        match event {
                            Event::Title(title) => {
                                if view.provider == Some(agent::Provider::Codex) {
                                    view.core.send(Command::AgentTitle {
                                        id: view.id,
                                        launch,
                                        title,
                                    });
                                    return;
                                }
                                view.status = title
                                    .chars()
                                    .filter(|c| !c.is_control())
                                    .take(200)
                                    .collect();
                                if view.visible {
                                    cx.notify();
                                }
                            }
                            Event::ResetTitle => {
                                view.status = "Login shell".into();
                                if view.visible {
                                    cx.notify();
                                }
                            }
                            Event::Bell => {
                                if !view.bell && view.provider == Some(agent::Provider::Codex) {
                                    view.core.send(Command::AgentBell {
                                        id: view.id,
                                        launch,
                                    });
                                }
                                view.bell = true;
                                if view.visible {
                                    cx.notify();
                                }
                            }
                            Event::ClipboardStore(_, text)
                                if view.visible && view.focused && view.active =>
                            {
                                // Clipboard is capped in EventProxy, and read requests
                                // are denied there. A visible notice accompanies writes.
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                                view.clipboard_notice = true;
                                if view.visible {
                                    cx.notify();
                                }
                            }
                            _ => {}
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn send_focus(&self, focused: bool) {
        if let Some(session) = &self.session {
            session
                .handle
                .write(keys::focus(focused, session.handle.mode()));
        }
    }

    fn tab(&mut self, _: &SendTab, window: &mut Window, cx: &mut Context<Self>) {
        self.send_tab(false, window, cx);
    }
    fn backtab(&mut self, _: &SendBacktab, window: &mut Window, cx: &mut Context<Self>) {
        self.send_tab(true, window, cx);
    }
    fn send_tab(&mut self, shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(session) = &self.session
            && self.preedit.is_empty()
        {
            let mode = session.handle.mode();
            let input = KeyInput {
                key: Key::Tab,
                modifiers: keys::Modifiers {
                    shift,
                    ..Default::default()
                },
                event: KeyEvent::Press,
                text: Some("\t".into()),
                shifted: None,
                base_layout: None,
            };
            let bytes = keys::encode(&input, mode, self.option_as_meta);
            if std::env::var_os("TERVY_TRACE_TAB").is_some() {
                eprintln!("tervy-tab action shift={shift} mode={mode:?} bytes={bytes:?}");
            }
            self.write_input(bytes);
            self.bell = false;
        }
        window.prevent_default();
        cx.stop_propagation();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        if stroke.modifiers.shift
            && !stroke.modifiers.platform
            && !stroke.modifiers.control
            && !stroke.modifiers.alt
            && matches!(stroke.key.as_str(), "pageup" | "pagedown")
        {
            if let Some(session) = &self.session {
                session
                    .handle
                    .term
                    .lock()
                    .scroll_display(if stroke.key == "pageup" {
                        Scroll::PageUp
                    } else {
                        Scroll::PageDown
                    });
                session.handle.invalidate();
            }
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if stroke.modifiers.platform {
            match stroke.key.as_str() {
                "a" => {
                    if let Some(session) = &self.session {
                        use tervy_term::GridDimensions as _;
                        let mut term = session.handle.term.lock();
                        let mut selection = tervy_term::Selection::new(
                            tervy_term::SelectionType::Simple,
                            tervy_term::Point::new(term.topmost_line(), tervy_term::Column(0)),
                            tervy_term::Side::Left,
                        );
                        selection.update(
                            tervy_term::Point::new(term.bottommost_line(), term.last_column()),
                            tervy_term::Side::Right,
                        );
                        selection.include_all();
                        term.selection = Some(selection);
                        drop(term);
                        session.handle.invalidate();
                    }
                }
                "home" | "end" => {
                    if let Some(session) = &self.session {
                        session
                            .handle
                            .term
                            .lock()
                            .scroll_display(if stroke.key == "home" {
                                Scroll::Top
                            } else {
                                Scroll::Bottom
                            });
                        session.handle.invalidate();
                    }
                }
                "c" => {
                    if let Some(session) = &self.session
                        && let Some(text) = session.handle.term.lock().selection_to_string()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
                "v" => {
                    if let Some(item) = cx.read_from_clipboard()
                        && let Some(text) = item.text()
                    {
                        self.paste_text(&text);
                    }
                }
                "f" => self.open_find(window, cx),
                "g" => self.find_step(stroke.modifiers.shift, cx),
                "k" => {
                    if let Some(session) = &self.session {
                        {
                            let mut term = session.handle.term.lock();
                            term.grid_mut().clear_history();
                            term.grid_mut().truncate();
                        }
                        session.handle.invalidate();
                    }
                }
                _ => return,
            }
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if self.exited && stroke.key == "enter" {
            self.core.send(Command::Restart(self.id));
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        let Some(session) = &self.session else { return };
        let mode = session.handle.mode();
        let Some(input) = convert_key(
            stroke,
            if event.is_held {
                KeyEvent::Repeat
            } else {
                KeyEvent::Press
            },
        ) else {
            return;
        };
        let native_text = matches!(input.key, Key::Character(_))
            && !input.modifiers.control
            && !(input.modifiers.alt && self.option_as_meta)
            && !mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
        // Let AppKit/GPUI interpret ordinary text, Option accents and IME.
        // Control/function/kitty keys are consumed here to avoid double sends.
        if native_text || !self.preedit.is_empty() {
            return;
        }
        self.write_input(keys::encode(&input, mode, self.option_as_meta));
        if input.key == Key::Enter {
            self.input_notice(true);
        }
        self.bell = false;
        window.prevent_default();
        cx.stop_propagation();
    }

    fn key_up(&mut self, event: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.platform || !self.preedit.is_empty() {
            return;
        }
        if let Some(session) = &self.session
            && let Some(input) = convert_key(&event.keystroke, KeyEvent::Release)
        {
            let bytes = keys::encode(&input, session.handle.mode(), self.option_as_meta);
            if !bytes.is_empty() {
                session.handle.write(bytes);
                window.prevent_default();
                cx.stop_propagation();
            }
        }
    }

    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find"));
            let subscription = cx.subscribe(&input, |view, _, event, cx| match event {
                InputEvent::Change => view.schedule_query(cx),
                // Enter: older match (up); Shift-Enter: newer (down).
                InputEvent::PressEnter { shift, .. } => {
                    // A query still waiting on the debounce runs now; its
                    // own jump lands on the nearest match.
                    if !view.flush_query(cx) {
                        view.find_step(*shift, cx);
                    }
                }
                InputEvent::Blur | InputEvent::Focus => {}
            });
            self.find = Some(FindBar {
                input,
                regex: false,
                search: None,
                error: None,
                query: String::new(),
                dirty: false,
                pending: None,
                _subscription: subscription,
            });
        }
        if let Some(find) = &self.find {
            find.input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        }
        cx.notify();
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        if let Some(session) = &self.session {
            session.handle.invalidate();
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// A search scans all scrollback under the Term lock, so typing is
    /// debounced instead of rescanning on every keystroke.
    fn schedule_query(&mut self, cx: &mut Context<Self>) {
        // The input also reports Change on Enter; only real edits count.
        if self
            .find
            .as_ref()
            .is_none_or(|find| find.input.read(cx).value().as_ref() == find.query)
        {
            return;
        }
        let task = cx.spawn(async move |view, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(120))
                .await;
            let _ = view.update(cx, |view, cx| {
                view.flush_query(cx);
            });
        });
        if let Some(find) = self.find.as_mut() {
            find.dirty = true;
            find.pending = Some(task);
        }
    }

    fn flush_query(&mut self, cx: &mut Context<Self>) -> bool {
        let dirty = self
            .find
            .as_mut()
            .is_some_and(|find| std::mem::take(&mut find.dirty));
        if dirty {
            self.update_query(cx);
        }
        dirty
    }

    fn update_query(&mut self, cx: &mut Context<Self>) {
        let Some(find) = self.find.as_mut() else {
            return;
        };
        find.dirty = false;
        let query = find.input.read(cx).value().to_string();
        find.query = query.clone();
        find.error = None;
        find.search = match Search::new(&query, find.regex) {
            Ok(search) => Some(search),
            Err(error) => {
                if !query.is_empty() {
                    find.error = Some(error);
                }
                None
            }
        };
        // Jump to the nearest match at or above the bottom of the view.
        self.find_step(false, cx);
    }

    /// `forward`: toward newer output (down).
    fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(session) = &self.session
            && let Some(search) = self.find.as_mut().and_then(|find| find.search.as_mut())
        {
            let mut term = session.handle.term.lock();
            if search.step(&mut term, forward).is_none() {
                search.recount(&term);
            }
            drop(term);
            session.handle.invalidate();
        }
        cx.notify();
    }

    fn toggle_regex(&mut self, cx: &mut Context<Self>) {
        if let Some(find) = self.find.as_mut() {
            find.regex = !find.regex;
        }
        self.update_query(cx);
    }

    fn render_find(&self, cx: &mut Context<Self>) -> Option<Div> {
        let find = self.find.as_ref()?;
        let theme = cx.theme();
        let status = if let Some(error) = &find.error {
            error.clone()
        } else if let Some(search) = &find.search {
            let total = if search.count >= COUNT_CAP {
                format!("{COUNT_CAP}+")
            } else {
                search.count.to_string()
            };
            match (search.count, search.index) {
                (0, _) => "No matches".into(),
                (_, Some(index)) => format!("{} of {total}", index + 1),
                (_, None) => total,
            }
        } else {
            String::new()
        };
        Some(
            h_flex()
                .absolute()
                .top(px(8.))
                .right(px(16.))
                .w(px(380.))
                .gap_1()
                .p_1()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .shadow_md()
                // The bar overlaps the terminal; clicks must not fall through
                // to it (focus theft, selections, mouse reports).
                .occlude()
                .capture_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                    let stroke = &event.keystroke;
                    if stroke.key == "escape" {
                        view.close_find(window, cx);
                    } else if stroke.modifiers.platform && stroke.key == "g" {
                        if !view.flush_query(cx) {
                            view.find_step(stroke.modifiers.shift, cx);
                        }
                    } else if stroke.modifiers.platform && stroke.key == "f" {
                        view.open_find(window, cx);
                    } else {
                        return;
                    }
                    window.prevent_default();
                    cx.stop_propagation();
                }))
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(&find.input)
                            .small()
                            .aria_label("Find in terminal"),
                    ),
                )
                .child(
                    div()
                        .text_xs()
                        .min_w(px(64.))
                        .text_color(if find.error.is_some() {
                            theme.danger
                        } else {
                            theme.muted_foreground
                        })
                        .child(status),
                )
                .child(
                    Button::new("find-regex")
                        .label(".*")
                        .xsmall()
                        .ghost()
                        .selected(find.regex)
                        .tooltip("Regular expression")
                        .on_click(cx.listener(|view, _, _, cx| view.toggle_regex(cx))),
                )
                .child(
                    Button::new("find-previous")
                        .label("↑")
                        .xsmall()
                        .ghost()
                        .tooltip("Older match (Enter)")
                        .on_click(cx.listener(|view, _, _, cx| view.find_step(false, cx))),
                )
                .child(
                    Button::new("find-next")
                        .label("↓")
                        .xsmall()
                        .ghost()
                        .tooltip("Newer match (Shift-Enter)")
                        .on_click(cx.listener(|view, _, _, cx| view.find_step(true, cx))),
                )
                .child(
                    Button::new("find-close")
                        .label("×")
                        .xsmall()
                        .ghost()
                        .tooltip("Close (Esc)")
                        .on_click(cx.listener(|view, _, window, cx| view.close_find(window, cx))),
                ),
        )
    }

    fn input_notice(&self, enter: bool) {
        if self.provider == Some(agent::Provider::Codex) {
            self.core.send(Command::AgentInput {
                id: self.id,
                launch: self.launch,
                enter,
            });
        }
    }
    fn write_input(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.clipboard_notice = false;
        self.bell = false;
        self.input_notice(false);
        if let Some(session) = &self.session {
            {
                let mut term = session.handle.term.lock();
                term.selection = None;
                term.scroll_display(Scroll::Bottom);
            }
            session.handle.write(bytes);
            if let Some(probe) = self.probe.as_mut() {
                probe.record_write();
            }
            session.handle.invalidate();
        }
    }

    /// Insert text at the prompt without pressing Return. Multi-line text
    /// needs bracketed paste: without it every newline would run a line.
    pub(crate) fn insert_text(&mut self, text: &str) -> Result<(), &'static str> {
        let Some(session) = &self.session else {
            return Err("Start this session before inserting a template");
        };
        if self.exited {
            return Err("Start this session before inserting a template");
        }
        if text.contains(['\n', '\r']) && !session.handle.mode().contains(TermMode::BRACKETED_PASTE)
        {
            return Err(
                "This program would run each line of a multi-line template; insert it into an agent or a shell prompt instead",
            );
        }
        self.paste_text(text);
        Ok(())
    }

    fn paste_text(&mut self, text: &str) {
        if let Some(session) = &self.session {
            self.write_input(keys::paste(text, session.handle.mode()));
        }
    }

    fn drop_paths(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.is_none() {
            return;
        }
        if let Some(text) = dropped_paths_text(paths.paths()) {
            self.focus.focus(window, cx);
            self.paste_text(&text);
            cx.stop_propagation();
        }
    }

    fn cell(&self, position: Point<Pixels>) -> (usize, usize) {
        let col = ((position.x - self.bounds.origin.x) / self.metrics.width)
            .floor()
            .max(0.) as usize;
        let row = ((position.y - self.bounds.origin.y) / self.metrics.height)
            .floor()
            .max(0.) as usize;
        (
            col.min(self.size.columns as usize - 1),
            row.min(self.size.rows as usize - 1),
        )
    }

    fn mouse_report(
        &self,
        action: MouseAction,
        position: Point<Pixels>,
        modifiers: Modifiers,
    ) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        if modifiers.shift {
            return false;
        }
        let (col, row) = self.cell(position);
        let mode = session.handle.mode();
        if !mode.intersects(TermMode::MOUSE_MODE) {
            return false;
        }
        session.handle.write(keys::mouse(
            action,
            col,
            row,
            key_modifiers(modifiers),
            mode,
        ));
        true
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        self.bell = false;
        if event.modifiers.platform && event.button == MouseButton::Left {
            let (col, row) = self.cell(event.position);
            if let Some(snapshot) = &self.snapshot
                && let Some(link) = snapshot.hyperlinks.iter().find(|link| {
                    link.row == row && col >= link.column && col < link.column + link.cells
                })
                && (link.uri.starts_with("https://")
                    || link.uri.starts_with("http://")
                    || link.uri.starts_with("file://"))
            {
                cx.open_url(&link.uri);
            }
            return;
        }
        if self.mouse_report(
            MouseAction::Press(mouse_button(event.button)),
            event.position,
            event.modifiers,
        ) {
            return;
        }
        if event.button != MouseButton::Left {
            return;
        }
        let (col, row) = self.cell(event.position);
        if let Some(session) = &self.session {
            let mut term = session.handle.term.lock();
            let point = tervy_term::Point::new(
                tervy_term::Line(
                    row as i32 - self.snapshot.as_ref().map_or(0, |s| s.display_offset) as i32,
                ),
                tervy_term::Column(col),
            );
            let kind = match event.click_count {
                2 => tervy_term::SelectionType::Semantic,
                3.. => tervy_term::SelectionType::Lines,
                _ => tervy_term::SelectionType::Simple,
            };
            let mut selection = tervy_term::Selection::new(kind, point, tervy_term::Side::Left);
            if event.click_count >= 2 {
                selection.include_all();
            }
            term.selection = Some(selection);
            drop(term);
            session.handle.invalidate();
            self.selecting = true;
        }
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, _: &mut Context<Self>) {
        if self.mouse_report(
            MouseAction::Motion(event.pressed_button.map(mouse_button)),
            event.position,
            event.modifiers,
        ) {
            return;
        }
        if self.selecting && event.dragging() {
            let (col, row) = self.cell(event.position);
            if let Some(session) = &self.session {
                let mut term = session.handle.term.lock();
                let offset = term.grid().display_offset();
                if let Some(selection) = term.selection.as_mut() {
                    selection.update(
                        tervy_term::Point::new(
                            tervy_term::Line(row as i32 - offset as i32),
                            tervy_term::Column(col),
                        ),
                        tervy_term::Side::Right,
                    );
                }
                drop(term);
                session.handle.invalidate();
            }
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.mouse_report(
            MouseAction::Release(mouse_button(event.button)),
            event.position,
            event.modifiers,
        );
        self.selecting = false;
    }

    fn scroll(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = match event.delta {
            ScrollDelta::Pixels(delta) => delta.y / self.metrics.height,
            ScrollDelta::Lines(delta) => delta.y,
        };
        self.scroll_remainder += delta;
        let lines = self.scroll_remainder.trunc() as i32;
        self.scroll_remainder -= lines as f32;
        if lines == 0 {
            return;
        }
        if self.mouse_report(
            if lines > 0 {
                MouseAction::WheelUp
            } else {
                MouseAction::WheelDown
            },
            event.position,
            event.modifiers,
        ) {
            for _ in 1..lines.unsigned_abs().min(100) {
                self.mouse_report(
                    if lines > 0 {
                        MouseAction::WheelUp
                    } else {
                        MouseAction::WheelDown
                    },
                    event.position,
                    event.modifiers,
                );
            }
        } else if let Some(session) = &self.session {
            if session
                .handle
                .mode()
                .contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
                && !event.modifiers.shift
            {
                let input = KeyInput {
                    key: if lines > 0 { Key::Up } else { Key::Down },
                    modifiers: keys::Modifiers::default(),
                    event: KeyEvent::Press,
                    text: None,
                    shifted: None,
                    base_layout: None,
                };
                let bytes = keys::encode(&input, session.handle.mode(), false);
                for _ in 0..lines.unsigned_abs().min(100) {
                    session.handle.write(bytes.clone());
                }
            } else {
                session
                    .handle
                    .term
                    .lock()
                    .scroll_display(Scroll::Delta(lines));
                session.handle.invalidate();
            }
        }
        cx.stop_propagation();
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status = self.status.clone();
        let warning = self.warning.as_deref().unwrap_or("");
        let find = self.render_find(cx);
        v_flex()
            .size_full()
            .bg(terminal_color(self.palette.background))
            .min_w_0()
            .min_h_0()
            .child(
                div()
                    .id("terminal")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    // The element receives the inset content bounds, keeping
                    // PTY sizing, selection and IME coordinates aligned.
                    .p(px(12.))
                    .overflow_hidden()
                    .track_focus(&self.focus)
                    .key_context("Terminal")
                    .on_action(cx.listener(Self::tab))
                    .on_action(cx.listener(Self::backtab))
                    .on_key_down(cx.listener(Self::key))
                    .on_key_up(cx.listener(Self::key_up))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_down))
                    .on_mouse_down(MouseButton::Middle, cx.listener(Self::mouse_down))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
                    .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
                    .on_mouse_up(MouseButton::Middle, cx.listener(Self::mouse_up))
                    .on_mouse_move(cx.listener(Self::mouse_move))
                    .on_scroll_wheel(cx.listener(Self::scroll))
                    .on_drop(cx.listener(Self::drop_paths))
                    .child(TerminalElement::new(cx.entity())),
            )
            .children(find)
            .child(
                div()
                    .px_3()
                    .py_1()
                    .text_xs()
                    .text_color(terminal_color(self.palette.indexed(268)))
                    .child(format!(
                        "{}{}{}",
                        if self.bell { "● Bell · " } else { "" },
                        if self.clipboard_notice {
                            "Clipboard set by terminal · "
                        } else {
                            ""
                        },
                        if warning.is_empty() {
                            status
                        } else {
                            format!("{warning} · {status}")
                        }
                    )),
            )
    }
}

fn dropped_paths_text(paths: &[PathBuf]) -> Option<String> {
    let quoted = paths
        .iter()
        .map(|path| {
            let text = path.to_str()?;
            // Without bracketed paste, a newline would become Return and could
            // run the current command. Only insert paths safe for one line.
            if text.chars().any(char::is_control) {
                return None;
            }
            if text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c))
            {
                Some(text.to_owned())
            } else {
                Some(format!("'{}'", text.replace('\'', "'\\''")))
            }
        })
        .collect::<Option<Vec<_>>>()?;
    (!quoted.is_empty()).then(|| quoted.join(" "))
}

fn key_modifiers(modifiers: Modifiers) -> keys::Modifiers {
    keys::Modifiers {
        shift: modifiers.shift,
        alt: modifiers.alt,
        control: modifiers.control,
        super_key: modifiers.platform,
    }
}

fn mouse_button(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        _ => 3,
    }
}

fn convert_key(stroke: &Keystroke, event: KeyEvent) -> Option<KeyInput> {
    let key = match stroke.key.as_str() {
        "enter" => Key::Enter,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        "escape" => Key::Escape,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        "home" => Key::Home,
        "end" => Key::End,
        "insert" => Key::Insert,
        "delete" => Key::Delete,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "space" => Key::Character(' '),
        key if key.starts_with('f') && key.len() <= 3 && key[1..].parse::<u8>().is_ok() => {
            Key::Function(key[1..].parse().ok()?)
        }
        key if key.chars().count() == 1 => Key::Character(key.chars().next()?),
        _ => return None,
    };
    Some(KeyInput {
        key,
        modifiers: key_modifiers(stroke.modifiers),
        event,
        text: stroke.key_char.clone(),
        shifted: stroke
            .key_char
            .as_ref()
            .filter(|_| stroke.modifiers.shift)
            .and_then(|s| s.chars().next()),
        base_layout: None,
    })
}

// Native text input owns only the current composition, not shell history.
// All offsets in this API are UTF-16. Committed text is sent once to the PTY;
// marked/preedit text stays local until AppKit commits or cancels it.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let (bytes, utf16) = crate::composition::range(&self.preedit, range);
        *adjusted = Some(utf16);
        Some(self.preedit[bytes].into())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.preedit_selection.clone(),
            reversed: false,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.preedit.is_empty()).then(|| 0..self.preedit.encode_utf16().count())
    }
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.preedit.clear();
        self.preedit_selection = 0..0;
        cx.notify();
    }
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preedit.clear();
        self.preedit_selection = 0..0;
        self.write_input(text.as_bytes().to_vec());
        self.bell = false;
        cx.notify();
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range.unwrap_or(0..self.preedit.encode_utf16().count());
        let (bytes, replaced) = crate::composition::range(&self.preedit, range);
        self.preedit.replace_range(bytes, text);
        let end = text.encode_utf16().count();
        let selected = selected.unwrap_or(end..end);
        self.preedit_selection = (replaced.start + selected.start)..(replaced.start + selected.end);
        cx.notify();
    }
    fn paste(&mut self, item: ClipboardItem, _: &mut Window, _: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.paste_text(&text);
        }
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let cursor = self.snapshot.as_ref()?.cursor.as_ref()?;
        Some(Bounds::new(
            self.bounds.origin
                + point(
                    self.metrics.width * cursor.column as f32,
                    self.metrics.height * cursor.row as f32,
                ),
            size(self.metrics.width, self.metrics.height),
        ))
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(0)
    }
}

fn exit_summary_id(snapshot: &RenderSnapshot) -> Option<String> {
    let mut text = String::new();
    let mut row = None;
    for run in &snapshot.runs {
        if row != Some(run.row) {
            text.push(' ');
            row = Some(run.row);
        }
        text.push_str(&run.text);
    }
    summary_id(&text)
}
fn summary_id(text: &str) -> Option<String> {
    let words: Vec<_> = text.split_whitespace().collect();
    let prefix = [
        "To", "continue", "this", "session,", "run", "codex", "resume",
    ];
    for start in (0..words.len().saturating_sub(7)).rev() {
        if words[start..start + 7] != prefix {
            continue;
        }
        // A narrow terminal can wrap the UUID across visible rows. Only gather
        // its exact 36 characters after the public exit-summary prefix.
        let mut id = String::new();
        for word in &words[start + 7..] {
            if id.len() + word.len() > 36
                || !word.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
            {
                break;
            }
            id.push_str(word);
            if id.len() == 36 {
                return Some(id);
            }
        }
    }
    None
}

#[cfg(test)]
mod key_routing_tests {
    use super::{SendBacktab, SendTab, dropped_paths_text, key_bindings, summary_id};
    use std::path::PathBuf;

    #[::core::prelude::v1::test]
    fn dropped_paths_are_shell_quoted_without_sending_a_command() {
        let paths = [
            PathBuf::from("/tmp/notes.txt"),
            PathBuf::from("/tmp/My file's draft.md"),
        ];
        assert_eq!(
            dropped_paths_text(&paths).as_deref(),
            Some("/tmp/notes.txt '/tmp/My file'\\''s draft.md'")
        );
        assert_eq!(dropped_paths_text(&[]), None);
        assert_eq!(dropped_paths_text(&[PathBuf::from("/tmp/a\nrun")]), None);
    }

    #[::core::prelude::v1::test]
    fn codex_exit_summary_id_handles_wrapping_and_rejects_other_text() {
        let id = "10000000-0000-4000-8000-000000000001";
        assert_eq!(
            summary_id(&format!("To continue this session, run codex resume {id}")),
            Some(id.into())
        );
        assert_eq!(
            summary_id(
                "To continue this session, run codex resume 10000000-0000-4000-\n8000-000000000001"
            ),
            Some(id.into())
        );
        assert!(summary_id(&format!("codex resume {id}")).is_none());
        assert!(
            summary_id("To continue this session, run codex resume 10000000; touch marker")
                .is_none()
        );
    }
    use gpui_kit::{KeyBinding, KeyContext, Keymap, Keystroke};

    #[::core::prelude::v1::test]
    fn terminal_tab_bypasses_root_navigation_but_inputs_keep_it() {
        let mut keymap = Keymap::default();
        // The root action's identity does not affect binding precedence.
        keymap.add_bindings([
            KeyBinding::new("tab", crate::Quit, Some("Root")),
            KeyBinding::new("shift-tab", crate::Quit, Some("Root")),
        ]);
        keymap.add_bindings(key_bindings());
        for key in ["tab", "shift-tab"] {
            let stroke = Keystroke::parse(key).unwrap();
            for (context, expected) in [("Terminal", 2), ("Input", 1)] {
                let (bindings, pending) = keymap.bindings_for_input(
                    std::slice::from_ref(&stroke),
                    &[
                        KeyContext::parse("Root").unwrap(),
                        KeyContext::parse(context).unwrap(),
                    ],
                );
                assert_eq!(bindings.len(), expected, "{key} in {context}");
                assert!(!pending);
                if context == "Terminal" {
                    assert!(if key == "tab" {
                        bindings[0].action().partial_eq(&SendTab)
                    } else {
                        bindings[0].action().partial_eq(&SendBacktab)
                    });
                }
            }
        }
    }
}
