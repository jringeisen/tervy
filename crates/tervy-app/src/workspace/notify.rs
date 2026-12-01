//! Desktop notification policy on the app side: settings, and skipping the
//! session you are already looking at. Core decides which changes qualify.
use super::*;
use tervy_core::notify::Notice;

impl Workspace {
    /// Primary or side pane currently on screen in the front window.
    pub(super) fn session_on_screen(&self, id: SessionId, window: &Window) -> bool {
        if !window.is_window_active() || self.notes_open || self.skills_open || self.meetings_open {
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
        let view = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = view.update(cx, |this, _| {
                let active = window.is_window_active();
                assert_eq!(this.session_on_screen(SessionId(930001), window), active);
                assert!(!this.session_on_screen(SessionId(930002), window));
                this.notes_open = true;
                assert!(!this.session_on_screen(SessionId(930001), window));
                this.notes_open = false;
                eprintln!(
                    "tervy-notify-smoke PASS window_active={active} shown_suppressed={active} hidden_posts=true library_posts=true"
                );
            });
            cx.quit();
        });
        window.refresh();
    }
}
