# Zed Web Config, Desktop Extensions, and Remote LSP Parity Implementation Plan

> **For agentic workers:** REQUIRED SKILL: Use implement to execute this plan task-by-task. Respect the handed-off git_state: inherit prepared, otherwise prepare; use git-workflow for checkpoint/finalize. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Align WheelMaker Zed Web configuration loading, desktop extension loading, formatting, and browser-side lightweight language/LSP binding with desktop Zed on the same Windows Hub.

**Scope Source:** `docs/scope/2026-12-03-zed-web-config-and-extensions.md` (approved 2026-12-03)

**Architecture:** Hub (`Code.exe --server`) becomes the single source of truth for global/project settings and desktop extensions. `web-profile` exports full migrated/OS-resolved user settings alongside lightweight language configs (`config.toml` without grammar), remote LSP adapter bindings, and built-in semantic token rules. In `browser_workspace` mode, `HeadlessProject` loads global settings via `set_user_settings`, pushes runtime changes to the browser over existing `proto::UpdateUserSettings`, removes `restrict_project_settings()` and `FormatBuffers` blocking, and loads installed desktop extensions from `paths::extensions_dir()` behind a startup readiness gate before serving worktree/buffer requests.

**Tech Stack:** Rust (`settings`, `languages`, `extension_host`, `project`, `remote_server`, `zed_web_workspace`), GPUI, Protobuf RPC (`proto::UpdateUserSettings`, `proto::UpdateWorktreeSettings`, `proto::FormatBuffers`), `wasm32-unknown-unknown`.

**Verification:** `cargo test -p settings`, `cargo test -p extension_host`, `cargo test -p remote_server`, `cargo test -p project`, `cargo check --target wasm32-unknown-unknown -p zed_web_workspace`, plus end-to-end verification against `D:/UE/kgcode-release-c7` with `Code.exe --server`.

---

### Task 1: Resolve full settings for Web and export language/LSP metadata in `web-profile`

**Files:**
- Modify: `crates/settings/src/settings.rs`
- Modify: `crates/languages/src/lib.rs`
- Modify: `crates/remote_server/src/web_profile.rs`
- Test/Verify: `crates/settings/src/settings.rs`, `crates/remote_server/src/web_profile.rs`

**Acceptance:** `Code.exe --server web-profile` exports full migrated and Hub-OS/channel-resolved `settings.json` without whitelist filtering or forced `"format_on_save": "off"`, plus lightweight `languages` (`config_toml`, `lsp_adapters`, `semantic_token_rules`) for all built-in and installed desktop extension languages and `available_lsp_adapters`, while skipping broken extensions gracefully.

- [x] **Step 1: Write failing tests for `resolve_user_settings_for_browser` and expanded `web_profile`**

Add unit tests in `crates/settings/src/settings.rs` verifying that `resolve_user_settings_for_browser` migrates JSONC user settings and merges current OS (`platform_overrides`) and release channel (`release_channel_overrides`) overrides into top-level effective JSON.
Update and add unit tests in `crates/remote_server/src/web_profile.rs` verifying:
- arbitrary user settings (e.g. `languages`, `lsp`, `format_on_save: "on"`, `terminal`) are preserved without whitelist truncation and without forcing `format_on_save: "off"`;
- built-in languages (`C++`, `Rust`, `Go`, `JSON`, `Markdown`, etc.), built-in LSP adapters (`clangd`, `rust-analyzer`, `gopls`), globally available LSP adapters (`tailwindcss-language-server`, `eslint`, `vtsls`, `typescript-language-server`), and `semantic_token_rules` are exported;
- installed desktop extensions in `extensions_dir` (via `index.json` or `installed/` directory fallback, including dev extensions) export their `languages/*/config.toml` and `manifest.language_servers` (such as `clice` for `C++`/`C` and `csharp-ls` for `CSharp`), while theme-only or corrupt extensions do not fail the export.

- [x] **Step 2: Run tests to verify RED**

Run: `cargo test -p settings resolve_user_settings_for_browser` and `cargo test -p remote_server web_profile`
Expected: FAIL (missing function / old whitelist & `format_on_save: "off"` assertions / missing `languages` & `available_lsp_adapters` fields).

- [x] **Step 3: Implement settings resolution helper, built-in language metadata export, and `web_profile`**

1. In `crates/settings/src/settings.rs` (under `#[cfg(not(target_family = "wasm"))]`):
   - Add `pub fn resolve_user_settings_for_browser(raw: &str) -> anyhow::Result<String>` that migrates `raw` via `migrator::migrate_settings`, parses `UserSettingsContent`, merges `content` + `for_release_channel()` + `for_os()` into a `SettingsContent`, and serializes to JSON string.
2. In `crates/languages/src/lib.rs`:
   - Define `pub struct BuiltinWebLanguage { pub config_toml: String, pub lsp_adapters: Vec<&'static str>, pub semantic_token_rules: Option<SemanticTokenRules> }`.
   - Extract declarative constants/tables for built-in language names, per-language default LSP adapter names, global available LSP adapter names (`tailwindcss-language-server`, `tailwindcss-intellisense-css`, `eslint`, `vtsls`, `typescript-language-server`), and per-language `semantic_token_rules` (`cpp`, `go`, `python`, `rust`) so `init()` and `pub fn builtin_web_languages() -> Vec<BuiltinWebLanguage>` / `pub fn builtin_available_lsp_adapters() -> &'static [&'static str]` share one authoritative source.
   - Read raw `config.toml` via `grammars::get_file(&format!("{name}/config.toml"))`.
3. In `crates/remote_server/src/web_profile.rs`:
   - Remove `WEB_SETTINGS`, `WEB_SETTINGS_WITH_DEFAULTS`, whitelist retention, and forced `"format_on_save": "off"`.
   - Read `settings.json` (up to `MAX_CONFIG_FILE`), resolve via `settings::resolve_user_settings_for_browser` (falling back to raw text with a warning if parse fails so profile export never crashes).
   - Export `languages: Vec<WebLanguageEntry>` (`config_toml`, `lsp_adapters`, `semantic_token_rules`) combining `languages::builtin_web_languages()` and installed extensions from `paths::extensions_dir()` (`index.json` preferred, `installed/` directory scan fallback; tolerating corrupt entries), and `available_lsp_adapters: Vec<String>` combining built-in available adapters and extension language server names.
   - Keep `keymap` and `fonts/*` asset export unchanged.

- [x] **Step 4: Run focused tests to verify GREEN**

Run: `cargo test -p settings resolve_user_settings_for_browser` and `cargo test -p remote_server web_profile`
Expected: PASS.

- [x] **Step 5: Run crate regression checks**

Run: `cargo test -p languages --lib`
Expected: PASS.

- [x] **Step 6: Git checkpoint**

Invoke `git-workflow` (`checkpoint`) for Task 1 files (`crates/settings/src/settings.rs`, `crates/languages/src/lib.rs`, `crates/remote_server/src/web_profile.rs`).

---

### Task 2: Load desktop installed extensions in `HeadlessExtensionStore` and gate `HeadlessProject` startup

**Files:**
- Modify: `crates/extension_host/src/headless_host.rs`
- Modify: `crates/remote_server/src/headless_project.rs`
- Modify: `crates/remote_server/src/server.rs`
- Test/Verify: `crates/extension_host/src/headless_host.rs`, `crates/remote_server/src/remote_editing_tests.rs`

**Acceptance:** In `browser_workspace` mode, `HeadlessExtensionStore` loads all applicable installed desktop extensions (including dev extensions; skipping theme/icon-only extensions and tolerating broken extensions) from `paths::extensions_dir()` using unscoped `host_fs` while keeping `wasm_host` workdir isolated under `paths::remote_extensions_dir().join("work")`. `handle_add_worktree` and `handle_open_buffer_by_path` wait for initial desktop extension loading to complete before running, guaranteeing `clice` is registered before any C++ buffer opens.

- [x] **Step 1: Write failing tests for local desktop extension loading and startup gating**

Add tests in `crates/extension_host/src/headless_host.rs` verifying `load_local_extensions(extensions_dir, cx)`:
- loads extensions with `languages` or `allow_remote_load()` (including dev extensions) from `<extensions_dir>/installed/<id>` via `index.json` or directory scan;
- skips theme/icon-only extensions without hitting `debug_assert!`;
- logs and skips corrupt extensions while still loading valid sibling extensions.
Add test in `crates/remote_server/src/remote_editing_tests.rs` verifying that `HeadlessProject` gates `handle_add_worktree` / `handle_open_buffer_by_path` until initial extensions have finished loading.

- [x] **Step 2: Run tests to verify RED**

Run: `cargo test -p extension_host load_local_extensions` and `cargo test -p remote_server waits_for_initial_extensions`
Expected: FAIL (missing method / no startup gate).

- [x] **Step 3: Implement desktop extension loading and startup readiness gate**

1. In `crates/extension_host/src/headless_host.rs`:
   - Add `pub fn load_local_extensions(&self, desktop_extensions_dir: PathBuf, cx: &Context<Self>) -> Task<()>` on `HeadlessExtensionStore`.
   - Discover installed extension directories under `desktop_extensions_dir.join("installed")` (reading `desktop_extensions_dir.join("index.json")` when valid to obtain `dev` flags and IDs, falling back to `fs.read_dir(installed_dir)`).
   - For each candidate directory, load `ExtensionManifest::load(fs.clone(), &load_dir)`, skip if `manifest.languages.is_empty() && !manifest.allow_remote_load()`, construct `ExtensionVersion`, call `Self::prepare_extension` and `commit_extension` under `operation_lock`, catching and logging per-extension errors without aborting remaining extensions; emit `notify_extensions_changed(cx)` if any extension loaded.
2. In `crates/remote_server/src/headless_project.rs` and `crates/remote_server/src/server.rs`:
   - Add `pub host_fs: Arc<dyn Fs>` to `HeadlessAppState` (passing unscoped `RealFs` in `server.rs`, while `HeadlessAppState.fs` stays `workspace_fs` / `ScopedFs` for project file access).
   - Construct `HeadlessExtensionStore::new(host_fs.clone(), ..., paths::remote_extensions_dir().to_path_buf(), ...)` so `HeadlessExtensionStore` can read desktop `paths::extensions_dir()` while keeping its `work/` dir isolated under `paths::remote_extensions_dir().join("work")`.
   - When `browser_workspace` is true, spawn `extensions.update(cx, |store, cx| store.load_local_extensions(paths::extensions_dir().clone(), cx)).shared()` and store as `initial_extensions_ready: Shared<Task<()>>` on `HeadlessProject` (for non-browser mode, `Task::ready(()).shared()`).
   - In `handle_add_worktree` and `handle_open_buffer_by_path`, clone and `.await` `initial_extensions_ready` before executing worktree/buffer open.

- [x] **Step 4: Run tests to verify GREEN**

Run: `cargo test -p extension_host load_local_extensions` and `cargo test -p remote_server waits_for_initial_extensions`
Expected: PASS.

- [x] **Step 5: Run focused regression checks**

Run: `cargo test -p extension_host headless`
Expected: PASS.

- [x] **Step 6: Git checkpoint**

Invoke `git-workflow` (`checkpoint`) for Task 2 files.

---

### Task 3: Align Hub global/project settings, hot-reload push, single-source sync, and `FormatBuffers`

**Files:**
- Modify: `crates/remote_server/src/server.rs`
- Modify: `crates/remote_server/src/headless_project.rs`
- Modify: `crates/project/src/project_settings.rs`
- Test/Verify: `crates/remote_server/src/remote_editing_tests.rs`, `crates/project/src/project_settings.rs`

**Acceptance:**
- In `browser_workspace` mode, Hub loads `paths::settings_file()` via `set_user_settings` (matching desktop `profiles`/OS/channel/migration semantics) and pushes runtime changes downstream via `proto::UpdateUserSettings` (keeping previous valid settings and showing a Toast on parse error).
- `HeadlessProject` no longer calls `observer.restrict_project_settings()` and enables global `tasks.json`/`debug.json` watching using `host_fs`.
- `SettingsObserver::new_remote` disables upstream `proto::UpdateUserSettings` pushing on `target_family = "wasm"` (or via explicit parameter) while retaining `handle_update_user_settings` to apply Hub pushes.
- `server.rs` removes the `FormatTrigger::Save` empty-transaction interception and allows `Payload::FormatBuffers` in the browser workspace message allowlist.

- [x] **Step 1: Write failing tests for browser workspace settings alignment, hot-reload push, and `FormatBuffers` allowance**

Add tests in `crates/remote_server/src/remote_editing_tests.rs` (and `crates/remote_server/src/server.rs` unit tests) verifying:
- `browser_workspace` loads full project `.zed/settings.json` including `languages`, `lsp`, `format_on_save`, and `tasks.json` without filtering;
- `browser_workspace` global settings loader applies `set_user_settings` and pushes `proto::UpdateUserSettings` downstream on file change (and preserves previous settings + sends Toast on invalid JSON);
- `browser_workspace` message filter allows `Payload::FormatBuffers` (both `Save` and `Manual`) instead of returning empty transaction or `Forbidden`.

- [x] **Step 2: Run tests to verify RED**

Run: `cargo test -p remote_server browser_workspace`
Expected: FAIL (project settings restricted / `FormatBuffers` intercepted / settings not pushed via `UpdateUserSettings`).

- [x] **Step 3: Implement Hub settings alignment, hot-reload push, WASM non-reverse-overwrite, and `FormatBuffers` allowlist**

1. In `crates/remote_server/src/server.rs`:
   - Pass `browser_workspace: bool` to `initialize_settings`:
     - When `browser_workspace == true`: use `store.set_user_settings(&content, cx)` (checking `.result()` for errors, preserving previous settings on parse failure, sending `proto::Toast` / `proto::HideToast`), and on each valid update resolve via `settings::resolve_user_settings_for_browser` and send `proto::UpdateUserSettings { project_id: REMOTE_SERVER_PROJECT_ID, contents }` to the browser session.
     - When `browser_workspace == false`: preserve existing `set_server_settings` behavior for SSH remote servers.
   - Remove the `Payload::FormatBuffers` `Save` short-circuit block and add `Payload::FormatBuffers(_)` to the allowed browser workspace incoming payloads list (extracting a small testable helper `web_request_allowed(&Payload) -> bool` so unit tests can directly assert protocol filtering).
2. In `crates/remote_server/src/headless_project.rs` & `crates/project/src/project_settings.rs`:
   - In `HeadlessProject::new_with_scope`: remove `if browser_workspace { observer.restrict_project_settings(); }`; pass `watch_global_configs = true` and `host_fs` for global `tasks.json`/`debug.json` watching (while keeping worktree settings on `workspace_fs`).
   - In `SettingsObserver::new_remote` (`crates/project/src/project_settings.rs`): under `#[cfg(not(target_family = "wasm"))]` keep upstream `UpdateUserSettings` observer for desktop SSH clients; on `#[cfg(target_family = "wasm")]` omit upstream `UpdateUserSettings` pushing so browser never overwrites Hub's user settings while still receiving Hub's `UpdateUserSettings` pushes via `handle_update_user_settings`.

- [x] **Step 4: Run tests to verify GREEN**

Run: `cargo test -p remote_server browser_workspace` and `cargo test -p remote_server`
Expected: PASS.

- [x] **Step 5: Run `project` settings regression checks**

Run: `cargo test -p project project_settings`
Expected: PASS.

- [x] **Step 6: Git checkpoint**

Invoke `git-workflow` (`checkpoint`) for Task 3 files.

---

### Task 4: Consume full settings, lightweight languages, and dynamic remote LSP adapters in `zed_web_workspace`

**Files:**
- Modify: `crates/zed_web_workspace/src/global_config.rs`
- Modify: `crates/zed_web_workspace/src/zed_web_workspace.rs`
- Modify: `crates/zed_web_workspace/Cargo.toml` (only if `language_core` or `settings` helper needed; verify existing deps first)
- Test/Verify: `cargo check --target wasm32-unknown-unknown -p zed_web_workspace` (plus unit tests for `GlobalConfig` / registration logic if host-testable or `web_profile` round-trip test)

**Acceptance:** `zed_web_workspace` parses full `settings`, `languages`, and `available_lsp_adapters` from `web-profile` (remaining backward-compatible when `languages`/`available_lsp_adapters` are absent, e.g. with `script/windows-local-web/web_profile.py`), registers lightweight `LanguageConfig` (with `grammar = None` for non-embedded languages while preserving local grammars for `rust`, `go`, `regex`, `gitcommit`, `tsx`), registers dynamic `RemoteLanguageServer(LanguageServerName)` adapters for all language-specific and globally available servers, and registers `semantic_token_rules` in `SettingsStore`.

- [x] **Step 1: Verify existing `zed_web_workspace` WASM build baseline and `GlobalConfig` schema**

Run: `cargo check --target wasm32-unknown-unknown -p zed_web_workspace` (or inspect toolchain/env used in `script/windows-local-web/build.ps1`)
Record baseline result.

- [x] **Step 2: Implement `GlobalConfig` language/LSP deserialization and dynamic registration**

1. In `crates/zed_web_workspace/src/global_config.rs`:
   - Extend `ConfigContents` / `GlobalConfig` with `#[serde(default)] languages: Vec<WebLanguageEntry>` (`config_toml`, `lsp_adapters`, `semantic_token_rules`) and `#[serde(default)] available_lsp_adapters: Vec<String>`.
   - Keep `assets` font filtering and `keymap` loading intact.
2. In `crates/zed_web_workspace/src/zed_web_workspace.rs`:
   - Change `RemoteLanguageServer` from `RemoteLanguageServer(&'static str)` to `RemoteLanguageServer(LanguageServerName)`.
   - In `initialize()`:
     - Keep `register_web_grammar` for `rust`, `go`, `regex`, `gitcommit`, `tsx`.
     - If `global_config.languages` is non-empty:
       - Register each entry's `LanguageConfig::from_toml(&entry.config_toml)` (if the language matches one of the 5 embedded web grammars, keep its embedded grammar & `grammars::load_queries(...)`; otherwise set `config.grammar = None` and empty `LanguageQueries::default()`).
       - Register each adapter name in `entry.lsp_adapters` via `languages.register_lsp_adapter(config.name.clone(), Arc::new(RemoteLanguageServer(LanguageServerName::from(adapter))))`.
       - Register `entry.semantic_token_rules` via `SettingsStore::update_global`.
     - Register each name in `global_config.available_lsp_adapters` via `languages.register_available_lsp_adapter(...)`.
     - When `global_config.languages` is empty (legacy profile fallback), keep the existing 5 built-in languages + `rust-analyzer`/`gopls` fallback registration so local dev scripts remain working.
     - Remove the fallback hardcoded `{"inlay_hints":{"enabled":true},...}` override when `global_config.settings` is `None`? Keep `"{}"` (so `assets/settings/default.json` applies identically to desktop when user has no `settings.json`!).

- [x] **Step 3: Verify `zed_web_workspace` compiles cleanly for `wasm32-unknown-unknown`**

Run: `cargo check --target wasm32-unknown-unknown -p zed_web_workspace` (with required flags if `build-std` / `getrandom_backend="wasm_js"` is needed per `script/windows-local-web/build.ps1`).
Expected: PASS with zero errors/warnings.

- [x] **Step 4: Git checkpoint**

Invoke `git-workflow` (`checkpoint`) for Task 4 files.

---

### Task 5: End-to-end verification, `web-profile` live check on this Hub, and Git finalization

**Files:**
- Verify only (no extraneous edits; update plan checkboxes as each verification completes)

**Acceptance:** All spec acceptance criteria pass with concrete evidence:
- Unit & integration tests pass across `settings`, `languages`, `extension_host`, `project`, `remote_server`;
- `zed_web_workspace` compiles for `wasm32-unknown-unknown`;
- Real `Code.exe --server web-profile` (built from this branch) run on this machine outputs full user settings (no `format_on_save: "off"`, preserves user keys), built-in languages (`C++`, `Rust`, `Go`, `JSON`, `Markdown`, etc.), and installed desktop extensions (`clice` bound to `C++`/`C`, `csharp-ls`/`omnisharp`/`roslyn` bound to `CSharp`, `HTML`, `TOML`), with profile JSON size measured;
- Real `Code.exe --server web --workspace-root D:/UE/kgcode-release-c7` (or headless integration verification against `D:/UE/kgcode-release-c7`) confirms `clice` starts and `clangd.exe` does NOT start;
- `git-workflow` (`finalize`) commits, pushes, merges to `stable`, pushes `origin/stable`, and cleans up the worktree/branch per `docs/user/git-preferences.md`.

- [x] **Step 1: Run full targeted Rust test suite and clippy checks**

Run:
- `cargo test -p settings --lib`
- `cargo test -p extension_host headless`
- `cargo test -p remote_server`
- `cargo test -p project project_settings`

- [x] **Step 2: Build Windows `Code.exe` (or `remote_server`) & verify live `web-profile` output and size on this machine**

Run built binary with `--server web-profile`, inspect exported JSON keys, `languages` count, `clice` / `C++` / `CSharp` entries, absence of forced `format_on_save: "off"`, and measure uncompressed + brotli compressed size.

- [x] **Step 3: Verify `kgcode-release-c7` LSP startup behavior (no `clangd`, starts `clice`) and WASM build**

Verify `zed_web_workspace` WASM build and verify `kgcode-release-c7` against `HeadlessProject` / `Code.exe --server`.

- [x] **Step 4: Finalize Git workflow**

Invoke `git-workflow` (`finalize`) with verified `complete` status, confirm remote SHAs and cleanup per `docs/user/git-preferences.md`.
