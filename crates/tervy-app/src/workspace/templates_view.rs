//! Library → Templates and Cmd-P "Insert Template". A template is text with
//! optional {{placeholders}}; inserting asks for each value, then types the
//! result at the prompt of the session you were in, without pressing Return.
use super::*;
use gpui_kit::assets::IconName as AssetIconName;
use gpui_kit::base::Disableable;
use tervy_core::templates::{self, Template};

/// The placeholder dialog for one insertion.
pub(super) struct TemplateFill {
    pub(super) template: Template,
    pub(super) target: SessionId,
    pub(super) inputs: Vec<(String, Entity<InputState>)>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub(super) fn open_templates(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.templates_open = true;
        self.todos_open = false;
        self.notes_open = false;
        self.skills_open = false;
        self.meetings_open = false;
        self.palette_open = false;
        self.template_error = None;
        self.core.send(CoreCommand::ListTemplates);
        self.update_visibility(window, cx);
        cx.notify();
        true
    }

    fn template_is_dirty(&self, cx: &Context<Self>) -> bool {
        let name = self.template_name_input.read(cx).value();
        let body = self.template_body_input.read(cx).value();
        match self.template_editing.as_ref() {
            None => false,
            Some(None) => !name.trim().is_empty() || !body.trim().is_empty(),
            Some(Some(id)) => self.templates.iter().find(|t| &t.id == id).is_none_or(|t| {
                name.trim() != t.name || body.as_ref() != t.body || self.template_scope != t.project
            }),
        }
    }

    pub(super) fn edit_template(
        &mut self,
        template: Option<Template>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.template_is_dirty(cx) {
            self.template_error = Some("Save or discard your changes first".into());
            cx.notify();
            return;
        }
        let (name, body) = template
            .as_ref()
            .map_or((String::new(), String::new()), |t| {
                (t.name.clone(), t.body.clone())
            });
        self.template_scope = template.as_ref().and_then(|t| t.project.clone());
        self.template_editing = Some(template.map(|t| t.id));
        self.template_confirm_delete = false;
        self.template_error = None;
        self.template_name_input
            .update(cx, |input, cx| input.set_value(name, window, cx));
        self.template_body_input
            .update(cx, |input, cx| input.set_value(body, window, cx));
        self.template_name_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    pub(super) fn save_template(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.template_editing.clone() else {
            return;
        };
        let revision = editing
            .as_ref()
            .and_then(|id| self.templates.iter().find(|t| &t.id == id))
            .map(|t| t.revision);
        self.template_saving = true;
        self.template_error = None;
        self.core.send(CoreCommand::WriteTemplate(templates::Write {
            id: editing,
            project: self.template_scope.clone(),
            name: self.template_name_input.read(cx).value().trim().to_string(),
            body: self.template_body_input.read(cx).value().to_string(),
            expected_revision: revision,
        }));
        cx.notify();
    }

    pub(super) fn close_template_editor(&mut self, cx: &mut Context<Self>) {
        self.template_editing = None;
        self.template_confirm_delete = false;
        self.template_error = None;
        cx.notify();
    }

    pub(super) fn delete_template(&mut self, cx: &mut Context<Self>) {
        let Some(Some(id)) = self.template_editing.clone() else {
            return;
        };
        let Some(revision) = self
            .templates
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.revision)
        else {
            return;
        };
        if !self.template_confirm_delete {
            self.template_confirm_delete = true;
            cx.notify();
            return;
        }
        self.template_editing = None;
        self.template_confirm_delete = false;
        self.core.send(CoreCommand::DeleteTemplate { id, revision });
        cx.notify();
    }

    pub(super) fn template_event(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            CoreEvent::TemplatesListed(items) => {
                self.templates = items;
                if let Some(Some(id)) = &self.template_editing
                    && !self.templates.iter().any(|t| &t.id == id)
                {
                    self.template_editing = None;
                }
            }
            CoreEvent::TemplateSaved(template) => {
                if self.template_saving {
                    self.template_saving = false;
                    self.templates.retain(|t| t.id != template.id);
                    self.templates.push(template.clone());
                    // Reopen it as saved, so further edits use its revision.
                    self.template_editing = None;
                    self.edit_template(Some(template), window, cx);
                }
            }
            CoreEvent::TemplateError(error) => {
                self.template_saving = false;
                self.template_error = Some(error);
            }
            _ => {}
        }
        cx.notify();
    }

    /// Palette entries: global templates and the active project's, with the
    /// scope added when two share a name.
    pub(super) fn palette_template_entries(&self) -> Vec<(String, String)> {
        let templates = self.palette_templates();
        templates
            .iter()
            .map(|template| {
                let shared = templates
                    .iter()
                    .filter(|other| other.name == template.name)
                    .count()
                    > 1;
                let label = if !shared {
                    format!("Insert Template: {}", template.name)
                } else if template.project.is_some() {
                    format!("Insert Template: {} (this project)", template.name)
                } else {
                    format!("Insert Template: {} (all projects)", template.name)
                };
                (label, template.id.clone())
            })
            .collect()
    }

    /// Templates for the palette: global ones and the active project's.
    pub(super) fn palette_templates(&self) -> Vec<&Template> {
        let Some(project) = self.active_project.as_deref() else {
            return vec![];
        };
        self.templates
            .iter()
            .filter(|t| t.visible_in(project))
            .collect()
    }

    /// Insert into the session you were in: the focused side pane, or the
    /// active tab. Placeholders are asked for first.
    pub(super) fn insert_template(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(template) = self.templates.iter().find(|t| t.id == id).cloned() else {
            return;
        };
        // The pane that had focus when the palette opened, else the side
        // pane you last opened, else the active tab; never a hidden one.
        let visible = self.visible_ids();
        let Some(target) = self
            .palette_target
            .take()
            .or(self.side_focus)
            .or_else(|| self.active())
            .filter(|id| visible.contains(id))
        else {
            self.error = Some("Open a terminal or agent to insert a template into".into());
            cx.notify();
            return;
        };
        let names = template.placeholders();
        if names.is_empty() {
            self.finish_template(template.body.clone(), target, window, cx);
            return;
        }
        let mut inputs = Vec::new();
        let mut subscriptions = Vec::new();
        let count = names.len();
        for (index, name) in names.into_iter().enumerate() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(name.clone()));
            // Return moves to the next value; only the last one inserts, so a
            // half-filled template is never typed into the session.
            subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |this, _, event, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        if index + 1 < count {
                            this.focus_template_field(index + 1, window, cx);
                        } else {
                            this.confirm_template_fill(window, cx);
                        }
                    }
                },
            ));
            inputs.push((name, input));
        }
        inputs[0].1.update(cx, |input, cx| input.focus(window, cx));
        self.template_fill = Some(TemplateFill {
            template,
            target,
            inputs,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    fn focus_template_field(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, input)) = self
            .template_fill
            .as_ref()
            .and_then(|fill| fill.inputs.get(index))
        {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    pub(super) fn confirm_template_fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(fill) = self.template_fill.take() else {
            return;
        };
        let values: Vec<(String, String)> = fill
            .inputs
            .iter()
            .map(|(name, input)| (name.clone(), input.read(cx).value().to_string()))
            .collect();
        let text = templates::fill(&fill.template.body, &values);
        self.finish_template(text, fill.target, window, cx);
    }

    pub(super) fn cancel_template_fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.template_fill = None;
        self.restore_focus(window, cx);
        cx.notify();
    }

    fn finish_template(
        &mut self,
        text: String,
        target: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.tabs.get(&target).map(|tab| tab.view.clone()) else {
            return;
        };
        // A final newline would make one line count as multi-line.
        let text = text.trim_end_matches(['\n', '\r']).to_owned();
        match view.update(cx, |view, _| view.insert_text(&text)) {
            Ok(()) => {
                self.error = None;
                view.update(cx, |view, cx| view.focus.focus(window, cx));
            }
            Err(problem) => self.error = Some(problem.into()),
        }
        cx.notify();
    }

    pub(super) fn template_fill_dialog(&self, cx: &Context<Self>) -> Option<Div> {
        let fill = self.template_fill.as_ref()?;
        let theme = cx.theme();
        let target = self
            .tabs
            .get(&fill.target)
            .map_or_else(String::new, |tab| tab.info.name.clone());
        let mut fields = v_flex().gap_3();
        for (name, input) in &fill.inputs {
            fields = fields.child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().font_semibold().child(name.clone()))
                    .child(modal_input(input, "Placeholder value")),
            );
        }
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
                        .child(div().font_semibold().child(fill.template.name.clone()))
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(format!(
                                    "Fill in the placeholders. The text is typed into {target} without pressing Return."
                                )),
                        )
                        .child(fields)
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_end()
                                .child(
                                    Button::new("cancel-template-fill")
                                        .small()
                                        .ghost()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.cancel_template_fill(window, cx)
                                        })),
                                )
                                .child(
                                    Button::new("insert-template-fill")
                                        .small()
                                        .primary()
                                        .label("Insert")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm_template_fill(window, cx)
                                        })),
                                ),
                        ),
                ),
        )
    }

    pub(super) fn templates_content(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let project_name = |id: &Option<String>| match id {
            None => "All projects".to_string(),
            Some(id) => self
                .projects
                .iter()
                .find(|p| &p.id == id)
                .map_or_else(|| format!("Removed project {id}"), |p| p.name.clone()),
        };
        let mut panel = v_flex()
            .id("templates-content-scroll")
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
                            .child(div().text_lg().font_semibold().child("Templates"))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                "Reusable prompts. Insert one into the open terminal or agent with Cmd-P → Insert Template. Write {{name}} for a value to fill in each time.",
                            )),
                    )
                    .child(
                        Button::new("new-template")
                            .small()
                            .primary()
                            .icon(IconName::Plus)
                            .label("New")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.edit_template(None, window, cx)
                            })),
                    ),
            );
        if let Some(error) = &self.template_error {
            panel = panel.child(
                div()
                    .text_sm()
                    .text_color(theme.danger)
                    .child(error.clone()),
            );
        }
        if let Some(editing) = &self.template_editing {
            let dirty = self.template_is_dirty(cx);
            let body = self.template_body_input.read(cx).value().to_string();
            let names = templates::placeholders(&body);
            let workspace = cx.weak_entity();
            let scopes: Vec<(Option<String>, String)> =
                std::iter::once((None, "All projects".to_string()))
                    .chain(
                        self.projects
                            .iter()
                            .map(|p| (Some(p.id.clone()), p.name.clone())),
                    )
                    .collect();
            panel = panel.child(
                v_flex()
                    .gap_3()
                    .p_4()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted)
                    .child(
                        h_flex()
                            .justify_between()
                            .gap_2()
                            .child(div().text_sm().font_semibold().child(if editing.is_some() {
                                "Edit template"
                            } else {
                                "New template"
                            }))
                            .child(
                                Button::new("template-scope")
                                    .small()
                                    .outline()
                                    .label(project_name(&self.template_scope))
                                    .tooltip("Where this template is offered")
                                    .dropdown_menu(move |mut menu, _, _| {
                                        for (scope, label) in &scopes {
                                            let workspace = workspace.clone();
                                            let scope = scope.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(label.clone()).on_click(
                                                    move |_, _, cx| {
                                                        let _ = workspace.update(cx, |this, cx| {
                                                            this.template_scope = scope.clone();
                                                            cx.notify();
                                                        });
                                                    },
                                                ),
                                            );
                                        }
                                        menu
                                    }),
                            ),
                    )
                    .child(modal_input(&self.template_name_input, "Template name"))
                    .child(Textarea::new(&self.template_body_input).aria_label("Template text"))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        if names.is_empty() {
                            "No placeholders. Write {{name}} to ask for a value when inserting."
                                .to_string()
                        } else {
                            format!("Asks for: {}", names.join(", "))
                        },
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("save-template")
                                    .small()
                                    .primary()
                                    .label(if self.template_saving {
                                        "Saving…"
                                    } else {
                                        "Save"
                                    })
                                    .disabled(self.template_saving || !dirty)
                                    .on_click(cx.listener(|this, _, _, cx| this.save_template(cx))),
                            )
                            .child(
                                Button::new("close-template")
                                    .small()
                                    .ghost()
                                    .label(if dirty { "Discard" } else { "Close" })
                                    .disabled(self.template_saving)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.close_template_editor(cx)
                                        }),
                                    ),
                            )
                            .when(editing.is_some(), |row| {
                                row.child(
                                    Button::new("delete-template")
                                        .small()
                                        .ghost()
                                        .icon(AssetIconName::Trash)
                                        .label(if self.template_confirm_delete {
                                            "Confirm delete"
                                        } else {
                                            "Delete"
                                        })
                                        .disabled(self.template_saving)
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.delete_template(cx)),
                                        ),
                                )
                            }),
                    ),
            );
        }
        if self.templates.is_empty() {
            return panel
                .child(
                    v_flex()
                        .p_6()
                        .gap_2()
                        .rounded_lg()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.muted)
                        .child(div().text_sm().font_semibold().child("No templates yet"))
                        .child(div().text_sm().text_color(theme.muted_foreground).child(
                            "Save prompts you type often, such as “Review {{file}} for {{concern}}”.",
                        )),
                )
                .into_any_element();
        }
        let mut last_scope: Option<Option<String>> = None;
        for template in &self.templates {
            if last_scope.as_ref() != Some(&template.project) {
                last_scope = Some(template.project.clone());
                panel = panel.child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .child(project_name(&template.project).to_uppercase()),
                );
            }
            let selected = self.template_editing.as_ref() == Some(&Some(template.id.clone()));
            let item = template.clone();
            let names = template.placeholders();
            panel = panel.child(
                h_flex()
                    .id(SharedString::from(format!("template-row-{}", template.id)))
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |row| row.bg(theme.accent))
                    .hover(|style| style.bg(theme.accent))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.edit_template(Some(item.clone()), window, cx)
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .child(template.name.clone()),
                    )
                    .when(!names.is_empty(), |row| {
                        row.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(names.join(", ")),
                        )
                    }),
            );
        }
        panel.into_any_element()
    }
}
