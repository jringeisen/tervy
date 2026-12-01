# Todos in the Library and Tervy MCP

**Library → Todos** is a task list for one project at a time, shared with the
agents you launch in that project. You can plan work for an agent, an agent can
break a job into steps and tick them off, and several agents can split work
without doing the same thing twice.

## In Tervy

- The view shows the active project's todos; pick another project from the
  button at the top right. The Library row shows how many todos are not done.
- Type a title in **Add a todo** and press Return. Click a todo to open it.
- **Status** buttons save at once: *To do*, *In progress*, *Blocked* (waiting
  on something outside the list, such as a person or a decision) and *Done*.
- **Waits on** lists todos that must be done first. Use **Wait on…** to add
  one and its button to remove it. Finished blockers show a ✓; the list shows
  “waiting on N” while any are open.
- Title and description save with **Save**. Status, blocker and comment changes
  (yours or an agent's) never touch an unsaved draft. If the title or
  description itself changes while you edit, Tervy keeps your draft and says
  so; **Discard** then loads the new version. While a draft is unsaved, the view
  stays on its project even if you switch to another one.
- Comments are signed (“You”, or the agent's name) and need no saving. An
  agent's comment does not notify you; you see it when you open the todo.
- **Delete** asks for a second click. Deleting a todo removes it from other
  todos' *Waits on* lists.

## MCP tools

| MCP tool | Arguments | Result |
| --- | --- | --- |
| `list_todos` | Optional `status` (`todo`, `in_progress`, `blocked`, `done`), `query`, `limit` (1–100, default 50), `offset` | Open work first: id, title, status, revision, `blocked_by`, `open_blockers`, comment count; plus `total` and `next_offset` |
| `read_todo` | `id` | The todo with description, blockers and its newest comments (about 24 KiB); `comments_omitted` counts older ones |
| `write_todo` | New: `title`, optional `body`, `status`, `blocked_by`. Update: `id`, `expected_revision`, and any fields to change | A short summary: id, title, status, new revision, blockers, comment count |
| `comment_todo` | `id`, `body` | The same summary; the comment is signed with the agent's name |

- **Scope.** Agents see only the todos of the project they were launched in.
- **Ready work.** A todo is ready when it is `todo` or `in_progress` and
  `open_blockers` is empty.
- **No lost edits.** Updates must name the revision they were based on; a
  stale revision is refused, so an agent re-reads before saving. Comments need
  no revision.
- **Rules.** `blocked_by` must list todos in the same project, at most 20, and
  may not form a cycle. Titles are one line up to 160 bytes; descriptions up to
  16 KiB; comments up to 4 KiB, 200 per todo; 1000 todos per project.
- **Who gets them.** Primary Claude Code, Codex, Gemini CLI and OpenCode
  sessions get all four tools; read-only side conversations get `list_todos`
  and `read_todo`. Agents cannot delete todos.

Todos are stored in `state.db` and included in offline backups. Tervy builds
with todos upgrade `state.db` (schema 7, or 8 with templates); an older Tervy then refuses to open it, as with
earlier upgrades, so keep a backup if you may go back to an older build.
