# Tervy 0.2.0

Tervy 0.2.0 helps you keep up with long-running work and gives your agents
more to work with.

- **Find in terminal output.** Press **Cmd-F** in any terminal, process or agent
  pane to search its scrollback. Return and Shift-Return move between matches;
  `.*` switches to regular expressions.
- **Notifications.** Tervy tells you when a process crashes, keeps crashing, or
  recovers, and when an agent needs your attention or finishes a turn, unless
  you are already looking at it. Click a notification to jump to the session.
  Turn kinds off under `[settings.notifications]` in `config.toml`.
- **Agents can manage your processes.** Ask an agent why the dev server failed
  or to restart a queue worker: agents can read process output and start,
  restart or stop processes in their own project. Each action shows a notice.
- **Todos.** **Library → Todos** keeps a task list per project, with status,
  “waits on” links and comments. Agents can plan their work there and tick it
  off.
- **Prompt templates.** **Library → Templates** keeps prompts you type often,
  with `{{placeholders}}`. Press **Cmd-P → Insert Template** to fill one in and
  type it into the open terminal or agent without sending it.
- **Timers.** **Cmd-P → Set Timer…** types a message into a session later,
  once or repeatedly, optionally waiting until the agent is idle. Agents can set
  timers on themselves; you see each one and can cancel it from Cmd-P.
- **Fix:** restarting a process no longer writes its new output over the top of
  the old output.

To try it, ask an agent to “plan this change as todos, then start the first
one”, and press Cmd-F in a process with a long log.

## Before you update

This update upgrades Tervy's local database so it can store todos and
templates. Earlier versions of Tervy cannot open the upgraded database. If you
might want to go back to 0.1.11, back up first: quit Tervy and copy
`~/Library/Application Support/Tervy/state.db`.

## Install or update

In Tervy, choose **Settings → Check for updates → Install update**. Tervy asks
before stopping running sessions. For a new installation, open the Apple Silicon
DMG from this release and drag Tervy to Applications.

Tervy supports Apple Silicon Macs on macOS 15 or later. Experimental meeting
recording and Teams reminders require macOS 26 or later.
