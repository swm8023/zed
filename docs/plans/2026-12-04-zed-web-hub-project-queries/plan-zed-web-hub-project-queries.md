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
- [x] 稀疏工作区测试确认 AddWorktree 先建立只含根条目的投影，根页、子目录、定位路径和翻页按独立请求更新。
- [ ] 新增 Web 目录读取及订阅消息，携带工作树、规范化目录路径、过滤和排序、页边界、目录版本与事件位置。Hub 仅从授权项目工作树生成内容，同版本响应复用缓存，事件不连续时请求目录页。批次同时限制条目和字节。
- [x] Web 使用按需目录投影，缓存已读取的目录页，保存当前标签展开状态。子目录设置、Git 与诊断按路径和视图发送。
- [ ] 验证分页、外部修改、跨目录移动、缓存命中、过期游标、配置继承和项目切换。运行 `cargo test -p worktree --lib`、`cargo test -p remote_server --lib` 和 Web 目标检查，再 checkpoint。

## 3. 在 Hub 做文件名匹配

在逐步收窄目录同步之前先交付这项查询能力，使按名打开文件始终有可验证的路径。

**文件** `crates/file_finder/src/file_finder.rs`、`crates/project/src/project.rs`、`crates/project/src/project_search.rs`、`crates/remote_server/src/headless_project.rs`、`crates/proto/proto/zed.proto`。

- [x] 在稀疏投影中从 Hub 搜到未同步的深层同名路径。C7 实测按完整路径找到并打开 `Actor.cpp`，抓包确认正文在回车后才请求。
- [x] 提供可取消且有条数和字节上限的 Web 查询。在后台使用现有 `PathMatchCandidateSet` 和 `fuzzy_nucleo` 排序，响应带工作树、相对路径、高亮位置与分值。现有发行版按预期拒绝新 RPC，新增的 `test_find_project_files_uses_host_worktree` 通过。
- [x] 接入 File Finder 的 Web 远程分支，沿用解析行列、最近项与选中行为。新查询替换旧查询，同时保持授权及项目筛选。Windows `cargo check -p file_finder` 通过。
- [x] `cargo test -p file_finder --lib` 的 93 项用例通过。移除了基线测试辅助函数中两处已不存在的 `Match::Channel` 分支。

## 4. 项目搜索流式返回预览

**文件** `crates/proto/proto/buffer.proto`、`crates/proto/proto/zed.proto`、`crates/project/src/project_search.rs`、`crates/remote_server/src/headless_project.rs`、`crates/search/src/search_panel.rs`、`crates/search/src/project_search.rs`。

- [x] 对 130 KB 以上的测试文件验证命中坐标和受限预览，核对预览期未共享正文。旧搜索入口从 `FindSearchCandidates` 共享缓冲区，并在客户端匹配。
- [x] Hub 使用现有 `SearchQuery` 流式发送路径、内容版本与命中预览。支持取消、按需读取相邻行、拒绝过期命中，以及产生未保存事务的替换。
- [x] Search 侧栏和编辑页使用 Hub 预览。点开结果时读取正文并校验文件版本，变更后刷新旧命中。
- [ ] 运行 `cargo test -p search --lib` 中的项目搜索和侧栏测试，并在 Edge 检查取消、多行、中文、CRLF 与替换，再 checkpoint。

## 5. 远程编辑缓冲区查找

**文件** `crates/proto/proto/buffer.proto`、`crates/project/src/buffer_store.rs`、`crates/remote_server/src/headless_project.rs`、`crates/editor/src/items.rs`、`crates/search/src/buffer_search.rs`。

- [x] 远程文件测试使用含中文的未保存内容和选区，验证返回范围并拒绝过期编辑版本。C7 浏览器抓包确认 `Ctrl+F` 请求由 Hub 计算。
- [x] 文件内查找请求带缓冲区 ID、编辑版本、选区和查询选项。Hub 等待所需版本并返回有界匹配范围，浏览器按版本应用高亮和现有导航动作。
- [ ] 验证替换、撤销、离线提示和连接恢复后的草稿查找，运行 `cargo test -p search --lib buffer_search` 及 Web 检查，再 checkpoint。

## 6. 续接与标签按需恢复

**文件** WheelMaker 的 `server/hub/zed_workspace.go`、`server/registry/services/zed/workspaces.go`、`server/shared/zed/workspace.go`。Zed 的 `crates/remote_server/src/server.rs`、`crates/remote/src/remote_client.rs`、`crates/zed_web_workspace/src/windows_loopback.rs`、`script/windows-local-web/wheelmaker.html`、`script/windows-local-web/workspace_state.js`、`crates/workspace/src/workspace.rs`。

- [ ] 为同设备同标签刷新、短暂断线、并行标签、过期及撤销准备测试。确认当前 WebSocket 中断会结束子进程并从头建立索引。
- [x] Hub 保留授权会话内的进程和索引并支持附着。刷新与短断线使用不同的 RPC 握手路径。浏览器恢复各标签的展示状态和草稿。
- [x] 隔离浏览器项目中，刷新只读取活动文件。切换恢复标签才读取另一文件，目录页以已有版本验证并复用。
- [ ] 用 WheelMaker 的隐藏窗口 Go 测试执行器测试 `./hub`、`./registry/services/zed` 和 `./shared/zed` 相关用例，并运行 Edge 刷新和断线流程，再 checkpoint。

## 7. 完整验收

- [x] Windows `cargo check -p zed` 通过。Windows 服务器和优化后的 Web WASM 使用本地打包脚本生成配套 C7 预览产物。
- [ ] 用 C7 和浏览器 3 Mbps 截取冷暖启动、目录展开、后台静置、查找、恢复标签、连接续接的实际时间和字节。确认热缓存首屏工作树消息不超过 128 KiB，随后只随请求和目录变更增长。分别记录 WASM、SQLite、项目设置、正文、Git 和诊断的流量。
- [ ] 覆盖 Hub 重启、权限撤销、两个 Web 标签、桌面和 SSH，并按实际交付结果更新项目面板和查找文档。对照每条规格验收保存真实证据。
- [ ] 对两个仓库执行 Git finalize，核对对应远端提交。

## 本地验证记录

- Windows 聚焦测试通过，覆盖稀疏工作树的根页和子目录、游标版本、配置继承、索引文件查找、流式预览、过期命中拒绝替换、未保存替换和带选区的文件内查找。
- WheelMaker 的 Hub、Gateway、Registry 和共享 Zed 包的聚焦 Go 用例通过，包括同一 Hub 进程续接、并发连接拒绝、授权边界和过期回收。
- C7 本地 Edge 模拟 3 Mbps。缓存预热后的两轮，编辑器在 1.47 到 1.63 秒可用，可操作的根目录在 1.62 到 1.75 秒到达，首屏工作树数据约 3.2 KB。基线为约 39.85 MB 的全量工作树，其中最后一帧约 124 秒到达。
- 冷启动两轮为 20.95 到 24.37 秒，主 WASM 下行约 7.16 MB，热缓存该文件下行为 0 B。项目设置由约 389 KB 降到 2.7 KB。最终查找回合，精确路径在输入后约 170 毫秒出现，回车后才请求约 231 KB 的 `Actor.cpp` 缓冲区。
- 配对的第六轮预览中，冷启动编辑器 21.20 秒、首屏目录 21.39 秒，主 WASM 实际下行 7.185 MB。热缓存编辑器 2.27 秒、首屏目录 2.73 秒，主 WASM 下行 0 B。首屏工作树元数据和目录页合计 2504 字节。
- 第六轮 C7 检测到已缓存目录在相同版本时由 Hub 返回 111 字节验证响应。完整页面刷新的同进程恢复约 2.69 秒，并恢复了活动文件。刷新过程中如果目录版本变化，浏览器重新读取对应页。握手变更同时通过两项远程协议测试。
- 隔离浏览器项目中的两个 CRLF 文件含中文和共同的搜索文本。项目搜索收到两条预览和零个正文共享消息。刷新复用目录缓存，只打开 `second.cs`。切换标签后才打开 `first.cpp`。
- 最后一版 Hub 聚焦测试的 5 项用例通过，包括跨目录移动与删除、按路径定位、Git 状态摘要和打开/关闭 Git 视图、文件名查询、项目搜索版本校验以及当前缓冲区范围查找。
- 最终 Web 构建在 C7（226,348 个 Git 跟踪文件）限速 3 Mbps 时，冷缓存编辑器 21.09 秒、首屏目录 21.23 秒、主 WASM 7.190 MB。热缓存编辑器 2.00 秒、首屏目录 2.23 秒、主 WASM 0 B、首屏工作树与分页数据 2,504 B。
- 热缓存按精确路径打开 `Actor.cpp` 时，候选响应在输入后 132 毫秒返回，共 159 B。确认前未取正文，随后返回 230,560 B 缓冲区消息。Hub 首轮索引在该轮约 107 秒完成，同进程刷新约 3 秒恢复。含刷新和文件打开的整个观察窗口中，目录页和工作树元数据合计 9,555 B。
- Windows 桌面检查、工作区持久化回归、93 项文件查找、11 项 SSH/远程协议相关用例及 WheelMaker 的 Zed 相关 Go 用例通过。WheelMaker Hub 全量测试有三个基线问题，分别为启动等待、终端事件顺序和归档维护超时，已在 `main` 复现。
- Hub 内容匹配队列有界，并按计算完成顺序返回可用预览。C7 冷索引下，`Copyright Epic Games` 在输入后约 53 秒取得第一条预览，项目打开到索引可用约 75 秒。输入到首条命中的观察窗口内，搜索预览消息合计 357 B，命中文件正文传输 0 B。调整后 12 项远程与搜索回归通过。
- C7 全项目查找 `AActor::AActor` 的独立冷索引复测中，Hub 约 75 秒完成索引，输入后 170 秒内未返回首条命中。扫描和查询在 Hub 内执行，观察窗内浏览器只收到进度消息和已请求的目录数据。
- 用相同真实 C7 目录和同一构建的 Hub 直接验证包含路径过滤。指定 `Engine/Source/Runtime/Engine/Private/Actor.cpp` 后，索引可用约 0.45 秒即返回第 262 行和第 267 行两个构造函数命中，共 291 B。
- 以上为本地仿真链路的应用层抓包。点击文件与编辑相关操作另计，C7 的真实远端带宽与部署状态未参与测试。
