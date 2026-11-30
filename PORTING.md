# Porting from tempest2

How tempest3 tracks `~/code/tempest2`. The routine is in PLAN.md, section 5.

## Sync pointer

```
Last synced tempest2 commit: 5f8899d0  (Install the tempest CLI via a cask postflight shim, 2026-11-30)
Branch followed: git main
```

## Sync log

| Date | tempest2 range | Result |
| --- | --- | --- |
| 2026-11-30 | `e8a9b15c..5f8899d0` | Nothing to port (packaging only). Note for Phase 10: the Homebrew cask now exposes `tempest` through a `postflight` shim because the Electrobun bundle is unpacked on first launch. A native bundle has the binary in place at install time, so tempest3 can use a `binary` stanza. |

## Port map

Status is one of: not started, in progress, ported at `<tempest2 sha>`, dropped.
An area is always ported from tempest2's `main` as it stands when its phase starts.

| tempest2 | tempest3 | Phase | Status |
| --- | --- | --- | --- |
| `src/bun/pty-host.ts`, `components/terminal/terminal-instance.ts` | `crates/tempest-term` | 0, 2 | in progress (spike) |
| `components/terminal/TerminalPane.tsx`, `TerminalSearchBar.tsx` | `crates/tempest-app/src/terminal_view.rs` | 0, 2 | in progress (spike) |
| `src/bun/config/` | | 1 | not started |
| `src/bun/workspace-manager.ts`, `vcs/detector.ts` | | 1 | not started |
| `src/bun/session-state-manager.ts`, `models/pane-node.ts`, `pane-tab.ts` | | 1 | not started |
| `src/bun/keychain.ts` | | 1 | not started |
| `components/layout/`, `chrome/`, `sidebar/` (repos, workspaces, activity bar) | | 2 | not started |
| `commands/registry.ts`, `keybindings/`, `components/palette/` | | 2 | not started |
| `src/bun/scrollback-store.ts`, `state/scrollback-autosave.ts` | | 2 | not started |
| `src/daemon/`, `pty-manager.ts`, `pty-daemon-client.ts`, `cli/sessions.ts` | | 3 | not started |
| `src/bun/session-manager.ts`, `session-id-lookup.ts`, `codex-session-watcher.ts` | | 4 | not started |
| `src/bun/hooks/` | | 4 | not started |
| `src/bun/attention/`, `native/macos-attention.m`, `sidebar/AttentionView.tsx` | | 4 | not started |
| `src/bun/mcp/` | | 4 | not started |
| `src/bun/control/`, `src/cli/`, `terminal/AgentInboxBanner.tsx` | | 4 | not started |
| `components/editor/`, `src/bun/editor/` | | 5 | not started |
| `src/bun/lsp/`, `components/editor/lsp/` | | 5 | not started |
| `src/bun/formatters/` | | 5 | not started |
| `src/bun/file-tree/`, `sidebar/FileTree*.tsx` | | 6 | not started |
| `src/bun/find-in-files/`, `components/find-in-files/` | | 6 | not started |
| `components/runpane/`, `layout/Script*.tsx`, custom/package/Maven/Gradle scripts | | 6 | not started |
| `components/settings/`, `onboarding/`, `help/` | | 6 | not started |
| `components/footer/`, `usage/`, `src/bun/usage/` | | 6 | not started |
| `components/browser/`, `src/bun/browser/` | | 7 | not started |
| `components/markdown/`, `src/bun/markdown/`, `mcp/mermaid-html-builder.ts`, `components/image/` | | 7 | not started |
| `src/bun/vcs/`, `components/vcs/` | | 8 | not started |
| `src/bun/ai-context/`, `components/ai-context/` | | 8 | not started |
| `src/bun/session-insights/`, `components/session-panel/` | | 8 | not started |
| `src/bun/history/`, `components/history/` | | 9 | not started |
| `src/bun/pr/`, `components/pr/`, `components/code-review/`, `hooks/tempest-channel.ts` | | 9 | not started |
| `.github/workflows/`, `electrobun.config.ts`, `scripts/release.sh`, `.claude/skills/release` | | 10 | not started |
| `components/progress/`, Progress RPCs | | | dropped |
| `src/bun/scheduled-work/`, `components/scheduled-work/` | | | dropped (to be redesigned) |
| `src/bun/http-server.ts`, `remote-terminal-hub.ts` | | | dropped (iOS app instead) |
| `src/shared/rpc-schema.ts`, `state/rpc-client.ts`, `terminal-output-sequencer.ts` | | | dropped (no RPC layer) |
