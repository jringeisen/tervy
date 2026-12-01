//! Native Cmd-F find bar smoke probe: a real shell, real key and mouse
//! dispatch. `TERVY_PERF_LAYOUT=find` with a configured project.
use super::*;
use std::time::Duration;

impl Workspace {
    pub(super) fn smoke_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.resize(size(px(1000.), px(700.)));
        self._tasks.push(cx.spawn_in(window, async move |view, cx| {
            let executor = cx.background_executor().clone();
            let wait = |ms| executor.timer(Duration::from_millis(ms));
            // Configuration arrives from the core after the window is ready.
            let mut project = None;
            for _ in 0..50 {
                project = view
                    .update(cx, |this, _| this.config.projects.first().map(|p| p.id.clone()))
                    .ok()
                    .flatten();
                if project.is_some() {
                    break;
                }
                wait(100).await;
            }
            let Some(project) = project else {
                eprintln!("tervy-find-smoke FAIL no configured project");
                let _ = cx.update(|_, cx| cx.quit());
                return;
            };
            let _ = view.update(cx, |this, _| {
                this.active_project = Some(project.clone());
                this.core.send(CoreCommand::NewShell {
                    project,
                    size: tervy_term::Dimensions::default(),
                });
            });
            // Shell start, then output that scrolls well past one screen.
            wait(2500).await;
            // Each step is its own update, so subscriptions (input Change and
            // PressEnter) flush before the next step asserts on them.
            type Step = Box<dyn FnOnce(&Entity<Workspace>, &mut Window, &mut App)>;
            let step = |cx: &mut AsyncWindowContext, f: Step| {
                let workspace = view.upgrade().expect("workspace alive");
                cx.update(|window, cx| f(&workspace, window, cx)).is_ok()
            };
            fn terminal(workspace: &Entity<Workspace>, cx: &App) -> Entity<TerminalView> {
                workspace
                    .read(cx)
                    .tabs
                    .values()
                    .find(|tab| tab.view.read(cx).session.is_some())
                    .map(|tab| tab.view.clone())
                    .expect("shell attached")
            }
            fn index(workspace: &Entity<Workspace>, cx: &App) -> (usize, Option<usize>) {
                let term = terminal(workspace, cx);
                let view = term.read(cx);
                let search = view.find.as_ref().unwrap().search.as_ref().expect("query built");
                (search.count, search.index)
            }
            fn key(window: &mut Window, cx: &mut App, key: &str) {
                window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx);
            }
            step(
                cx,
                Box::new(|workspace, window, cx| {
                    let term = terminal(workspace, cx);
                    let id = *workspace
                        .read(cx)
                        .tabs
                        .iter()
                        .find(|(_, tab)| tab.view == term)
                        .unwrap()
                        .0;
                    workspace.update(cx, |this, cx| this.choose_tab(id, window, cx));
                    let session = term.read(cx).session.as_ref().unwrap().handle.clone();
                    session.write(
                        b"printf 'NEE''DLE one\\n'; for i in $(seq 1 300); do echo filler $i; done; printf 'NEE''DLE two\\n'\n"
                            .to_vec(),
                    );
                }),
            );
            wait(1500).await;
            step(
                cx,
                Box::new(|workspace, window, cx| {
                    let term = terminal(workspace, cx);
                    term.update(cx, |v, cx| v.focus.focus(window, cx));
                    key(window, cx, "cmd-f");
                }),
            );
            wait(100).await;
            step(
                cx,
                Box::new(|workspace, window, cx| {
                    let term = terminal(workspace, cx);
                    let input = term
                        .read(cx)
                        .find
                        .as_ref()
                        .expect("Cmd-F opened the find bar")
                        .input
                        .clone();
                    assert!(input.read(cx).focus_handle(cx).is_focused(window), "find input focused");
                    for k in ["n", "e", "e", "d", "l", "e"] {
                        key(window, cx, k);
                    }
                    assert_eq!(input.read(cx).value().as_ref(), "needle", "typing reaches input");
                }),
            );
            wait(400).await;
            step(
                cx,
                Box::new(|workspace, window, cx| {
                    assert_eq!(index(workspace, cx), (2, Some(0)), "debounced query jumped to newest");
                    key(window, cx, "enter");
                }),
            );
            wait(50).await;
            step(
                cx,
                Box::new(|workspace, window, cx| {
                    assert_eq!(index(workspace, cx).1, Some(1), "Enter steps older");
                    key(window, cx, "shift-enter");
                }),
            );
            wait(50).await;
            step(
                cx,
                Box::new(|workspace, window, cx| {
                    assert_eq!(index(workspace, cx).1, Some(0), "Shift-Enter steps newer");
                    key(window, cx, "cmd-g");
                }),
            );
            wait(50).await;
            step(
                cx,
                Box::new(|workspace, window, cx| {
                    assert_eq!(index(workspace, cx).1, Some(1), "Cmd-G steps older");
                    let term = terminal(workspace, cx);
                    let session = term.read(cx).session.as_ref().unwrap().handle.clone();
                    assert!(session.term.lock().grid().display_offset() > 0, "view scrolled to match");
                    // Clicking the bar must not reach the terminal underneath.
                    let bounds = term.read(cx).bounds;
                    let root_right = bounds.origin.x + bounds.size.width + px(12.);
                    let root_top = bounds.origin.y - px(12.);
                    let on_input = point(root_right - px(16. + 330.), root_top + px(22.));
                    super::modal_focus_smoke::click(on_input, window, cx);
                }),
            );
            wait(50).await;
            step(
                cx,
                Box::new(|workspace, window, cx| {
                    let term = terminal(workspace, cx);
                    let view = term.read(cx);
                    let session = view.session.as_ref().unwrap().handle.clone();
                    assert!(!view.focus.is_focused(window), "terminal stole focus from the bar");
                    assert!(session.term.lock().selection.is_none(), "click started a selection");
                    assert!(
                        view.find.as_ref().unwrap().input.read(cx).focus_handle(cx).is_focused(window),
                        "find input keeps focus after click"
                    );
                    key(window, cx, "escape");
                }),
            );
            wait(50).await;
            step(
                cx,
                Box::new(|workspace, window, cx| {
                    let term = terminal(workspace, cx);
                    let view = term.read(cx);
                    assert!(view.find.is_none(), "Esc closed the find bar");
                    assert!(view.focus.is_focused(window), "Esc returned focus to the terminal");
                    eprintln!(
                        "tervy-find-smoke PASS open=true typing=true debounce=true enter=true shift_enter=true cmd_g=true scrolled=true click_occluded=true escape=true"
                    );
                    cx.quit();
                }),
            );
        }));
    }
}
