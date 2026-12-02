# Explorer and Search Sidebar Implementation Plan

> **For agentic workers:** REQUIRED SKILL: Use implement to execute this plan task-by-task. Respect the handed-off git_state: inherit prepared, otherwise prepare. Use git-workflow for checkpoint and finalize.

**Goal** Add Explorer and Search to a shared left sidebar on desktop and Web.

**Scope source** [Approved spec](../../scope/2026-12-02-explorer-search-sidebar.md)

**Approach** Reuse the workspace Dock and project tree. Let the Search panel consume the existing project search stream and hand its query to the existing search editor on request.

## Tasks

- [x] Add activity bar entries to the left Dock and verify that clicking an entry uses the Dock's current visibility and active panel. Keep the activity bar available with a closed Dock. Use the existing shared Dock sizing setting.
- [x] Set the Explorer default indent to 14 logical px and its label size to 15 logical px at default UI scaling. Add project-tree hover mode to the existing guide visibility settings. Verify explicit Always and Never values and check ordinary and sticky rows.
- [x] Register the same Search panel on desktop and Web. Route project search and Explorer folder search to it. Build queries with the existing search options and path matching, consume search results in batches, group by project file, and discard results from earlier queries. Retain state while switching the Dock. Open hits using project paths and buffer anchors and hand the current query to the search editor.
- [x] Update the existing Project Panel and Finding & Navigating documentation. Verify defaults and shortcut routing, check the affected Rust crates on Windows and the Web target, and exercise the workspace flow with multiple files and directories.
- [x] Checkpoint the approved spec and plan before implementation. The checkpoint is `869a2ec863`.

## Verification

- The Windows `zed` cargo check passed. The `zed_web_workspace` check and optimized WebAssembly build passed using the local WASI SDK.
- `sidebar_keeps_scoped_results_and_discards_the_previous_query` passed. It covers same-name files, case sensitivity, whole words, directory filtering, cancellation, reopening the Dock, opening a hit and passing the filtered query to the search editor.
- The search regression run passed 95 of 97 tests. `buffer_search::tests::test_replace_focus` and `project_search::tests::test_project_search` also failed in a clean `d8566f3850` baseline with the same assertions. The rerun with those two tests filtered passed all 95 remaining tests.
- In headless Edge with WebGPU, `Ctrl+Shift+F` focused Search and typing `fn main` produced a remote search request and matching response. The dark and light captures showed the two activity entries and both views. Clicking the result opened `src/main.rs` at line 5 and selected the match. Explorer captures with the pointer inside and outside the tree showed the guide visibility changing.
