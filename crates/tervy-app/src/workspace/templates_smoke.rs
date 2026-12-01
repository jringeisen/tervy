//! Native templates probe: a real shell, the placeholder dialog with real
//! keystrokes, and checks that inserted text is typed but never run.
//! `TERVY_PERF_LAYOUT=templates TERVY_PERF_SCENARIO=library`.
use super::*;
use std::time::Duration;

type Step = Box<dyn FnOnce(&Entity<Workspace>, &mut Window, &mut App)>;

fn key(window: &mut Window, cx: &mut App, keys: &str) {
    window.dispatch_keystroke(Keystroke::parse(keys).unwrap(), cx);
}

fn type_text(window: &mut Window, cx: &mut App, text: &str) {
    for c in text.chars() {
        let keys = if c == ' ' {
            "space".to_string()
        } else {
            c.to_string()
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
    pub(super) fn smoke_templates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
            step(cx, Box::new(|workspace, window, cx| {
                workspace.update(cx, |this, cx| {
                    let project = this.projects[0].id.clone();
                    this.active_project = Some(project.clone());
                    this.core.send(CoreCommand::NewShell {
                        project,
                        size: tervy_term::Dimensions::default(),
                    });
                    this.click_sidebar_row(SidebarRow::Templates, window, cx);
                    this.edit_template(None, window, cx);
                    this.template_name_input
                        .update(cx, |input, cx| input.set_value("Review", window, cx));
                    this.template_body_input.update(cx, |input, cx| {
                        input.set_value("Review {{file}} for {{concern}}\nThanks", window, cx)
                    });
                    this.save_template(cx);
                });
            }));
            wait(2500).await;
            step(cx, Box::new(|workspace, window, cx| {
                workspace.update(cx, |this, cx| {
                    assert_eq!(this.templates.len(), 1, "{:?}", this.template_error);
                    assert!(matches!(this.template_editing, Some(Some(_))), "reopened as saved");
                    this.close_template_editor(cx);
                    this.edit_template(None, window, cx);
                    this.template_name_input
                        .update(cx, |input, cx| input.set_value("Hello", window, cx));
                    this.template_body_input.update(cx, |input, cx| {
                        input.set_value("echo hi-from-tmpl", window, cx)
                    });
                    this.save_template(cx);
                });
            }));
            wait(300).await;
            // Back on the shell, the palette offers both templates.
            step(cx, Box::new(|workspace, window, cx| {
                let (id, _) = shell(workspace, cx);
                workspace.update(cx, |this, cx| {
                    assert_eq!(this.templates.len(), 2);
                    this.choose_tab(id, window, cx);
                    let labels: Vec<String> =
                        this.palette_actions(cx).into_iter().map(|(label, _)| label).collect();
                    assert!(labels.iter().any(|l| l == "Insert Template: Review"), "{labels:?}");
                    let review = this.templates.iter().find(|t| t.name == "Review").unwrap().id.clone();
                    this.confirm_palette(PaletteAction::InsertTemplate(review), window, cx);
                    let fill = this.template_fill.as_ref().expect("placeholder dialog");
                    assert_eq!(fill.inputs.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["file", "concern"]);
                    assert!(fill.inputs[0].1.read(cx).focus_handle(cx).is_focused(window));
                });
                type_text(window, cx, "main.rs");
                // Return in the first field moves on; it must not insert.
                key(window, cx, "enter");
            }));
            wait(100).await;
            step(cx, Box::new(|workspace, window, cx| {
                let fill = workspace.read(cx).template_fill.as_ref().expect("still open after first Return");
                assert!(fill.inputs[1].1.read(cx).focus_handle(cx).is_focused(window), "Return moved to the next field");
                // Shift-Tab back and Tab forward also move between fields.
                key(window, cx, "shift-tab");
                let fill = workspace.read(cx).template_fill.as_ref().unwrap();
                assert!(fill.inputs[0].1.read(cx).focus_handle(cx).is_focused(window), "Shift-Tab to the first field");
                key(window, cx, "tab");
                let fill = workspace.read(cx).template_fill.as_ref().unwrap();
                assert!(fill.inputs[1].1.read(cx).focus_handle(cx).is_focused(window), "Tab to the second field");
                type_text(window, cx, "races");
                key(window, cx, "enter");
            }));
            wait(800).await;
            step(cx, Box::new(|workspace, window, cx| {
                let (_, terminal) = shell(workspace, cx);
                let text = screen(&terminal, cx);
                assert!(workspace.read(cx).template_fill.is_none(), "dialog closed");
                assert!(text.contains("Review main.rs for races"), "{text}");
                assert!(!text.contains("command not found"), "multi-line text ran: {text}");
                assert!(terminal.read(cx).focus.is_focused(window), "focus back in the shell");
                // Clear the line, then a one-line template: typed, not run.
                terminal.read(cx).session.as_ref().unwrap().handle.write(b"\x03".to_vec());
                workspace.update(cx, |this, cx| {
                    let hello = this.templates.iter().find(|t| t.name == "Hello").unwrap().id.clone();
                    this.confirm_palette(PaletteAction::InsertTemplate(hello), window, cx);
                    assert!(this.template_fill.is_none(), "no placeholders, no dialog");
                });
            }));
            wait(600).await;
            step(cx, Box::new(|workspace, window, cx| {
                let (_, terminal) = shell(workspace, cx);
                let text = screen(&terminal, cx);
                assert!(text.contains("echo hi-from-tmpl"), "{text}");
                assert!(!text.lines().any(|l| l.trim() == "hi-from-tmpl"), "ran without Return: {text}");
                key(window, cx, "enter");
            }));
            wait(600).await;
            step(cx, Box::new(|workspace, _, cx| {
                let (_, terminal) = shell(workspace, cx);
                let text = screen(&terminal, cx);
                assert!(text.lines().any(|l| l.trim() == "hi-from-tmpl"), "Return runs it: {text}");
                // `cat` has no bracketed paste: a multi-line insert is refused.
                terminal.read(cx).session.as_ref().unwrap().handle.write(b"cat\r".to_vec());
            }));
            wait(600).await;
            step(cx, Box::new(|workspace, window, cx| {
                let (_, terminal) = shell(workspace, cx);
                let before = screen(&terminal, cx);
                workspace.update(cx, |this, cx| {
                    let review = this.templates.iter().find(|t| t.name == "Review").unwrap().id.clone();
                    this.insert_template(review, window, cx);
                    this.confirm_template_fill(window, cx);
                    assert!(
                        this.error.as_deref().is_some_and(|e| e.contains("run each line")),
                        "{:?}",
                        this.error
                    );
                });
                assert_eq!(screen(&terminal, cx), before, "nothing typed");
                terminal.read(cx).session.as_ref().unwrap().handle.write(b"\x03".to_vec());
                // Escape cancels the dialog.
                workspace.update(cx, |this, cx| {
                    let review = this.templates.iter().find(|t| t.name == "Review").unwrap().id.clone();
                    this.insert_template(review, window, cx);
                    assert!(this.template_fill.is_some());
                });
                key(window, cx, "escape");
            }));
            wait(100).await;
            step(cx, Box::new(|workspace, window, cx| {
                workspace.update(cx, |this, cx| {
                    assert!(this.template_fill.is_none(), "Escape cancelled");
                    let hello = this.templates.iter().find(|t| t.name == "Hello").unwrap().clone();
                    this.open_templates(window, cx);
                    this.edit_template(Some(hello), window, cx);
                    this.delete_template(cx);
                    assert!(this.template_confirm_delete, "first click asks");
                    this.delete_template(cx);
                });
            }));
            wait(300).await;
            step(cx, Box::new(|workspace, _, cx| {
                let this = workspace.read(cx);
                assert_eq!(this.templates.len(), 1);
                assert!(this.template_error.is_none(), "{:?}", this.template_error);
                eprintln!(
                    "tervy-templates-smoke PASS save=true palette=true placeholder_dialog=true multiline_not_run=true multiline_refused_without_bracketed_paste=true no_return=true escape=true delete_confirm=true"
                );
                cx.quit();
            }));
        }));
    }
}
