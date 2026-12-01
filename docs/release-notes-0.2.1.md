# Tervy 0.2.1

Tervy 0.2.1 makes the sidebar easier to read at a glance.

- **Process status in the sidebar.** A process now shows when it has
  **failed**, is **starting** or **stopping**, or needs a **restart** to pick
  up a changed configuration, without hovering. The tooltip still has the full
  reason.
- **Clearer agent status.** Agents show short status words, and the ones that
  need you stand out: **approval** and **attention** in amber, **failed** in
  red.
- **Remove agents from a menu.** Removing an agent now lives in its **⋯** menu,
  as it does for processes, instead of a trash button beside Stop.
- **Longer names.** Hover controls no longer take space from agent names.
- **Quieter section headings.** Processes, Terminals and Agents headings are
  lighter, and their add and start/stop buttons stay faintly visible so you can
  find them without hovering.
- **Fix:** the hover controls on a process row no longer cut off the row's
  highlight.

## Install or update

In Tervy, choose **Settings → Check for updates → Install update**. Tervy asks
before stopping running sessions. For a new installation, open the Apple Silicon
DMG from this release and drag Tervy to Applications.

Tervy supports Apple Silicon Macs on macOS 15 or later. Experimental meeting
recording and Teams reminders require macOS 26 or later.
