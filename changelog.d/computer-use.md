### Added

- **Agents can use the Mac apps you choose.** Turn it on in **Settings →
  Computer Use**; it is off until you do. Agents can then read, click and type
  in the apps on your list, normally without bringing them in front of what
  you are doing. macOS has to allow Tempest Accessibility and Screen Recording
  first, and the page shows whether it does. Agents that are already running
  can use apps once they are restarted.
  - An agent that needs another app asks, and you allow it or not in Tempest.
    What you allow is allowed to every agent, and an agent can do in that app
    what you can, sites you are signed in to included. Some apps, such as
    terminals and Finder, can never be used.
  - While an agent uses an app, a bar in Tempest and an item in the Mac's menu
    bar say which agent and which app. **Stop** ends it at once, and no agent
    can use an app again until you choose **Let Agents Go On**.
  - Agents cannot use shortcuts that act on the Mac itself, such as locking
    the screen or logging out, nor an app's menu bar.
  - Tempest is about 26 MB larger for it. The driver that does this is
    [cua-driver](https://github.com/trycua/cua), whose usage reporting and
    update checks Tempest turns off.
