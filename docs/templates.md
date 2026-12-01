# Prompt templates

**Library → Templates** keeps prompts you type often, such as
“Review {{file}} for {{concern}} and list the fixes”. Insert one into the open
terminal or agent instead of retyping it.

## Make a template

Click **New**, give it a name, and write the text. Write `{{name}}` wherever a
value should be filled in each time: letters, digits, spaces, `_` and `-`, up
to 40 characters. Anything else in double braces (code, JSON) is left as
written. The editor lists the placeholders it found. Choose where the template
is offered with the scope button: **All projects**, or one project. Templates
hold up to 8 KiB of text; Tervy keeps up to 200.

## Insert one

With a terminal or agent on screen, press **Cmd-P** and choose
**Insert Template: …**. Tervy offers templates for all projects and for the
active project (a project template and an all-projects template with the
same name are labelled by scope). If the template has placeholders, a dialog
asks for each value: Return or Tab moves to the next one, Return in the last
inserts, Esc cancels. The text is typed, without a final newline, at the prompt
of the pane you were typing in when you pressed Cmd-P (the agent or its side
conversation), without pressing Return, so you can review it before sending.

Multi-line text is only inserted into programs that accept a paste as one
block (bracketed paste), such as Claude Code, Codex and zsh. Anywhere else each
line would run as its own command, so Tervy refuses and says why.

## Agents

Agents launched in Tervy can read your templates through `tervy_local` MCP,
including read-only side conversations. They see templates for all projects
and for their own project. They cannot create or change templates.

| MCP tool | Arguments | Result |
| --- | --- | --- |
| `list_templates` | Optional `query` (name and text) | id, name, scope, placeholder names, revision |
| `read_template` | `id` | The same, plus the text |

Templates are stored in `state.db` (schema 8) and included in offline backups.
