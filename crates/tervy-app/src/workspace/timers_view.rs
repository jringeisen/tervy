//! Cmd-P "Set Timer…" and "Cancel Timer: …". The core owns timers; this is
//! the dialog that asks for the message and schedule.
use super::*;
use gpui_kit::base::Selectable as _;
use tervy_core::supervisor::TimerInfo;
use tervy_core::timers;

pub(super) struct TimerForm {
    pub(super) target: SessionId,
    pub(super) when_idle: bool,
    pub(super) error: Option<String>,
    pub(super) message: Entity<InputState>,
    pub(super) delay: Entity<InputState>,
    pub(super) every: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    /// The pane to act on: focused when the palette opened, else the side
    /// pane last opened, else the active tab; only ones on screen.
    pub(super) fn palette_session(&mut self) -> Option<SessionId> {
        let visible = self.visible_ids();
        self.palette_target
            .take()
            .or(self.side_focus)
            .or_else(|| self.active())
            .filter(|id| visible.contains(id))
    }

    fn tracks_idle(&self, id: SessionId) -> bool {
        self.tabs
            .get(&id)
            .and_then(|tab| tab.info.agent.as_ref())
            .is_some_and(|agent| agent.record.provider.tracks_sessions())
    }

    pub(super) fn show_timer_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.palette_session() else {
            self.error = Some("Open a terminal or agent to set a timer on".into());
            cx.notify();
            return;
        };
        let message = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Message to type, e.g. “check the CI run”")
        });
        let delay = cx.new(|cx| InputState::new(window, cx).default_value("10"));
        let every = cx.new(|cx| InputState::new(window, cx).placeholder("once"));
        let subscriptions = [&message, &delay, &every]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_timer_form(window, cx);
                    }
                })
            })
            .collect();
        message.update(cx, |input, cx| input.focus(window, cx));
        self.timer_form = Some(TimerForm {
            target,
            when_idle: false,
            error: None,
            message,
            delay,
            every,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    pub(super) fn submit_timer_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.timer_form.as_mut() else {
            return;
        };
        let number = |input: &Entity<InputState>, cx: &App| {
            let text = input.read(cx).value().trim().to_string();
            if text.is_empty() {
                Ok(None)
            } else {
                text.parse::<u64>()
                    .map(Some)
                    .map_err(|_| format!("“{text}” is not a whole number of minutes"))
            }
        };
        let request = (|| {
            Ok::<_, String>(timers::Request {
                message: form.message.read(cx).value().to_string(),
                delay_minutes: number(&form.delay, cx)?.unwrap_or(0),
                when_idle: form.when_idle,
                every_minutes: number(&form.every, cx)?,
            })
        })()
        .and_then(|request| request.validate().map(|()| request));
        match request {
            Ok(request) => {
                let session = form.target;
                self.timer_form = None;
                self.core.send(CoreCommand::SetTimer { session, request });
                self.restore_focus(window, cx);
            }
            Err(error) => form.error = Some(error),
        }
        cx.notify();
    }

    pub(super) fn cancel_timer_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.timer_form = None;
        self.restore_focus(window, cx);
        cx.notify();
    }

    /// Palette entries for scheduled timers, timed from when the core last
    /// published them, so "in N min" stays current.
    pub(super) fn timer_entries(&self) -> Vec<(String, u64)> {
        let elapsed = self.timers_received.elapsed();
        self.timers
            .iter()
            .map(|timer: &TimerInfo| {
                let session = self
                    .tabs
                    .get(&timer.session)
                    .map_or("closed session", |tab| tab.info.name.as_str());
                let message: String = timer
                    .message
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(50)
                    .collect();
                (
                    format!(
                        "Cancel Timer: “{message}” · {session} · {}",
                        describe(timer, elapsed)
                    ),
                    timer.id,
                )
            })
            .collect()
    }

    pub(super) fn timer_dialog(&self, cx: &Context<Self>) -> Option<Div> {
        let form = self.timer_form.as_ref()?;
        let theme = cx.theme();
        let name = self
            .tabs
            .get(&form.target)
            .map_or_else(String::new, |tab| tab.info.name.clone());
        let idle = self.tracks_idle(form.target);
        let field = |label: &'static str, input: &Entity<InputState>| {
            v_flex()
                .gap_1()
                .flex_1()
                .child(div().text_xs().font_semibold().child(label))
                .child(modal_input(input, label))
        };
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .bg(hsla(0., 0., 0., 0.4))
                .flex()
                .justify_center()
                .p_4()
                .pt(px(96.))
                .child(
                    dialog_panel(480., theme)
                        .h_auto()
                        .child(div().font_semibold().child(format!("Set a timer on {name}")))
                        .child(div().text_sm().text_color(theme.muted_foreground).child(
                            "Tervy types the message and presses Return, as if you sent it. Timers end when Tervy quits.",
                        ))
                        .child(field("Message", &form.message))
                        .child(
                            h_flex()
                                .gap_3()
                                .child(field("In minutes", &form.delay))
                                .child(field("Repeat every (minutes)", &form.every)),
                        )
                        .when(idle, |panel| {
                            panel.child(
                                Button::new("timer-when-idle")
                                    .small()
                                    .outline()
                                    .selected(form.when_idle)
                                    .label(if form.when_idle {
                                        "✓ Wait until the agent is idle"
                                    } else {
                                        "Wait until the agent is idle"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(form) = this.timer_form.as_mut() {
                                            form.when_idle = !form.when_idle;
                                        }
                                        cx.notify();
                                    })),
                            )
                        })
                        .when_some(form.error.clone(), |panel, error| {
                            panel.child(div().text_sm().text_color(theme.danger).child(error))
                        })
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_end()
                                .child(
                                    Button::new("cancel-timer-form")
                                        .small()
                                        .ghost()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.cancel_timer_form(window, cx)
                                        })),
                                )
                                .child(
                                    Button::new("set-timer")
                                        .small()
                                        .primary()
                                        .label("Set timer")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_timer_form(window, cx)
                                        })),
                                ),
                        ),
                ),
        )
    }
}

fn describe(timer: &TimerInfo, elapsed: std::time::Duration) -> String {
    let minutes = timer.due_in.saturating_sub(elapsed).as_secs().div_ceil(60);
    let mut text = if timer.waiting || minutes == 0 && timer.when_idle {
        "waiting for the agent".to_string()
    } else if minutes == 0 {
        "now".to_string()
    } else {
        format!("in {minutes} min")
    };
    if timer.when_idle && !text.starts_with("waiting") {
        text.push_str(", when idle");
    }
    if let Some(every) = timer.every_minutes {
        text.push_str(&format!(", then every {every} min"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[::core::prelude::v1::test]
    fn countdown_uses_time_since_the_list_arrived() {
        let timer = TimerInfo {
            id: 1,
            session: SessionId(1),
            created_by: "You".into(),
            message: "m".into(),
            due_in: Duration::from_secs(600),
            waiting: false,
            when_idle: false,
            every_minutes: Some(30),
        };
        assert_eq!(
            describe(&timer, Duration::ZERO),
            "in 10 min, then every 30 min"
        );
        assert_eq!(
            describe(&timer, Duration::from_secs(9 * 60 + 30)),
            "in 1 min, then every 30 min"
        );
        assert_eq!(
            describe(&timer, Duration::from_secs(700)),
            "now, then every 30 min"
        );
        let idle = TimerInfo {
            when_idle: true,
            ..timer
        };
        assert_eq!(
            describe(&idle, Duration::ZERO),
            "in 10 min, when idle, then every 30 min"
        );
        assert_eq!(
            describe(&idle, Duration::from_secs(700)),
            "waiting for the agent, then every 30 min"
        );
    }
}
