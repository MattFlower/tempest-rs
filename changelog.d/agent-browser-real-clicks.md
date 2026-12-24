### Added

- **Agents click like a person does.** A click an agent makes in its browser
  tab now reaches the page as real mouse input, so pages that ignore scripted
  clicks respond, and menus and buttons that react to the pointer do too.
  Drop-down lists, date, colour and file fields, frames, and elements covered
  by something else are still clicked the old way.

### Fixed

- Agents can submit forms in their browser tabs. The page never heard of the
  submission, although the agent was told its click had worked.
- An agent that clicks or types into a field of a page beside your terminal no
  longer takes the keyboard away from the terminal.
- An agent's browser tab no longer hangs when the page asks to read the
  clipboard. The page is told that it may not.
