> 由 scope skill 于 2026-12-03 生成
> 状态：已批准 2026-12-03
> 读者：实施 Agent 与审阅者

# Zed Web 配置、桌面扩展与远端 LSP 一致性

## 目标

当前 WheelMaker Zed Web 在后台模式（`browser_workspace`）下会对项目配置执行白名单过滤、对全局配置执行裁切并强制关闭 `format_on_save`，同时既不加载 Hub 桌面已安装的扩展（如 `clice`），也未向浏览器注册内置和扩展语言及远端 LSP 适配器。这导致像 `kgcode-release-c7` 这类在 `.zed/settings.json` 中配置了 `clice` 和 `!clangd` 的项目在 Web 打开时仍启动 `clangd` 产生大量索引 I/O，且浏览器无法使用桌面已配置的扩展 LSP 能力。本次目标是让 Zed Web 在配置读取、桌面扩展加载和远端 LSP 能力绑定上与同一 Hub 的桌面 Zed 保持一致。

## 决策基线

### 需求决策

- **范围边界**：本次仅解决配置加载、桌面已安装扩展加载、格式化链路放开，以及浏览器侧轻量语言识别与远端 LSP 能力绑定；内置语言与扩展语言的 Tree-sitter 语法高亮不在本次范围内，留待后续独立推进。
- **配置全面对齐桌面**：
  - Hub 端取消项目配置白名单（`restrict_project_settings`）和全局任务/调试配置禁用，完整加载默认设置、全局 `settings.json`（含 `profiles`、OS/发布通道覆写与旧配置迁移）、全局与项目级 `tasks.json`/`debug.json`、项目及子目录 `.zed/settings.json`（含 `languages`、`lsp`、格式化器等）和 `.editorconfig`，合并优先级与桌面 Zed 一致。
  - 全局导出与通信链路不再裁切设置白名单，不再强制覆写 `format_on_save: "off"`，并允许保存时格式化与手动格式化按有效配置执行。
  - 外观主题继续沿用当前桌面与 Web 共用的内置外观策略，不因本次配置对齐恢复已移除的自定义扩展主题加载。
- **工作区信任**：WheelMaker Web 打开的项目均经 Hub 登记和 Registry 授权，继续沿用自动信任已登记项目的行为，不在浏览器侧引入桌面工作区信任确认弹窗。
- **扩展加载与启动顺序**：
  - Web 后台启动时加载 Hub 桌面扩展目录（`paths::extensions_dir()`）中当前已安装的适用扩展（含 dev 扩展，覆盖语言定义、LSP、DAP 与调试定位器）。
  - 必须等待全局配置与初始桌面扩展加载就绪后再处理工作区与文件打开请求，避免首次打开文件时因扩展尚未注册而误启动默认 LSP（如 `clangd`）或错过扩展 LSP（如 `clice`）。
- **运行期变更策略**：
  - 运行期修改 Hub 上的全局 `settings.json` 或项目 `.zed/settings.json` 时，实时热更新到 Hub 和已打开的 Web 会话。
  - 桌面安装、卸载或更新扩展后，通过刷新 Web 页面或重新打开项目生效，运行期不额外监听扩展目录。
- **浏览器侧轻量语言与远端 LSP 绑定**：浏览器无需引入新的 Tree-sitter grammar，但必须识别桌面全部内置语言及已装扩展语言的轻量配置并注册对应的远端 LSP 适配器名称，使 `clice` 等桌面 LSP 的补全、悬浮提示、内联提示、跳转定义与诊断在浏览器立即可用，且不显著增加冷启动下载体积。

### 技术决策

- **纯 Zed 仓库改造，保持 WheelMaker 兼容**：`WheelMaker/server/hub/zed_profile.go` 直接透传 `Code.exe --server web-profile` 的 JSON 输出，且现有 Zed 协议已包含 `proto::UpdateUserSettings` 与 `proto::UpdateWorktreeSettings`，因此本次不改动 WheelMaker 仓库，也不修改 `.proto` 协议定义。
- **Hub 作为全局配置唯一真源**：
  - `browser_workspace` 模式下，Hub 读取并监听 `paths::settings_file()` 时改用与桌面一致的 `SettingsStore::set_user_settings`（替代 `set_server_settings`），保证 `profiles`、OS 覆写与 `migrator::migrate_settings` 行为完全对齐桌面。
  - 浏览器侧启动时从 `web-profile` 读取经 Hub 迁移并解析好目标平台语义的完整配置写入本地 `SettingsStore`；Web 模式下禁用 `SettingsObserver::new_remote` 向上游反向发送 `proto::UpdateUserSettings`，仅单向接收 Hub 在文件变更时推送的 `proto::UpdateUserSettings` 与 `proto::UpdateWorktreeSettings`。
- **桌面扩展目录直读与就绪门控**：
  - `browser_workspace` 模式下，`HeadlessProject` 直接从桌面 `paths::extensions_dir()`（优先读取 `index.json`，缺失或不可读时按 `installed/` 目录回退扫描）筛选适用于后台的扩展（沿用桌面 `ExtensionIndex::extensions_to_sync_to_remote` 同口径：含语言定义或 `allow_remote_load()`，跳过纯主题/纯图标扩展），通过 `HeadlessExtensionStore` 批量加载；扩展运行期工作目录继续留在 `paths::remote_extensions_dir().join("work")`，与桌面 `paths::extensions_dir().join("work")` 隔离，避免并发文件锁冲突。
  - 在 `HeadlessProject` 中维护初始扩展加载的共享 `Future` 门控，`handle_add_worktree` 和 `handle_open_buffer_by_path` 在推进前等待该门控完成。
- **轻量语言与远端 LSP 清单通过 `web-profile` 下发**：
  - `Code.exe --server web-profile` 复用 `crates/languages` 的声明式内置语言/LSP 适配器元信息以及桌面扩展目录中的 `extension.toml` 与 `languages/*/config.toml`，输出无 grammar 的轻量语言配置、`(language_name, server_name)` 绑定清单、全局可用 LSP 适配器名清单及内置语言 `semantic_token_rules`。
  - 浏览器在 `initialize` 阶段于工作区和标签页恢复前完成注册：对已编译进 Web 的 5 种语言（`rust`、`go`、`regex`、`gitcommit`、`tsx`）保留本地 Tree-sitter grammar 并补齐其远端 LSP 适配器；对其余内置语言和桌面已装扩展语言注册无 grammar 的 `LanguageConfig` 与对应的 `RemoteLanguageServer` 占位适配器。
- **放开 Web 入站格式化协议**：移除 `crates/remote_server/src/server.rs` 中对保存触发 `FormatBuffers` 的空事务拦截，并将 `Payload::FormatBuffers` 加入 `browser_workspace` 入站允许列表。

## 设计视图

### 功能设计

用户通过 WheelMaker 打开已登记项目时，浏览器先获取该 Hub 当前版本的 `web-profile`，再建立与 `Code.exe --server` 的编辑连接：

1. **会话初始化**：浏览器加载与 Hub 桌面一致的完整全局设置、键位、字体，以及全部桌面内置语言和已装扩展的轻量语言配置与远端 LSP 适配器清单。Hub 端同步加载完整 `settings.json` 与桌面已装扩展，就绪后再开放工作区挂载与文件打开。
2. **打开项目与文件**：工作区打开后完整读取项目及子目录 `.zed/settings.json`、`.editorconfig`、`tasks.json` 与 `debug.json`。以 `kgcode-release-c7` 为例，打开 `.cpp`/`.h`/`.inl`/`.usf` 文件时，两端均依据项目 `file_types` 与 `languages.C++` 配置识别语言为 `C++`，Hub 仅按配置启动已安装的 `clice` 扩展而不启动 `clangd`，浏览器将 `clice` 绑定到对应 buffer，提供补全、悬浮提示、内联提示、跳转定义与诊断。
3. **保存与格式化**：用户保存文件或手动触发格式化时，遵循有效设置中的 `format_on_save` 与 `formatter` 配置在 Hub 执行并返回编辑事务，不再被静默吞掉或拒绝。
4. **运行期热更新**：在桌面或编辑器内修改 Hub 的 `settings.json` 或项目 `.zed/settings.json` 后，Hub 重新计算有效配置并通过现有连接推送更新，已打开的 Web 会话同步更新本地设置及语言服务器行为；若修改后的配置文件存在语法错误，保留上一份有效设置并通过 Toast 提示错误，不导致会话崩溃。
5. **扩展异常与降级**：单个桌面扩展损坏或加载失败时记录日志并跳过该扩展，继续加载其余有效扩展并放行启动门控，不阻塞整个 Web 工作区打开；桌面新增或卸载扩展后，用户刷新页面或重新打开项目即可按最新扩展清单生效。

### 技术设计

#### 整体方案

```mermaid
flowchart LR
    subgraph Hub["Windows Hub (Code.exe --server)"]
        CFG["settings.json / keymap.json / fonts"]
        EXT["paths::extensions_dir()<br/>(index.json + installed/)"]
        WP["web-profile 子命令<br/>完整配置 + 轻量语言/LSP清单"]
        HP["HeadlessProject<br/>set_user_settings + 扩展门控<br/>无 restrict_project_settings"]
        CFG --> WP
        EXT --> WP
        CFG --> HP
        EXT --> HP
    end

    subgraph Browser["Zed Web (WASM)"]
        GC["GlobalConfig<br/>加载完整设置与轻量语言/LSP"]
        WS["Workspace / Project::remote<br/>禁用反向 UpdateUserSettings"]
        GC --> WS
    end

    WP -- "HTTP JSON (启动一次)" --> GC
    HP -- "WebSocket RPC: UpdateUserSettings / UpdateWorktreeSettings / LSP" --> WS
    WS -- "WebSocket RPC: Buffer / LSP Query / FormatBuffers" --> HP
```

- **配置所有权**：Hub 持有磁盘上的全局与项目配置，是唯一真源。`web-profile` 负责冷启动快照；`HeadlessProject` 负责实时监听并将全局与项目变更分别经 `proto::UpdateUserSettings` 与 `proto::UpdateWorktreeSettings` 下推给浏览器。
- **扩展所有权**：桌面扩展目录由 Hub 只读扫描并加载至 `HeadlessExtensionStore`，扩展运行期工作目录与桌面 `work/` 隔离，避免并发文件锁冲突。
- **语言与 LSP 元数据所有权**：`crates/languages` 提供单一声明源，既供桌面/Hub 注册完整 `LspAdapter` 与 `semantic_token_rules`，又供 `web-profile` 导出内置语言名与适配器名，避免双份清单漂移。

#### 关键结构

1. **`web-profile` 导出结构扩展**（向后兼容旧字段 `settings`、`keymap`、`assets`）：
   - `settings`: `Option<String>` — Hub 上 `settings.json` 经 `migrator::migrate_settings` 迁移，并按 Hub 当前平台（`platform_overrides`）与发布通道（`release_channel_overrides`）合并展开后的完整有效用户配置 JSON；文件不存在时可为 `None`（浏览器沿用共享默认配置 `assets/settings/default.json`）。
   - `keymap`: `Option<String>` — 原样保留。
   - `assets`: `BTreeMap<String, String>` — 自定义字体资源，原样保留。
   - `languages`: `Vec<WebLanguageMetadata>`（默认空，保持向后兼容）：
     - `config`: 序列化后的 `LanguageConfig`（`grammar` 置空，保留 `name`、`matcher`、`line_comments`、`block_comment`、`brackets`、`tab_size`、`hard_tabs` 等编辑与识别字段）。
     - `lsp_adapters`: `Vec<String>` — 该语言默认关联的远端 LSP 适配器名列表。
     - `semantic_token_rules`: `Option<SemanticTokenRules>` — 该语言专属语义 token 规则。
   - `available_lsp_adapters`: `Vec<String>` — 全局可选的远端 LSP 适配器名列表（如 `tailwindcss-language-server`、`eslint`、`vtsls`、`typescript-language-server` 及扩展注册的适配器），供 `languages.<lang>.language_servers` 自由组合匹配。
2. **浏览器 `RemoteLanguageServer` 动态注册**：
   - 将 `crates/zed_web_workspace` 中的 `RemoteLanguageServer(&'static str)` 调整为持有 `Arc<str>`（或 `LanguageServerName`），从而可按 `web-profile` 提供的任意内置/扩展 LSP 名称动态注册，替代原先仅硬编码的 `rust-analyzer` 和 `gopls`。
   - 对已编译本地 Tree-sitter grammar 的 5 种语言，注册时优先沿用本地 grammar 与查询文件，仅补齐额外远端 LSP 适配器与 `semantic_token_rules`；其余语言以无 grammar 方式注册轻量 `Language`，避免影响现有 5 种语言的高亮行为。
3. **Hub 初始扩展就绪门控**：
   - `HeadlessProject` 在 `browser_workspace == true` 时保存 `initial_extensions_ready: Shared<Task<()>>`（非浏览器模式为 `Task::ready(()).shared()`）。
   - 门控任务在 `HeadlessProject::new_with_scope` 中立即启动，遍历桌面已装扩展目录并逐个加载（单扩展失败记录错误日志后继续），完成后通知扩展变更并解除门控。

#### 实现流程

1. **启动与初始化**：
   - Hub 响应 `web-profile`：读取 `paths::settings_file()`，执行 `migrator::migrate_settings` 并按 Hub 当前 `platform_overrides`（如 Windows）与 `release_channel_overrides` 展开有效用户设置（解析失败时回退保留原文本并记录告警，不崩溃），消除 WASM 端无 `migrator` 且 `env::consts::OS` 非 `windows` 导致的覆写差异；同时汇总 `crates/languages` 内置语言清单与 `paths::extensions_dir()` 中已装扩展的 `languages/*/config.toml`、`manifest.language_servers`，组装 JSON 输出。
   - 浏览器启动 `launch_workspace` → `initialize`：解析 `GlobalConfig`，将完整 `settings` 传入 `SettingsStore::set_user_settings`；按 `web-profile` 注册轻量语言、本地既有 5 种 grammar、`RemoteLanguageServer` 适配器与 `semantic_token_rules`；加载键位与字体。
   - Hub 启动 `run_application(..., browser_workspace = true)`：
     - `initialize_settings` 同步阻塞读取首次 `paths::settings_file()`，在 `browser_workspace` 模式下调用 `set_user_settings`（非 `browser_workspace` 保持 `set_server_settings` 兼容 SSH 远程编辑），随后在后台监听文件变化，每次成功更新后通过 `session.send(proto::UpdateUserSettings { ... })` 下推浏览器（同样附带迁移与 OS 覆写标准化后的文本）。
     - `HeadlessProject::new_with_scope` 创建 `SettingsObserver::new_local(..., watch_global_configs = true, ...)` 且不再调用 `restrict_project_settings()`；启动桌面扩展加载任务并持有 `initial_extensions_ready` 门控。
2. **工作区挂载与文件打开**：
   - `handle_add_worktree` 与 `handle_open_buffer_by_path` 首先 `await` `initial_extensions_ready`，确保所有桌面已装扩展（如 `clice`）的语言与 LSP 适配器均已注册到 `LanguageRegistry` 和 `LspStore`。
   - `SettingsObserver` 完整扫描工作区 `.zed/settings.json`、`tasks.json`、`debug.json` 与 `.editorconfig`，写入 Hub `SettingsStore` 并经既有 `proto::UpdateWorktreeSettings` 同步给浏览器。
   - 打开文件时，Hub 侧与浏览器侧基于同一份全局+项目有效配置及语言注册表完成语言识别，Hub 启动项目所选 LSP（如 `clice`）并通知浏览器，浏览器通过已注册的 `RemoteLanguageServer` 绑定该服务器能力。
3. **格式化与配置热更新**：
   - 浏览器保存或手动格式化时发送 `proto::FormatBuffers`，`server.rs` 放行并由 `HeadlessProject` 按有效配置执行格式化返回事务。
   - 运行期修改 Hub `settings.json`：Hub 监听触发 `set_user_settings` 更新本地有效设置并发送 `proto::UpdateUserSettings` 给浏览器；浏览器侧 `SettingsObserver::handle_update_user_settings` 更新本地 `SettingsStore` 并刷新窗口，且因 Web 模式禁用上游回推（`SettingsObserver::new_remote` 在 WASM 下不注册向上游发送 `UpdateUserSettings` 的监听器），不存在回环覆盖。
   - 运行期修改项目 `.zed/settings.json`：沿用既有 `SettingsObserver` 本地监听与 `UpdateWorktreeSettings` 下推链路，两端同步生效。

### 预估改动面

- `crates/languages`：抽离并暴露内置语言、默认 LSP 适配器、全局可用 LSP 适配器及 `semantic_token_rules` 的轻量元数据查询入口，供 `languages::init` 与 `web_profile` 共用。
- `crates/remote_server`：
  - `src/web_profile.rs`：取消设置白名单与 `format_on_save: "off"`，接入设置迁移与 Hub OS 覆写标准化，新增轻量语言与远端 LSP 清单导出及单元测试。
  - `src/server.rs`：`browser_workspace` 下改用 `set_user_settings` 并向浏览器热推 `UpdateUserSettings`；放开 `FormatBuffers` 入站请求。
  - `src/headless_project.rs`：移除 `browser_workspace` 的 `restrict_project_settings()` 与 `watch_global_configs` 关闭；新增桌面扩展目录加载与 `initial_extensions_ready` 启动门控。
- `crates/extension_host`：在 `src/headless_host.rs` 提供从桌面已安装扩展目录加载适用扩展的能力（复用 `ExtensionManifest` 校验与筛选逻辑，隔离工作目录，跳过纯主题/纯图标扩展，容错单扩展失败）。
- `crates/project`：在 `src/project_settings.rs` 调整 `SettingsObserver::new_remote`，在 WASM/Web 客户端禁用反向推送 `UpdateUserSettings`（保留接收 Hub 推送），确保单向真源。
- `crates/zed_web_workspace`：`src/global_config.rs` 与 `src/zed_web_workspace.rs` 解析并注册完整配置、轻量语言配置、动态 `RemoteLanguageServer` 与 `semantic_token_rules`，保留现有 5 种语言的本地 grammar。
- `script/windows-local-web/web_profile.py`：若本地开发脚本仍用于自测，确认与新 `web-profile` 字段兼容（缺失新字段时浏览器安全回退）。
- **测试范围**：`remote_server`（`web_profile` 导出、配置热更新、扩展门控、`FormatBuffers` 放行）、`extension_host`（桌面目录加载与容错）、`project`（设置单向同步与非受限项目配置）、`zed_web_workspace` WASM 编译校验，以及在 `kgcode-release-c7` 上进行桌面与 Web 端到端实测。
- **wiki 目标**：不更新 wiki（当前仓库未维护 `docs/wiki/`）。

## 验收

- 全局与项目配置完整加载对齐桌面 → 打开 `kgcode-release-c7` 时，Hub 与浏览器有效设置中的 `languages`、`lsp`、`file_types`、`file_scan_exclusions`、`format_on_save`、`.editorconfig` 及项目 `tasks.json`/`debug.json` 与桌面 Zed 完全一致，不再出现白名单裁切或强制 `format_on_save: "off"`；通过 `web-profile` 单元测试、`remote_server` 集成测试及 `kgcode-release-c7` 桌面/Web 有效配置对照日志验证。
- 桌面已安装扩展加载与启动门控 → 在未预先同步 `remote_extensions` 的环境中通过 Web 打开 `kgcode-release-c7` 并首次打开 `.cpp`/`.h` 文件，Hub 仅启动已安装的 `clice` 扩展且不启动 `clangd`，进程列表中无因 Web 会话触发的 `clangd.exe`；通过 `HeadlessProject` 扩展门控自动化测试及连接 `kgcode-release-c7` 后的进程与日志检查验证。
- 浏览器侧远端 LSP 能力可用 → 在 Web 中打开 `kgcode-release-c7` 的 `.cpp`/`.h`/`.inl`/`.usf` 及 `.Build.cs` 等文件，状态栏识别正确语言名，LSP 菜单显示对应服务器（如 `clice`），且补全、悬浮提示、跳转定义与诊断正常返回，同时既有 Rust/Go/TSX 等 5 种语言的本地语法高亮无回归；通过浏览器端实测与自动化测试验证。
- 保存格式化与手动格式化可用 → 在配置了格式化器与 `format_on_save: "on"` 的项目中保存或手动触发格式化，文件按格式化结果更新落盘，不再返回空操作或 Forbidden 错误；通过 `remote_server` 协议测试与 Web 保存实测验证。
- 全局与项目配置运行期热更新 → 在 Web 会话保持打开期间修改 Hub 的 `settings.json` 或项目 `.zed/settings.json`，Hub 与浏览器无需刷新即生效（且浏览器不会反向覆盖 Hub 配置）；写入非法 JSON 时保留旧有效配置并弹出错误 Toast；通过 `remote_server` 集成测试及运行期实测验证。
- 扩展容错与桌面扩展增删刷新生效 → 桌面扩展目录含纯主题/纯图标扩展或单个损坏扩展时，Web 会话正常启动并加载其余有效扩展；在桌面新增或卸载扩展后刷新 Web 页面，新清单生效；通过 `extension_host` / `web_profile` 单元测试验证。
- 兼容与体积约束 → 不修改 WheelMaker 仓库即可正常启动 Zed Web；`web-profile` 新增元数据后首屏冷启动增量极小且不突破既有传输预算；通过 `cargo test`、`wasm32-unknown-unknown` 构建与实际包体/profile 大小测量验证。
