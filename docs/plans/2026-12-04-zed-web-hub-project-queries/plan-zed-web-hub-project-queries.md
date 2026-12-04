# Zed Web 按需浏览与 Hub 侧查找实施计划

> **For agentic workers:** REQUIRED SKILL: Use implement to execute this plan task-by-task. Respect the handed-off git_state: inherit prepared, otherwise prepare; use git-workflow for checkpoint/finalize. Steps use checkbox (`- [ ]`) syntax for tracking.

**目标** 让 Web 工作区按需获取目录、搜索结果和活动文件，在 C7 的 3 Mbps 测试中控制首屏目录下行。

**规格** [已批准的规格](../../scope/2026-12-04-zed-web-hub-project-queries.md)

**架构** Zed 服务器拥有项目工作树、编辑缓冲区和查找逻辑。WheelMaker 管理授权及可恢复的会话，浏览器保存页面、有效版本和显示状态。

**技术** Rust、Protobuf、Go、IndexedDB 及本地 Edge 测试。

**验证** 运行 Windows Rust 聚焦测试、Web WASM 检查和构建、受影响的 WheelMaker Go 包测试，并运行 C7 网络限速验收。

---

## 1. 持久化只受可恢复状态驱动

**文件** `crates/workspace/src/workspace.rs`、`crates/workspace/src/persistence.rs`。

- [x] 在现有工作区测试中验证新增文件和删除无历史的文件不会排队持久化，删除最近路径仍会排队并从数据库移除。
- [x] 用 `cargo test -p workspace test_worktree_updates_only_persist_changed_history --lib` 确认现有无关更新会排队。基线在 `_schedule_serialize_workspace.is_none()` 处按预期失败。
- [x] 让 `remove_deleted_navigation_history` 报告持久化状态是否变化，并让目录更新事件只在状态变化时排队。保持编辑器状态、退场及关闭事件原有写入路径。
- [x] 重跑新增测试和现有工作区历史测试，11 项通过。此工作单元单独提交。

## 2. 在 Hub 提供按需工作树

**文件** `crates/proto/proto/worktree.proto`、`crates/proto/proto/zed.proto`、`crates/proto/src/proto.rs`、`crates/worktree/src/worktree.rs`、`crates/remote_server/src/headless_project.rs`、`crates/remote_server/src/server.rs`、`crates/project/src/worktree_store.rs`、`crates/project_panel/src/project_panel.rs`、`script/windows-local-web/workspace_state.js`。

- [x] 实现 `ReadProjectDirectory` 的 Hub 处理。现有 Web 二进制拒绝该请求，新增的 `test_read_project_directory_pages_and_versions` 验证解析、分页、排序、哈希命中和过期游标重置。
- [ ] 在 scoped Web 工作区测试中验证 AddWorktree 后只有根描述和根页可以到达客户端。未列出的子目录可在展开、定位、展开全部和翻页时获取。记录现有连接会继续发送子目录的基线。
- [ ] 新增 Web 目录读取及订阅消息，携带工作树、规范化目录路径、过滤和排序、页边界、目录版本与事件位置。Hub 仅从授权项目工作树生成内容，同版本响应复用缓存，事件不连续时请求目录页。批次同时限制条目和字节。
- [ ] 在 Web 装配中选择按需路径，浏览器保留请求过的目录页和展开状态。Explorer 的操作继续使用服务器分配的条目标识。将子目录设置、Git 与诊断数据按路径和视图请求，确认打开活动文件时取得有效设置。
- [ ] 验证分页、外部修改、跨目录移动、缓存命中、过期游标、配置继承和项目切换。运行 `cargo test -p worktree --lib`、`cargo test -p remote_server --lib` 和 Web 目标检查，再 checkpoint。

## 3. 在 Hub 做文件名匹配

在逐步收窄目录同步之前先交付这项查询能力，使按名打开文件始终有可验证的路径。

**文件** `crates/file_finder/src/file_finder.rs`、`crates/project/src/project.rs`、`crates/project/src/project_search.rs`、`crates/remote_server/src/headless_project.rs`、`crates/proto/proto/zed.proto`。

- [ ] 在只有根页的工作区搜索深层同名文件。断言可以按路径区分并直接打开，结果上限和索引状态可观察。记录现有文件查找依赖客户端快照的基线。
- [x] 提供可取消且有条数和字节上限的 Web 查询。在后台使用现有 `PathMatchCandidateSet` 和 `fuzzy_nucleo` 排序，响应带工作树、相对路径、高亮位置与分值。现有发行版按预期拒绝新 RPC，新增的 `test_find_project_files_uses_host_worktree` 通过。
- [x] 接入 File Finder 的 Web 远程分支，沿用解析行列、最近项与选中行为。新查询替换旧查询，同时保持授权及项目筛选。Windows `cargo check -p file_finder` 通过。
- [ ] 用 `cargo test -p file_finder --lib` 和本地 Edge 查找并打开未展开文件，再 checkpoint。
  当前基线的测试代码引用已移除的 `Match::Channel`，导致测试套件编译失败。该引用已在基线 `66e986bbd7` 核实，聚焦的 Hub 查询测试可以独立执行。

## 4. 项目搜索流式返回预览

**文件** `crates/proto/proto/buffer.proto`、`crates/proto/proto/zed.proto`、`crates/project/src/project_search.rs`、`crates/remote_server/src/headless_project.rs`、`crates/search/src/search_panel.rs`、`crates/search/src/project_search.rs`。

- [ ] 对大文件与同名文件采集项目搜索消息，断言预览期没有 `CreateBufferForPeer` 正文且命中位置准确，记录现有搜索会发送缓冲区的基线。
- [ ] 在 Hub 使用现有 `SearchQuery` 计算匹配，按请求流式发送路径、版本、命中范围和受限上下文。提供取消、继续读取上下文和版本验证的替换操作。
- [ ] 将 Search 侧栏和搜索编辑页接到结果流。点开结果时请求正文并定位。结果过期时重新匹配或反馈冲突。
- [ ] 运行 `cargo test -p search --lib` 中的项目搜索和侧栏测试，并在 Edge 检查取消、多行、中文、CRLF 与替换，再 checkpoint。

## 5. 远程编辑缓冲区查找

**文件** `crates/proto/proto/buffer.proto`、`crates/project/src/buffer_store.rs`、`crates/remote_server/src/headless_project.rs`、`crates/editor/src/items.rs`、`crates/search/src/buffer_search.rs`。

- [ ] 对带未保存改动的远程文件验证服务器返回范围生效，晚到的旧编辑版本或旧查询不能覆盖新高亮。对照现有浏览器匹配路径。
- [ ] 加入带缓冲区 ID、编辑版本、选区和查询选项的请求。在 Hub 等待所需版本后匹配，限制消息体积并支持取消。浏览器校验版本，沿用编辑器导航、范围高亮和替换动作。
- [ ] 验证替换、撤销、离线提示和连接恢复后的草稿查找，运行 `cargo test -p search --lib buffer_search` 及 Web 检查，再 checkpoint。

## 6. 续接与标签按需恢复

**文件** WheelMaker 的 `server/hub/zed_workspace.go`、`server/registry/services/zed/workspaces.go`、`server/shared/zed/workspace.go`。Zed 的 `crates/remote_server/src/server.rs`、`crates/remote/src/remote_client.rs`、`crates/zed_web_workspace/src/windows_loopback.rs`、`script/windows-local-web/wheelmaker.html`、`script/windows-local-web/workspace_state.js`、`crates/workspace/src/workspace.rs`。

- [ ] 为同设备同标签刷新、短暂断线、并行标签、过期及撤销准备测试。确认当前 WebSocket 中断会结束子进程并从头建立索引。
- [ ] 将授权后逻辑会话和每条连接分开。Hub 保留有效进程及索引，重连凭新授权获取原会话，释放过期会话。新页面协商投影和编辑状态，旧浏览器标签的草稿保留在该标签的作用域。
- [ ] 仅恢复活动文件正文，切换其他标签时加载。验证已记忆的目录恢复优先使用仍有效的版本和游标。
- [ ] 用 WheelMaker 的隐藏窗口 Go 测试执行器测试 `./hub`、`./registry/services/zed` 和 `./shared/zed` 相关用例，并运行 Edge 刷新和断线流程，再 checkpoint。

## 7. 完整验收

- [ ] 构建实际 Windows 服务器和 Web WASM。运行 `cargo check -p zed_web_workspace --target wasm32-unknown-unknown` 及 Windows `cargo check -p zed`。用本地打包脚本生成配套资产供 C7 验收。
- [ ] 用 C7 和浏览器 3 Mbps 截取冷暖启动、目录展开、后台静置、查找、恢复标签、连接续接的实际时间和字节。确认热缓存首屏工作树消息不超过 128 KiB，随后只随请求和目录变更增长。分别记录 WASM、SQLite、项目设置、正文、Git 和诊断的流量。
- [ ] 覆盖 Hub 重启、权限撤销、两个 Web 标签、桌面和 SSH，并按实际交付结果更新项目面板和查找文档。对照每条规格验收保存真实证据。
- [ ] 对两个仓库执行 Git finalize，核对对应远端提交。
