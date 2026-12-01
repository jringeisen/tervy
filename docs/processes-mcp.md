# Process tools in Tervy MCP

Agents launched in Tervy can see and control the **Processes** of their own
project (dev servers, queue workers, watchers) through Tervy's MCP server. An
agent can check why the dev server failed, read the error, and restart it,
without you copying logs into the chat.

| MCP tool | Arguments | Result |
| --- | --- | --- |
| `list_processes` | none | Project name; each process's `id`, name, command, status (`stopped`, `starting`, `running`, `stopping`, `exited`, `failed`), failure detail, last exit code, whether a restart is scheduled, PID, and whether its definition changed since it started |
| `read_process_output` | `process` (id or name); optional `lines` (1–2000, default 200) and `filter` | The same fields, plus the last `lines` logical lines of output as plain text, newest last, and `truncated` when older lines were left out |
| `start_process` | `process` | Starts a stopped process |
| `restart_process` | `process` | Stops and starts it, or starts it if stopped |
| `stop_process` | `process` | Stops a running process |

- **Scope.** Tools only see processes of the project the agent was launched in.
  Other projects' processes are reported as not found. Terminals and agents are
  never listed or controlled.
- **Output.** Colors and formatting are removed, and wrapped lines are rejoined.
  `filter` keeps lines containing the text, ignoring case (not a regular
  expression), and searches the newest 20,000 lines; the reply says so when
  it stopped there. One reply returns at most 2000 lines and 48 KiB (about
  12k tokens, within agent CLIs' tool-output limits), newest kept; a single
  longer line returns its end.
  Output from before a restart stays readable after a
  `── restarted after exit N ──` line, and after a stop.
- **Control.** Start, restart and stop return as soon as they are requested;
  the reply shows the status at that moment (usually `starting` or `stopping`).
  Call `list_processes` again for the result. Starting a running process or
  stopping a stopped one changes nothing and says so. A crashed process that
  is waiting to be retried counts as running: stopping it cancels the retry.
  If Tervy cannot start a process (for example, a previous instance is still
  running), the tool returns the reason as an error. There is no confirmation
  dialog: every action an agent takes appears as a notice in the corner of
  Tervy's window, such as “Claude restarted Horizon”. The notice stays until
  8 seconds after you return to Tervy, and each action is also written to
  `~/Library/Logs/Tervy/tervy.log`. Processes an agent stops do not raise a
  crash notification.
- **Limits.** Each agent can take 20 start/restart/stop actions per minute.
  While Tervy is recovering sessions from a previous run or quitting, control
  actions are refused with an explanation.
- **Who gets them.** Primary Claude Code, Codex, Gemini CLI and OpenCode
  sessions get all five tools. Read-only side conversations get only
  `list_processes` and `read_process_output`. Aider does not receive Tervy's MCP
  tools. Every request is checked against the agent's live session and launch
  token, as for [notes](notes-mcp.md).
