//! Native Library → Todos probe against the real supervisor and an
//! in-memory store: `TERVY_PERF_LAYOUT=todos TERVY_PERF_SCENARIO=library`.
use super::*;
use std::time::Duration;
use tervy_core::todos::Status;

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

impl Workspace {
    pub(super) fn smoke_todos(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.resize(size(px(1100.), px(800.)));
        self._tasks.push(cx.spawn_in(window, async move |view, cx| {
            let executor = cx.background_executor().clone();
            let wait = |ms| executor.timer(Duration::from_millis(ms));
            let step = |cx: &mut AsyncWindowContext, f: Step| {
                let workspace = view.upgrade().expect("workspace alive");
                cx.update(|window, cx| f(&workspace, window, cx)).is_ok()
            };
            let schema_id = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
            for _ in 0..50 {
                let ready = view
                    .update(cx, |this, _| !this.projects.is_empty())
                    .unwrap_or(false);
                if ready {
                    break;
                }
                wait(100).await;
            }
            step(cx, Box::new(|workspace, window, cx| {
                workspace.update(cx, |this, cx| {
                    assert!(!this.projects.is_empty(), "no configured project");
                    this.click_sidebar_row(SidebarRow::Todos, window, cx);
                    assert!(this.todos_open);
                });
            }));
            wait(200).await;
            // Typing goes to the focused "new todo" input; Return adds it.
            step(cx, Box::new(|workspace, window, cx| {
                let input = workspace.read(cx).todo_new_input.clone();
                assert!(input.read(cx).focus_handle(cx).is_focused(window), "new todo input focused");
                type_text(window, cx, "write schema");
                key(window, cx, "enter");
            }));
            wait(400).await;
            step(cx, Box::new(|workspace, window, cx| {
                let this = workspace.read(cx);
                assert_eq!(this.todo_items.len(), 1, "added with Return");
                assert_eq!(this.todo_new_input.read(cx).value().as_ref(), "", "input cleared");
                type_text(window, cx, "build api");
                key(window, cx, "enter");
            }));
            wait(400).await;
            step(cx, Box::new(|workspace, _, cx| {
                workspace.update(cx, |this, cx| {
                    assert_eq!(this.todo_items.len(), 2);
                    let schema = this.todo_items.iter().find(|t| t.title == "write schema").unwrap().id.clone();
                    this.select_todo(schema, cx);
                });
            }));
            wait(300).await;
            step(cx, Box::new(|workspace, _, cx| {
                workspace.update(cx, |this, cx| {
                    assert_eq!(this.todo_loaded.as_ref().unwrap().title, "write schema");
                    this.update_todo(
                        tervy_core::todos::Write {
                            status: Some(Status::InProgress),
                            ..Default::default()
                        },
                        cx,
                    );
                });
            }));
            wait(300).await;
            // Comment with Return in the comment field.
            step(cx, Box::new(|workspace, window, cx| {
                let this = workspace.read(cx);
                assert_eq!(this.todo_loaded.as_ref().unwrap().status, Status::InProgress);
                assert_eq!(this.todo_items[0].status, Status::InProgress, "list refreshed, open work first");
                let comment = this.todo_comment_input.clone();
                comment.update(cx, |input, cx| input.focus(window, cx));
                type_text(window, cx, "started");
                key(window, cx, "enter");
            }));
            wait(300).await;
            step(cx, Box::new(|workspace, window, cx| {
                workspace.update(cx, |this, cx| {
                    let todo = this.todo_loaded.as_ref().unwrap();
                    assert_eq!(todo.comments.len(), 1);
                    assert_eq!(todo.comments[0].author, "You");
                    assert_eq!(this.todo_comment_input.read(cx).value().as_ref(), "");
                    // Edit the title; Save appears only while dirty.
                    this.todo_title_input
                        .update(cx, |input, cx| input.set_value("Write schema v2", window, cx));
                    assert!(this.todo_is_dirty(cx));
                    this.save_todo_text(cx);
                });
            }));
            wait(300).await;
            // A draft survives everything except your own Save or Discard.
            step(cx, Box::new(|workspace, window, cx| {
                workspace.update(cx, |this, cx| {
                    assert_eq!(this.todo_loaded.as_ref().unwrap().title, "Write schema v2");
                    this.todo_body_input
                        .update(cx, |input, cx| input.set_value("my draft", window, cx));
                    this.update_todo(
                        tervy_core::todos::Write {
                            status: Some(Status::Todo),
                            ..Default::default()
                        },
                        cx,
                    );
                });
            }));
            wait(300).await;
            let body = |this: &Workspace, cx: &App| this.todo_body_input.read(cx).value().to_string();
            step(cx, Box::new(move |workspace, window, cx| {
                workspace.update(cx, |this, cx| {
                    assert_eq!(body(this, cx), "my draft", "status click kept the draft");
                    assert_eq!(this.todo_loaded.as_ref().unwrap().status, Status::Todo);
                    assert!(this.todo_error.is_none(), "{:?}", this.todo_error);
                    // Re-clicking the open row does not reload over the draft.
                    let id = this.todo_selected.clone().unwrap();
                    this.select_todo(id, cx);
                });
                let comment = workspace.read(cx).todo_comment_input.clone();
                comment.update(cx, |input, cx| input.set_value("own comment", window, cx));
            }));
            wait(300).await;
            step(cx, Box::new(move |workspace, _, cx| {
                workspace.update(cx, |this, cx| {
                    assert_eq!(body(this, cx), "my draft", "re-click kept the draft");
                    this.comment_on_todo(cx);
                });
            }));
            wait(300).await;
            step(cx, Box::new(move |workspace, _, cx| {
                workspace.update(cx, |this, cx| {
                    assert_eq!(body(this, cx), "my draft", "own comment kept the draft");
                    assert!(this.todo_error.is_none(), "own comment is not a conflict");
                    assert_eq!(this.todo_loaded.as_ref().unwrap().comments.len(), 2);
                    // An agent rewrites the title meanwhile: a real conflict.
                    let todo = this.todo_loaded.as_ref().unwrap();
                    this.core.send(CoreCommand::WriteTodo {
                        project: this.todo_project().unwrap(),
                        write: tervy_core::todos::Write {
                            id: Some(todo.id.clone()),
                            expected_revision: Some(todo.revision),
                            title: Some("Agent title".into()),
                            ..Default::default()
                        },
                    });
                });
            }));
            wait(300).await;
            step(cx, Box::new(move |workspace, _, cx| {
                workspace.update(cx, |this, cx| {
                    assert_eq!(body(this, cx), "my draft", "conflict kept the draft");
                    assert!(this.todo_error.as_deref().is_some_and(|e| e.contains("changed")));
                    // Another project becomes active: the draft pins the view.
                    this.projects.push(Project {
                        id: "other".into(),
                        name: "Other".into(),
                        path: std::env::temp_dir(),
                        processes: vec![],
                        terminals: vec![],
                        agents: Default::default(),
                    });
                    let pinned = this.todo_project();
                    this.active_project = Some("other".into());
                    this.follow_todo_project(cx);
                    assert_eq!(this.todo_project(), pinned);
                    assert_eq!(body(this, cx), "my draft");
                    this.discard_todo_text(cx);
                });
            }));
            wait(300).await;
            step(cx, Box::new(move |workspace, window, cx| {
                workspace.update(cx, |this, cx| {
                    assert_eq!(this.todo_title_input.read(cx).value().as_ref(), "Agent title", "discard loads the new version");
                    assert_eq!(body(this, cx), "");
                    assert!(this.todo_error.is_none() && !this.todo_is_dirty(cx));
                    // Saving works again on the fresh revision.
                    this.todo_title_input
                        .update(cx, |input, cx| input.set_value("Write schema v2", window, cx));
                    this.save_todo_text(cx);
                });
            }));
            wait(300).await;
            let saved_id = schema_id.clone();
            step(cx, Box::new(move |workspace, _, cx| {
                workspace.update(cx, |this, cx| {
                    assert_eq!(this.todo_loaded.as_ref().unwrap().title, "Write schema v2");
                    assert!(!this.todo_is_dirty(cx));
                    let schema = this.todo_loaded.as_ref().unwrap().id.clone();
                    let api = this.todo_items.iter().find(|t| t.title == "build api").unwrap().id.clone();
                    this.select_todo(api, cx);
                    *saved_id.borrow_mut() = schema;
                });
            }));
            wait(300).await;
            let blocker_id = schema_id.clone();
            step(cx, Box::new(move |workspace, _, cx| {
                workspace.update(cx, |this, cx| {
                    let schema = blocker_id.borrow().clone();
                    this.set_todo_blockers(vec![schema], cx);
                });
            }));
            wait(300).await;
            step(cx, Box::new(|workspace, _, cx| {
                workspace.update(cx, |this, cx| {
                    let api = this.todo_loaded.as_ref().unwrap();
                    assert_eq!(api.open_blockers.len(), 1, "waits on the open schema todo");
                    let row = this.todo_items.iter().find(|t| t.id == api.id).unwrap();
                    assert!(!row.ready());
                    // Delete needs a second click.
                    this.delete_todo(cx);
                    assert!(this.todo_confirm_delete);
                    this.delete_todo(cx);
                });
            }));
            wait(300).await;
            step(cx, Box::new(|workspace, _, cx| {
                let this = workspace.read(cx);
                assert!(this.todo_loaded.is_none(), "deleted todo closed");
                assert_eq!(this.todo_items.len(), 1);
                assert!(this.todo_error.is_none(), "{:?}", this.todo_error);
                eprintln!(
                    "tervy-todos-smoke PASS add_with_return=true status=true comment=true edit_save=true blockers=true delete_confirm=true"
                );
                cx.quit();
            }));
        }));
    }
}
