//! Native timers probe against a real shell: `TERVY_PERF_LAYOUT=timers`.
use super::*;
use std::time::Duration;

type Step = Box<dyn FnOnce(&Entity<Workspace>, &mut Window, &mut App)>;

fn key(window: &mut Window, cx: &mut App, keys: &str) {
    window.dispatch_keystroke(Keystroke::parse(keys).unwrap(), cx);
}

fn type_text(window: &mut Window, cx: &mut App, text: &str) {
    for c in text.chars() {
        let keys = match c {
            ' ' => "space".to_string(),
            '-' => "-".to_string(),
            c => c.to_string(),
        };
        key(window, cx, &keys);
    }
}

fn shell(workspace: &Entity<Workspace>, cx: &App) -> (SessionId, Entity<TerminalView>) {
    workspace
        .read(cx)
        .tabs
        .iter()
        .find(|(_, tab)| tab.view.read(cx).session.is_some())
        .map(|(id, tab)| (*id, tab.view.clone()))
        .expect("shell attached")
}

fn screen(view: &Entity<TerminalView>, cx: &App) -> String {
    let handle = view.read(cx).session.as_ref().unwrap().handle.clone();
    let term = handle.term.lock();
    tervy_term::text::tail(&term, 200, 1 << 20, None)
        .lines
        .join("\n")
}

impl Workspace {
    pub(super) fn smoke_timers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.resize(size(px(1100.), px(800.)));
        self._tasks.push(cx.spawn_in(window, async move |view, cx| {
            let executor = cx.background_executor().clone();
            let wait = |ms| executor.timer(Duration::from_millis(ms));
            let step = |cx: &mut AsyncWindowContext, f: Step| {
                let workspace = view.upgrade().expect("workspace alive");
                cx.update(|window, cx| f(&workspace, window, cx)).is_ok()
            };
            for _ in 0..50 {
                if view.update(cx, |this, _| !this.projects.is_empty()).unwrap_or(false) {
                    break;
                }
                wait(100).await;
            }
            step(cx, Box::new(|workspace, _, cx| {
                workspace.update(cx, |this, _| {
                    let project = this.projects[0].id.clone();
                    this.active_project = Some(project.clone());
                    this.core.send(CoreCommand::NewShell {
                        project,
                        size: tervy_term::Dimensions::default(),
                    });
                });
            }));
            wait(2500).await;
            // Cmd-P from the shell records it as the target.
            step(cx, Box::new(|workspace, window, cx| {
                let (id, terminal) = shell(workspace, cx);
                workspace.update(cx, |this, cx| this.choose_tab(id, window, cx));
                terminal.update(cx, |view, cx| view.focus.focus(window, cx));
                key(window, cx, "cmd-p");
            }));
            wait(200).await;
            step(cx, Box::new(|workspace, window, cx| {
                let (id, _) = shell(workspace, cx);
                workspace.update(cx, |this, cx| {
                    assert!(this.palette_open);
                    assert_eq!(this.palette_target, Some(id), "target is the shell you were in");
                    let labels: Vec<String> = this.palette_actions(cx).into_iter().map(|(l, _)| l).collect();
                    assert!(labels.iter().any(|l| l == "Set Timer…"), "{labels:?}");
                    this.confirm_palette(PaletteAction::SetTimer, window, cx);
                    let form = this.timer_form.as_ref().expect("timer dialog");
                    assert!(form.message.read(cx).focus_handle(cx).is_focused(window), "message focused");
                });
                type_text(window, cx, "echo timer-ran");
            }));
            step(cx, Box::new(|workspace, window, cx| {
                workspace.update(cx, |this, cx| {
                    let form = this.timer_form.as_ref().unwrap();
                    assert_eq!(form.message.read(cx).value().as_ref(), "echo timer-ran");
                    // A repeat under 5 minutes is refused in the dialog.
                    form.every.update(cx, |input, cx| input.set_value("2", window, cx));
                    this.submit_timer_form(window, cx);
                    let form = this.timer_form.as_ref().expect("still open");
                    assert!(form.error.as_deref().is_some_and(|e| e.contains("Repeat every")), "{:?}", form.error);
                    form.every.update(cx, |input, cx| input.set_value("", window, cx));
                    form.delay.update(cx, |input, cx| input.set_value("0", window, cx));
                    form.message.update(cx, |input, cx| input.focus(window, cx));
                });
                key(window, cx, "enter");
            }));
            wait(1500).await;
            step(cx, Box::new(|workspace, _, cx| {
                let (id, terminal) = shell(workspace, cx);
                let text = screen(&terminal, cx);
                assert!(text.lines().any(|line| line.trim() == "timer-ran"), "typed and run: {text}");
                workspace.update(cx, |this, _| {
                    assert!(this.timer_form.is_none());
                    assert!(this.timers.is_empty(), "one-shot timer finished");
                    assert!(
                        this.toasts.iter().any(|(_, t)| t.starts_with("Timer sent to")),
                        "{:?}",
                        this.toasts
                    );
                    // A later timer is listed in Cmd-P and can be cancelled.
                    this.core.send(CoreCommand::SetTimer {
                        session: id,
                        request: tervy_core::timers::Request {
                            message: "later".into(),
                            delay_minutes: 10,
                            when_idle: false,
                            every_minutes: None,
                        },
                    });
                });
            }));
            wait(300).await;
            step(cx, Box::new(|workspace, window, cx| {
                workspace.update(cx, |this, cx| {
                    assert_eq!(this.timers.len(), 1);
                    let entry = this
                        .palette_actions(cx)
                        .into_iter()
                        .find(|(label, _)| label.starts_with("Cancel Timer: “later”"))
                        .expect("cancel entry");
                    assert!(entry.0.ends_with("in 10 min"), "{}", entry.0);
                    this.confirm_palette(entry.1, window, cx);
                });
            }));
            wait(300).await;
            step(cx, Box::new(|workspace, window, cx| {
                workspace.update(cx, |this, cx| {
                    assert!(this.timers.is_empty(), "cancelled");
                    this.palette_target = None;
                    this.show_timer_form(window, cx);
                    assert!(this.timer_form.is_some());
                });
                key(window, cx, "escape");
            }));
            wait(100).await;
            step(cx, Box::new(|workspace, _, cx| {
                assert!(workspace.read(cx).timer_form.is_none(), "Escape closes");
                eprintln!(
                    "tervy-timers-smoke PASS palette_target=true dialog=true validation=true typed_and_run=true toast=true cancel=true escape=true"
                );
                cx.quit();
            }));
        }));
    }
}
