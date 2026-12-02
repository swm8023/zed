# Explorer and Search Sidebar Implementation Plan

> **For agentic workers:** REQUIRED SKILL: Use implement to execute this plan task-by-task. Respect the handed-off git_state: inherit prepared, otherwise prepare. Use git-workflow for checkpoint and finalize.

**Goal** Add Explorer and Search to a shared left sidebar on desktop and Web.

**Scope source** [Approved spec](../../scope/2026-12-02-explorer-search-sidebar.md)

**Approach** Reuse the workspace Dock and project tree. Let the Search panel consume the existing project search stream and hand its query to the existing search editor on request.

## Tasks

- [ ] Add activity bar entries to the left Dock and verify that clicking an entry uses the Dock's current visibility and active panel. Keep the activity bar available with a closed Dock. Use the existing shared Dock sizing setting.
- [ ] Set the Explorer default indent to 14 logical px and its label size to 15 logical px at default UI scaling. Add project-tree hover mode to the existing guide visibility settings. Verify explicit Always and Never values and check ordinary and sticky rows.
- [ ] Register the same Search panel on desktop and Web. Route project search and Explorer folder search to it. Build queries with the existing search options and path matching, consume search results in batches, group by project file, and discard results from earlier queries. Retain state while switching the Dock. Open hits using project paths and buffer anchors and hand the current query to the search editor.
- [ ] Update the existing Project Panel and Finding & Navigating documentation. Verify defaults and shortcut routing, check the affected Rust crates on Windows and the Web target, and exercise the workspace flow with multiple files and directories. Record the evidence for each applicable spec acceptance condition.
- [ ] Checkpoint the approved spec and plan, then finalize the verified implementation using the configured Git workflow.
