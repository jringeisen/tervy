//! Desktop notification policy on the app side: settings, and skipping the
//! session you are already looking at. Core decides which changes qualify.
use super::*;
use tervy_core::notify::Notice;

impl Workspace {
    /// Primary or side pane currently on screen in the front window.
    pub(super) fn session_on_screen(&self, id: SessionId, window: &Window) -> bool {
        if !window.is_window_active()
            || self.notes_open
            || self.skills_open
            || self.meetings_open
            || self.todos_open
            || self.templates_open
        {
            return false;
        }
        let active = self.active();
        active == Some(id) || active.and_then(|active| self.side_panes.get(&active)) == Some(&id)
    }

    pub(super) fn notify(&mut self, notice: Notice, window: &Window) {
        if !self.config.settings.notifications.allows(notice.kind)
            || self.session_on_screen(notice.session, window)
        {
            return;
        }
        crate::notifications::post(&notice);
    }

    /// Show a transient notice. It dismisses itself 8 seconds after the
    /// window is active, so notices raised while you were in another app are
    /// still there when you come back.
    pub(super) fn toast(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.next_toast;
        self.next_toast += 1;
        self.toasts.push((id, text));
        // Bound the stack if an agent acts in a burst.
        if self.toasts.len() > 4 {
            let (dropped, _) = self.toasts.remove(0);
            self.toasts_waiting.retain(|waiting| *waiting != dropped);
        }
        if window.is_window_active() {
            self.arm_toast(id, cx);
        } else {
            self.toasts_waiting.push(id);
            if self.toast_activation.is_none() {
                self.toast_activation =
                    Some(cx.observe_window_activation(window, |this, window, cx| {
                        if window.is_window_active() {
                            for id in std::mem::take(&mut this.toasts_waiting) {
                                this.arm_toast(id, cx);
                            }
                        }
                    }));
            }
        }
        cx.notify();
    }

    fn arm_toast(&mut self, id: u64, cx: &mut Context<Self>) {
        self._tasks.push(cx.spawn(async move |view, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(8))
                .await;
            let _ = view.update(cx, |this, cx| {
                this.toasts.retain(|(toast, _)| *toast != id);
                cx.notify();
            });
        }));
    }

    pub(super) fn render_toasts(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        v_flex()
            .absolute()
            .bottom(px(16.))
            .right(px(16.))
            .w(px(320.))
            .gap_2()
            .occlude()
            .children(self.toasts.iter().map(|(id, text)| {
                let id = *id;
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .shadow_md()
                    .text_sm()
                    .child(div().flex_1().min_w_0().child(text.clone()))
                    .child(
                        Button::new(("dismiss-toast", id as usize))
                            .xsmall()
                            .ghost()
                            .label("×")
                            .tooltip("Dismiss")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toasts.retain(|(toast, _)| *toast != id);
                                cx.notify();
                            })),
                    )
            }))
    }

    /// Clicking a notification brings Tervy forward on that session.
    pub(super) fn start_notification_clicks(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.perf_layout.is_empty() {
            return;
        }
        let Some(clicks) = crate::notifications::init() else {
            return;
        };
        self._tasks.push(cx.spawn_in(window, async move |view, cx| {
            while let Ok(id) = clicks.recv().await {
                let shown = cx.update(|window, cx| {
                    cx.activate(true);
                    window.activate_window();
                    view.update(cx, |this, cx| {
                        if this.tabs.contains_key(&id) {
                            this.choose_tab(id, window, cx);
                        }
                    })
                });
                if !matches!(shown, Ok(Ok(()))) {
                    break;
                }
            }
        }));
    }
}

impl Workspace {
    /// `TERVY_PERF_LAYOUT=notify`: on-screen suppression with fixture tabs.
    pub(super) fn smoke_notify(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.projects = vec![Project {
            id: "notify-fixture".into(),
            name: "Notify fixture".into(),
            path: std::env::temp_dir(),
            processes: vec![],
            terminals: vec![],
            agents: Default::default(),
        }];
        self.active_project = Some("notify-fixture".into());
        for (id, name) in [(930001, "Shown"), (930002, "Hidden")] {
            self.event(
                CoreEvent::SessionChanged(SessionInfo {
                    id: SessionId(id),
                    launch: tervy_core::supervisor::LaunchId(0),
                    project: "notify-fixture".into(),
                    name: name.into(),
                    status: SessionStatus::Stopped,
                    agent: None,
                    process: None,
                    config_changed: false,
                    pid: None,
                }),
                window,
                cx,
            );
        }
        self.choose_tab(SessionId(930001), window, cx);
        self.event(
            CoreEvent::AgentProcessAction {
                agent: "Claude".into(),
                process: "Horizon".into(),
                action: "restarted",
            },
            window,
            cx,
        );
        assert_eq!(self.toasts.len(), 1);
        assert_eq!(self.toasts[0].1, "Claude restarted Horizon");
        let view = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = view.update(cx, |this, _| {
                let active = window.is_window_active();
                assert_eq!(this.session_on_screen(SessionId(930001), window), active);
                assert!(!this.session_on_screen(SessionId(930002), window));
                this.notes_open = true;
                assert!(!this.session_on_screen(SessionId(930001), window));
                this.notes_open = false;
                assert_eq!(this.toasts.len(), 1, "toast rendered and still shown");
                eprintln!(
                    "tervy-notify-smoke PASS window_active={active} shown_suppressed={active} hidden_posts=true library_posts=true toast_rendered=true"
                );
            });
            cx.quit();
        });
        window.refresh();
    }
}
