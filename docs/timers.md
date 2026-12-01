# Timers

A timer types a message into a terminal or agent later and presses Return, as
if you had sent it: “check the CI run” in 20 minutes, “continue” the next time
an agent finishes its turn, or “run the tests and report” every hour.

## Set one

With the session on screen, press **Cmd-P** and choose **Set Timer…**. The timer
goes to the pane you were typing in when you pressed Cmd-P (an agent or its
side conversation, a terminal, or a process).

- **Message**: the text to type, one line in the dialog, up to 4 KiB of plain
  text (no control keys such as Ctrl-C).
- **In minutes**: 0 to 1440 (24 hours) before the first send; 0 sends now.
- **Repeat every (minutes)**: leave empty to send once, or 5 to 1440.
- **Wait until the agent is idle** (Claude Code and Codex): when the timer is
  due, hold the message until the agent finishes its current turn. With 0
  minutes this means “the next time it is idle”. Other agents and terminals do
  not report when they are busy, so this option is not offered for them.

A timer never types into an agent that is asking for approval or your
attention, since its Return could answer the prompt: the timer waits until
the agent moves on. For Codex, Tervy only guesses that a turn has ended after
10 minutes without output; that guess never releases a “when idle” timer.

The text is added to whatever is already typed at the prompt, then sent. In a
shell, a half-typed command would run with the timer's text on the end.

Each send shows a notice in the corner of the window. Scheduled timers appear in
Cmd-P as **Cancel Timer: “message” · session · when**; choose one to cancel it.

Timers live in memory: they end when you quit Tervy, and a timer is dropped when
its session is closed or is not running when it comes due (you get a notice).
Tervy will not type a multi-line message into a program that would run each line
on its own (one without bracketed paste); the timer is dropped with a notice.
There are at most 10 timers per session and 50 in all.

## Agents

Primary Claude Code and Codex agents launched in Tervy can set timers on
themselves through `tervy_local` MCP, for example to come back to a long build.
They cannot set a timer on any other session, and their timers always wait until
they have finished their turn. Each agent can set at most 10 timers an hour, so
an agent cannot keep itself running unattended. Every timer an agent sets shows a
notice in Tervy and appears in Cmd-P, so you can cancel it. Other agents and
read-only side conversations get no timer tools.

| MCP tool | Arguments | Result |
| --- | --- | --- |
| `set_timer` | `message`, `delay_minutes`; optional `when_idle`, `every_minutes` | id, message, when, set by |
| `list_timers` | none | The timers on the agent's own session |
| `cancel_timer` | `id` | The cancelled id; only timers on the agent's own session |
