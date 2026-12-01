//! Library → Todos: the active project's todos, shared with its agents
//! through Tervy MCP. Status and blocker changes save at once; title and
//! description save explicitly, so an agent's edit never clobbers a draft.
use super::*;
use gpui_kit::assets::IconName as AssetIconName;
use gpui_kit::base::Disableable;
use tervy_core::todos::{self, Status};

impl Workspace {
    /// The project the Todos view shows; follows the active project until
    /// you pick another.
    pub(super) fn todo_project(&self) -> Option<String> {
        self.todo_project
            .clone()
            .filter(|id| self.projects.iter().any(|project| &project.id == id))
            .or_else(|| self.active_project.clone())
            .or_else(|| self.projects.first().map(|project| project.id.clone()))
    }

    pub(super) fn open_todos(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.todos_open = true;
        self.templates_open = false;
        self.notes_open = false;
        self.skills_open = false;
        self.meetings_open = false;
        self.palette_open = false;
        self.todo_error = None;
        self.refresh_todos();
        self.update_visibility(window, cx);
        self.todo_new_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
        true
    }

    pub(super) fn refresh_todos(&mut self) {
        self.todo_listed = self.todo_project();
        if let Some(project) = self.todo_listed.clone() {
            self.core.send(CoreCommand::ListTodos { project });
        }
    }

    /// The shown project follows the active one; reload when it moved, so
    /// the list and the sidebar count never show another project's todos.
    /// An unsaved draft pins the view to its project instead.
    pub(super) fn follow_todo_project(&mut self, cx: &Context<Self>) {
        if self.todo_project() == self.todo_listed {
            return;
        }
        if self.todo_is_dirty(cx) {
            self.todo_project = self.todo_listed.clone();
            return;
        }
        self.todo_items.clear();
        self.todo_selected = None;
        self.todo_loaded = None;
        self.refresh_todos();
    }

    fn switch_todo_project(&mut self, project: String, cx: &mut Context<Self>) {
        if self.todo_is_dirty(cx) {
            self.todo_error = Some("Save or discard your changes first".into());
            cx.notify();
            return;
        }
        self.todo_project = Some(project);
        self.todo_items.clear();
        self.todo_selected = None;
        self.todo_loaded = None;
        self.todo_error = None;
        self.refresh_todos();
        cx.notify();
    }

    pub(super) fn todo_is_dirty(&self, cx: &Context<Self>) -> bool {
        self.todo_loaded.as_ref().is_some_and(|todo| {
            self.todo_title_input.read(cx).value().trim() != todo.title
                || self.todo_body_input.read(cx).value().as_ref() != todo.body
        })
    }

    pub(super) fn add_todo(&mut self, cx: &mut Context<Self>) {
        let title = self.todo_new_input.read(cx).value().trim().to_string();
        let Some(project) = self.todo_project() else {
            return;
        };
        if title.is_empty() {
            return;
        }
        self.todo_adding = true;
        self.core.send(CoreCommand::WriteTodo {
            project,
            write: todos::Write {
                title: Some(title),
                ..Default::default()
            },
        });
    }

    pub(super) fn select_todo(&mut self, id: String, cx: &mut Context<Self>) {
        if self.todo_selected.as_ref() == Some(&id) && self.todo_loaded.is_some() {
            return;
        }
        if self.todo_is_dirty(cx) {
            self.todo_error = Some("Save or discard your changes first".into());
            cx.notify();
            return;
        }
        let Some(project) = self.todo_project() else {
            return;
        };
        self.todo_selected = Some(id.clone());
        self.todo_loaded = None;
        self.todo_confirm_delete = false;
        self.todo_error = None;
        self.core.send(CoreCommand::ReadTodo { project, id });
        cx.notify();
    }

    pub(super) fn load_todo(
        &mut self,
        todo: todos::Todo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.todo_title_input.update(cx, |input, cx| {
            input.set_value(todo.title.clone(), window, cx)
        });
        self.todo_body_input.update(cx, |input, cx| {
            input.set_value(todo.body.clone(), window, cx)
        });
        self.todo_selected = Some(todo.id.clone());
        self.todo_loaded = Some(todo);
        cx.notify();
    }

    /// Save fields of the open todo against the revision it was loaded at.
    pub(super) fn update_todo(&mut self, write: todos::Write, cx: &mut Context<Self>) {
        let (Some(project), Some(todo)) = (self.todo_project(), self.todo_loaded.as_ref()) else {
            return;
        };
        self.todo_saving = true;
        self.todo_error = None;
        self.core.send(CoreCommand::WriteTodo {
            project,
            write: todos::Write {
                id: Some(todo.id.clone()),
                expected_revision: Some(todo.revision),
                ..write
            },
        });
        cx.notify();
    }

    pub(super) fn save_todo_text(&mut self, cx: &mut Context<Self>) {
        self.todo_saving_text = true;
        let title = self.todo_title_input.read(cx).value().trim().to_string();
        let body = self.todo_body_input.read(cx).value().to_string();
        self.update_todo(
            todos::Write {
                title: Some(title),
                body: Some(body),
                ..Default::default()
            },
            cx,
        );
    }

    /// Drop the draft and load the stored todo fresh, which also picks up a
    /// newer revision after a conflict.
    pub(super) fn discard_todo_text(&mut self, cx: &mut Context<Self>) {
        let (Some(project), Some(id)) = (self.todo_project(), self.todo_selected.clone()) else {
            return;
        };
        self.todo_discarding = true;
        self.core.send(CoreCommand::ReadTodo { project, id });
        cx.notify();
    }

    /// Take a newer copy of the open todo without losing a draft: inputs
    /// reload only when there is no draft (or `reload`); otherwise the
    /// revision and other fields are adopted when the stored text is
    /// unchanged, and a real conflict keeps the draft and warns.
    fn adopt_todo(
        &mut self,
        todo: todos::Todo,
        reload: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text_changed = self
            .todo_loaded
            .as_ref()
            .is_none_or(|loaded| loaded.title != todo.title || loaded.body != todo.body);
        if reload || !self.todo_is_dirty(cx) {
            self.load_todo(todo, window, cx);
        } else if !text_changed {
            self.todo_loaded = Some(todo);
        } else {
            self.todo_error = Some(
                "This todo's title or description changed while you were editing. Copy your draft, then Discard to load the new version."
                    .into(),
            );
        }
    }

    pub(super) fn set_todo_blockers(&mut self, blockers: Vec<String>, cx: &mut Context<Self>) {
        self.update_todo(
            todos::Write {
                blocked_by: Some(blockers),
                ..Default::default()
            },
            cx,
        );
    }

    pub(super) fn comment_on_todo(&mut self, cx: &mut Context<Self>) {
        let body = self.todo_comment_input.read(cx).value().trim().to_string();
        let (Some(project), Some(id)) = (self.todo_project(), self.todo_selected.clone()) else {
            return;
        };
        if body.is_empty() {
            return;
        }
        self.todo_commenting = true;
        self.core
            .send(CoreCommand::CommentTodo { project, id, body });
    }

    pub(super) fn delete_todo(&mut self, cx: &mut Context<Self>) {
        let (Some(project), Some(todo)) = (self.todo_project(), self.todo_loaded.as_ref()) else {
            return;
        };
        if !self.todo_confirm_delete {
            self.todo_confirm_delete = true;
            cx.notify();
            return;
        }
        self.todo_confirm_delete = false;
        self.core.send(CoreCommand::DeleteTodo {
            project,
            id: todo.id.clone(),
            revision: todo.revision,
        });
    }

    /// Core events for todos; any other event is handed back unchanged.
    pub(super) fn todo_event(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<CoreEvent> {
        let current = self.todo_project();
        match event {
            CoreEvent::TodosListed { project, items } => {
                if Some(&project) == current.as_ref() {
                    self.todo_items = items;
                }
            }
            CoreEvent::TodoRead { project, id, todo } => {
                if Some(&project) == current.as_ref() && self.todo_selected.as_ref() == Some(&id) {
                    let discard = std::mem::take(&mut self.todo_discarding);
                    match todo {
                        Some(todo) => {
                            if discard {
                                self.todo_error = None;
                            }
                            self.adopt_todo(todo, discard, window, cx);
                        }
                        None => {
                            self.todo_selected = None;
                            self.todo_loaded = None;
                            self.todo_error = Some("That todo no longer exists".into());
                        }
                    }
                }
            }
            CoreEvent::TodoSaved { todo, from_ui } => {
                if from_ui && self.todo_adding && self.todo_selected.as_ref() != Some(&todo.id) {
                    self.todo_adding = false;
                    self.todo_new_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                }
                if from_ui && self.todo_commenting {
                    self.todo_commenting = false;
                    self.todo_comment_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                }
                if self.todo_selected.as_ref() == Some(&todo.id) {
                    if from_ui {
                        self.todo_saving = false;
                    }
                    // Only your own text save replaces what is in the inputs.
                    let text_saved = from_ui && std::mem::take(&mut self.todo_saving_text);
                    self.adopt_todo(todo, text_saved, window, cx);
                }
            }
            CoreEvent::TodoDeleted { project, id } => {
                if Some(&project) == current.as_ref() && self.todo_selected.as_ref() == Some(&id) {
                    self.todo_selected = None;
                    self.todo_loaded = None;
                }
            }
            CoreEvent::TodoError(error) => {
                self.todo_saving = false;
                self.todo_saving_text = false;
                self.todo_discarding = false;
                self.todo_adding = false;
                self.todo_commenting = false;
                self.todo_error = Some(error);
            }
            other => return Some(other),
        }
        cx.notify();
        None
    }

    fn status_color(status: Status, theme: &Theme) -> Hsla {
        match status {
            Status::InProgress => theme.primary,
            Status::Todo => theme.foreground,
            Status::Blocked => theme.warning,
            Status::Done => theme.muted_foreground,
        }
    }

    pub(super) fn todos_content(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let project = self.todo_project();
        let project_name = project
            .as_ref()
            .and_then(|id| self.projects.iter().find(|p| &p.id == id))
            .map_or("No project".to_string(), |p| p.name.clone());
        let titles: BTreeMap<&str, &str> = self
            .todo_items
            .iter()
            .map(|item| (item.id.as_str(), item.title.as_str()))
            .collect();
        let workspace = cx.weak_entity();
        let projects: Vec<(String, String)> = self
            .projects
            .iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();
        let mut panel = v_flex()
            .id("todos-content-scroll")
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .p_5()
            .gap_4()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        v_flex()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_lg().font_semibold().child("Todos"))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                "Shared with this project's agents: they can add, update and comment through Tervy's MCP tools.",
                            )),
                    )
                    .child(
                        Button::new("todo-project")
                            .small()
                            .outline()
                            .label(project_name)
                            .tooltip("Project")
                            .dropdown_menu(move |mut menu, _, _| {
                                for (id, name) in &projects {
                                    let workspace = workspace.clone();
                                    let id = id.clone();
                                    menu = menu.item(PopupMenuItem::new(name.clone()).on_click(
                                        move |_, _, cx| {
                                            let _ = workspace.update(cx, |this, cx| {
                                                this.switch_todo_project(id.clone(), cx)
                                            });
                                        },
                                    ));
                                }
                                menu
                            }),
                    ),
            );
        if project.is_none() {
            return panel
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Add a project to keep todos for it."),
                )
                .into_any_element();
        }
        panel = panel.child(
            h_flex()
                .gap_2()
                .child(
                    modal_input(&self.todo_new_input, "New todo")
                        .flex_1()
                        .min_w_0(),
                )
                .child(
                    Button::new("add-todo")
                        .small()
                        .primary()
                        .icon(IconName::Plus)
                        .label("Add")
                        .disabled(self.todo_adding)
                        .on_click(cx.listener(|this, _, _, cx| this.add_todo(cx))),
                ),
        );
        if let Some(error) = &self.todo_error {
            panel = panel.child(
                div()
                    .text_sm()
                    .text_color(theme.danger)
                    .child(error.clone()),
            );
        }
        if let Some(todo) = &self.todo_loaded {
            panel = panel.child(self.todo_detail(todo, &titles, window, cx));
        }
        if self.todo_items.is_empty() {
            return panel
                .child(
                    v_flex()
                        .p_6()
                        .gap_2()
                        .rounded_lg()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.muted)
                        .child(div().text_sm().font_semibold().child("No todos yet"))
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("Add one above, or ask an agent to plan its work here."),
                        ),
                )
                .into_any_element();
        }
        for status in Status::ALL {
            let items: Vec<_> = self
                .todo_items
                .iter()
                .filter(|item| item.status == status)
                .collect();
            if items.is_empty() {
                continue;
            }
            let mut section = v_flex().gap_1().child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{} · {}",
                        status.label().to_uppercase(),
                        items.len()
                    )),
            );
            for item in items {
                let id = item.id.clone();
                let selected = self.todo_selected.as_ref() == Some(&item.id);
                let waiting = item.open_blockers.len();
                section = section.child(
                    h_flex()
                        .id(SharedString::from(format!("todo-row-{}", item.id)))
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .when(selected, |row| row.bg(theme.accent))
                        .hover(|style| style.bg(theme.accent))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.select_todo(id.clone(), cx)),
                        )
                        .child(
                            div()
                                .size(px(8.))
                                .rounded_full()
                                .bg(Self::status_color(item.status, theme)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .when(item.status == Status::Done, |text| {
                                    text.line_through().text_color(theme.muted_foreground)
                                })
                                .child(item.title.clone()),
                        )
                        .when(waiting > 0, |row| {
                            row.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.warning)
                                    .child(format!("waiting on {waiting}")),
                            )
                        })
                        .when(item.comment_count > 0, |row| {
                            row.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("💬 {}", item.comment_count)),
                            )
                        }),
                );
            }
            panel = panel.child(section);
        }
        panel.into_any_element()
    }

    fn todo_detail(
        &self,
        todo: &todos::Todo,
        titles: &BTreeMap<&str, &str>,
        _window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let theme = cx.theme();
        let dirty = self.todo_is_dirty(cx);
        let busy = self.todo_saving;
        let mut statuses = h_flex().gap_1().flex_wrap();
        for status in [
            Status::Todo,
            Status::InProgress,
            Status::Blocked,
            Status::Done,
        ] {
            statuses = statuses.child(
                Button::new(SharedString::from(format!(
                    "todo-status-{}",
                    status.as_str()
                )))
                .xsmall()
                .when(todo.status == status, |button| button.primary())
                .when(todo.status != status, |button| button.outline())
                .label(status.label())
                .disabled(busy || todo.status == status)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.update_todo(
                        todos::Write {
                            status: Some(status),
                            ..Default::default()
                        },
                        cx,
                    )
                })),
            );
        }
        let mut blockers = h_flex().gap_1().flex_wrap().items_center().child(
            div()
                .text_xs()
                .font_semibold()
                .text_color(theme.muted_foreground)
                .child("WAITS ON"),
        );
        if todo.blocked_by.is_empty() {
            blockers = blockers.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("nothing"),
            );
        }
        for blocker in &todo.blocked_by {
            let open = todo.open_blockers.contains(blocker);
            let kept: Vec<String> = todo
                .blocked_by
                .iter()
                .filter(|b| *b != blocker)
                .cloned()
                .collect();
            blockers = blockers.child(
                Button::new(SharedString::from(format!("todo-blocker-{blocker}")))
                    .xsmall()
                    .outline()
                    .label(format!(
                        "{}{} ×",
                        if open { "" } else { "✓ " },
                        titles
                            .get(blocker.as_str())
                            .copied()
                            .unwrap_or("Unknown todo")
                    ))
                    .tooltip("Stop waiting on this todo")
                    .disabled(busy)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.set_todo_blockers(kept.clone(), cx)),
                    ),
            );
        }
        let candidates: Vec<(String, String)> = self
            .todo_items
            .iter()
            .filter(|item| {
                item.id != todo.id
                    && !todo.blocked_by.contains(&item.id)
                    && item.status != Status::Done
            })
            .map(|item| (item.id.clone(), item.title.clone()))
            .collect();
        if !candidates.is_empty() && todo.blocked_by.len() < todos::MAX_BLOCKERS {
            let workspace = cx.weak_entity();
            let current = todo.blocked_by.clone();
            blockers = blockers.child(
                Button::new("todo-add-blocker")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Plus)
                    .label("Wait on…")
                    .disabled(busy)
                    .dropdown_menu(move |mut menu, _, _| {
                        for (id, title) in &candidates {
                            let workspace = workspace.clone();
                            let mut next = current.clone();
                            next.push(id.clone());
                            menu = menu.item(PopupMenuItem::new(title.clone()).on_click(
                                move |_, _, cx| {
                                    let _ = workspace.update(cx, |this, cx| {
                                        this.set_todo_blockers(next.clone(), cx)
                                    });
                                },
                            ));
                        }
                        menu
                    }),
            );
        }
        let mut comments = v_flex().gap_2();
        for comment in &todo.comments {
            let when = Local
                .timestamp_opt(comment.created_at, 0)
                .single()
                .map_or_else(String::new, |time| time.format("%b %-d, %H:%M").to_string());
            comments = comments.child(
                v_flex()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(theme.background)
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{} · {when}", comment.author)),
                    )
                    .child(div().text_sm().child(comment.body.clone())),
            );
        }
        v_flex()
            .min_w_0()
            .gap_3()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.muted)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(statuses)
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("delete-todo")
                                    .xsmall()
                                    .ghost()
                                    .icon(AssetIconName::Trash)
                                    .label(if self.todo_confirm_delete {
                                        "Confirm delete"
                                    } else {
                                        "Delete"
                                    })
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.delete_todo(cx))),
                            )
                            .child(
                                Button::new("close-todo")
                                    .xsmall()
                                    .ghost()
                                    .label("Close")
                                    .disabled(dirty)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.todo_selected = None;
                                        this.todo_loaded = None;
                                        this.todo_confirm_delete = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                Input::new(&self.todo_title_input)
                    .aria_label("Todo title")
                    .disabled(busy),
            )
            .child(
                Textarea::new(&self.todo_body_input)
                    .aria_label("Todo description")
                    .disabled(busy),
            )
            .when(dirty, |detail| {
                detail.child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("save-todo")
                                .small()
                                .primary()
                                .label(if busy { "Saving…" } else { "Save" })
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| this.save_todo_text(cx))),
                        )
                        .child(
                            Button::new("discard-todo")
                                .small()
                                .ghost()
                                .label("Discard")
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| this.discard_todo_text(cx))),
                        ),
                )
            })
            .child(blockers)
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .child(format!("COMMENTS · {}", todo.comments.len())),
            )
            .child(comments)
            .child(modal_input(&self.todo_comment_input, "Add a comment"))
    }
}
