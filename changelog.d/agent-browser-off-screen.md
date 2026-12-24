### Fixed

- **Agents can use their browser tabs while you look at something else.** A
  page an agent was driving stopped running when its pane was not on screen:
  with another worktree selected, a panel such as the Worktree Manager open, or
  Tempest hidden or minimized. Clicks landed, but dialogs never faded in,
  content that loads as it is shown never came, and screenshots caught the page
  halfway. Such a page now keeps running out of sight while the agent uses it,
  for every browser tool, and is back in its pane as soon as you look at it. It
  pauses again about 30 seconds after the agent's last action.
