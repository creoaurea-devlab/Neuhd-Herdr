# Fork changes

Changes made in Neuhd-Herdr on top of upstream herdr `ee5bfb50`. Upstream's own history stays in [CHANGELOG.md](CHANGELOG.md).

## 2026-12-13

### Added

- Sidebar sections: foldable master groups that hold spaces and groups, with drag and drop, colors, and **New space here**.
- Section dividers in the agents list.
- Sidebar groups, stored per client, with header colors.
- Compact overview with live cards of 1, 4, 5, or 10 lines.
- Visual docking for panes and tabs, and the `layout.dock` API method.
- Agent logins: sign in to Claude Code, Codex, or agy from the footer, the menu, or settings. Each runs its own login command in a popup, through the new `agent.login` API method.
- Footer bar (`prefix+f`) with a quota meter for each of those agents. Every meter can be hidden. `contrib/herdr-quota.sh` feeds the Claude one.
- Fold or hide the agents list (`prefix+a`), and comfy or compact sidebar spacing.
- Resizable sidebar and a grouped pane menu with entries you can hide.
- `agent list --status`, `agent wait-any`, `agent prompt-many`, `agent view set|clear`, and `pane excerpts`.

### Fixed

- Control messages queued for one client are capped at 64 MiB.
- Agent detector crashes are logged.
- Terminal output no longer paints over the docking preview, the footer resize preview, or the sidebar size label.
- Dropping a group on a section's header moves it into the section.
- Bold text behind a menu no longer shows through in it.
- A test now checks the event list against the API schema.

### Changed

- New README, a [manual](MANUAL.md), and short walkthrough videos.
- Spaces show one line by default, without the git branch row.
- Debug builds are smaller. The new `ship` build profile makes a stripped binary.

### Removed

- Upstream's release, preview, website, and issue automation.
- Published website docs (`docs/versions`, `docs/preview`), Nix packaging, the Chinese README, and the sponsor list. They are still available [upstream](https://github.com/herdrdev/herdr).
