# P2 HANDOFF — 实例本地正向代理（替代 --host-resolver-rules）

分支 `feat/sc-p2-proxy`（worktree `/home/vino/Documents/github/chrome-host-wt-p2-proxy`），基于 `feat/system-chrome-proxy` = v0.7.5 `569c86e`。

## 结论

- 新增 `infrastructure/proxy/`：每实例一个 tokio 本地 HTTP 正向代理，`RwLock<HostRules>` 规则表支持热更新；Chrome 经 `--proxy-server` 接入，hosts 查表在代理内完成，绕过 Chrome DNS 缓存。
- `--host-resolver-rules` / `--no-proxy-server` / `--disable-infobars` 已从启动参数移除；`grep -rn 'host-resolver-rules\|no-proxy-server' src-tauri/src` 为空（前端 `src/pages/EnvironmentDetailPage.tsx:524`、README/docs/skills 的文案提及由 lead 统一处理，不在本任务清单）。
- `instances.proxy_port` 列（可空）+ 幂等迁移；`InstanceService` 全路径接线（create/start/stop/stop_all/delete/失败回收/启动重挂/热更新）。

## 改动文件清单（14 改 + 4 新）

| 文件 | 改动 |
|---|---|
| `src-tauri/src/infrastructure/proxy/mod.rs` **新** | 模块声明，`pub use {ProxyManager, ProxyRegistry}` |
| `src-tauri/src/infrastructure/proxy/manager.rs` **新** | `ProxyManager` trait + `ProxyRegistry`（注册表 + bind 重试 + accept loop）；7 个 `tokio::test` 真实走 TCP 回环 |
| `src-tauri/src/infrastructure/proxy/server.rs` **新** | 单连接协议：读首块（8KiB/64KiB 上限）、CONNECT 隧道、HTTP 改写、15s 建连超时；5 个单测 |
| `src-tauri/src/infrastructure/mod.rs` | `pub mod proxy;` |
| `src-tauri/src/domain/hosts.rs` | 删 `to_resolver_rules()`；新增 `lookup(host)`（归一化查表）、`from_map()`（测试用，绕过回环过滤）；2 个单测替换原 `resolver_rules_format` |
| `src-tauri/src/infrastructure/process/manager.rs` | `LaunchSpec.proxy_port: Option<u16>`；`build_args` 有代理 → `--proxy-server=http://127.0.0.1:{port}` + `--proxy-bypass-list=<-loopback>;localhost;127.0.0.1`；删 `--disable-infobars`；测试断言同步 |
| `src-tauri/src/infrastructure/process/port_allocator.rs` | `pub const PROXY_START_PORT: u16 = 18222` |
| `src-tauri/src/domain/instance.rs` | `Instance.proxy_port`、`RuntimeUpdate.proxy_port` |
| `src-tauri/src/infrastructure/db/repositories/instance_repository.rs` | insert/SELECT/map_row/update_runtime 加列；新增 `used_proxy_ports()`；1 个单测 |
| `src-tauri/src/infrastructure/db/schema.rs` | SCHEMA 加 `proxy_port INTEGER`（末尾）；`ensure_instances_proxy_port` 幂等迁移 + `init_schema` 调用；1 个迁移测试（含新旧库列序一致性断言） |
| `src-tauri/src/application/instance_service.rs` | 字段 `proxies: Arc<dyn ProxyManager>`（`new()` 第 4 参）；create 分配代理端口；`launch_and_wait` 启代理 + `LaunchSpec.proxy_port`；`ensure_port_ready` 代理端口预检；stop/stop_all/delete shutdown；新增 `reattach_proxies`、`update_hosts_runtime`、`cleanup_failed_launch` |
| `src-tauri/src/main.rs` | 装配 `ProxyRegistry` 传入；`reconcile_all` 后 `block_on(reattach_proxies())` |
| `health_service.rs` / `extension_service.rs` / `diagnostics_service.rs` / `page_service/tests.rs` / `login_profile_repository.rs` | 测试夹具补 `proxy_port: None`（共 7 处 `Instance { }` 字面量，含 instance_service/instance_repository 自身的夹具） |

## 关键决策（与任务书的差异 / 任务书留白处的选择）

1. **规则表用 `std::sync::RwLock` 而非 `tokio::sync::RwLock`**。任务书写 `RwLock<HostRules>` 未指定。读侧 `lookup` 微秒级、结果在 `.await` 前 clone 成 `String`，锁从不跨 await；`update_rules` 是同步签名，用 tokio 锁只能 `blocking_write()`（tokio 文档明令禁止在 async 上下文调用）。std 锁两个问题都消失。
2. **`shutdown` 显式 `cancel.send(true)` 再 drop handle**：accept loop 的 `changed()` 唤醒 → break → drop listener；handle drop 关闭 channel 是第二道兜底（`changed()` 在关闭时同样返回 Err）。`ProxyHandle` 无其他长期 Arc 持有者（`update_rules`/`port_of` 的 clone 均在函数内释放）。`shutdown_inner` 在 drop 后**轮询等端口释放（10ms×100，上限 1s）**——「返回即端口可绑定」是契约（stop→start 紧凑衔接、`ensure_port_ready` 预检依赖它），不能靠 reactor 下一次调度的运气。
3. **`ProxyManager` trait 手写为 dyn-compatible**（`start`/`shutdown` 返回 `Pin<Box<dyn Future + Send>>`，实现体 `start_inner`/`shutdown_inner` 是私有 `async fn`）：trait 内 `async fn` 不是 dyn compatible，任务书要求 `Arc<dyn ProxyManager>` 装配；项目无 `async-trait` 依赖且禁止新增，手写展开等价于宏输出。
4. **accept loop 用 `tokio::spawn` 而非任务书写的 `tauri::async_runtime::spawn`（与 diagnostics 不同款）**：`start` 是 `async fn`，调用方必在 runtime 内；listener 由该 runtime 创建，accept loop 必须跑在同一 runtime，否则 io 对象跨 runtime 驱动失效（测试里表现为 `shutdown` 后 listener 永不释放）。diagnostics 用 tauri 全局 runtime 是因为它从 `main` 的同步 setup 调用——本模块没有这个调用场景（`main.rs` 的 `reattach_proxies` 经 `block_on` 在 runtime 内）。
5. **同实例重复 `start` 返回 `Ok(())` 且不覆盖**（日志 warn），而非任务书暗示的报错：`reattach_proxies` 与 `launch_and_wait` 在启动对账窗口可能叠加，报错会把无害的幂等调用变成实例 error。
6. **`stop` 中 `shutdown` 在 `terminate` 之前**（按任务书）：已建立连接不断，仅停止接受新连接。
7. **bind 失败错误码 `PROXY_PORT_UNAVAILABLE`（500）**，`ensure_port_ready` 预检阶段被外部占用为 **409 同码**。与 `CDP_PORT_UNAVAILABLE` 的 500/409 分工一致。
8. **`port_allocator::allocate` 端口耗尽沿用 `CDP_PORT_UNAVAILABLE`**（冻结契约码），未为代理新增码——该分支实际几乎不可达（200 个连续端口全占）。
9. **`HostRules::lookup` 的 IPv6 方括号处理**：`[v6.test]:443` 这种 CONNECT 目标去括号后查表；但 `parse` 对 IPv6 **字面量作为 host 名**不入表（IPv6 只会作为 IP 值出现），所以 `[2606:4700::1]:443` 永远未命中 → 直连，符合预期。**`parse` 写入侧也做同款归一化**（原本只 `to_lowercase`）：`/etc/hosts` 的绝对名写法 `host.` 合法，不归一化会导致 `lookup("host")` 永远查不到——这是本次引入 `lookup` 带来的数据流一致性修复，有单测。
10. **`--proxy-bypass-list` 用 `<-loopback>`**：Chrome 对显式代理默认会把 `127.0.0.1` 也送进代理；`<-loopback>` 是 Chrome 的特殊语法（减号 = 从隐式 bypass 列表移除 loopback），再加 `localhost;127.0.0.1` 跨版本保险。CDP 端口与本地调试页必须绕开代理。
11. **bypass 与 `HostRules::parse` 剔除回环条目是一致的两道防线**：规则里不会有 `127.*`，Chrome 层也不会把回环流量送进代理。

## 协议边界（已按任务书，注释留痕在 `server.rs` 头部）

- CONNECT：查表 → 连映射 IP:port（未命中直连走系统 DNS）→ `HTTP/1.1 200 Connection Established` → `copy_bidirectional`
- 非 CONNECT：absolute-form 请求行或 `Host:` 头 → 查表 → 请求行改 origin-form、去 `Proxy-Connection` → 转发首块 → 双向 copy
- 首块 8KiB，头未完整继续读到 `\r\n\r\n`，上限 64KiB；建连 15s；读写无总超时
- **body 前缀透传（review 打回 P0 修复）**：TCP 不保证头与 body 分段到达，POST/PUT 的几百字节头 + body 在同一段是常态。`read_head` 在 `find_head_end` 后 `split_off(head_len)` 把头之后的字节存入 `Head.body_prefix`（**不得 truncate 丢弃**）；`plain_http` 发完改写后的头部再补发 `body_prefix`，然后进入双向 copy。CONNECT 无 body，`body_prefix` 恒空，路径不受影响（回归测试 `connect_has_no_body_prefix` 断言上游收到的首字节是隧道内数据而非 CONNECT 残留）。
- 不做：mock / MITM / 上游代理 / SOCKS / 规则语法

## 新增错误码 / 字段

- 错误码：`PROXY_PORT_UNAVAILABLE`（500：`proxies.start` bind 失败；409：`ensure_port_ready` 预检被外部占用）。REST/CLI/MCP 暴露由 lead 在 P4/文档阶段统一（本任务无新端点）。
- 字段：`Instance.proxyPort: number | null`（camelCase 序列化自动带出，REST `GET /instances*` 与 CLI `--json` 可见；CLI 表格/kv 未加列——不在本任务清单）。
- DB：`instances.proxy_port INTEGER`（可空；存量行 NULL）。
- 常量：`port_allocator::PROXY_START_PORT = 18222`。

## 未验证项（显式暴露）

- **无真机**：Chrome 实际带 `--proxy-server` + bypass 启动后的行为（含 `<-loopback>` 语法在正式版 Chrome 的生效、QUIC 回落、WebSocket 经 CONNECT）未验证，仅单测覆盖代理侧协议。
- `reattach_proxies` 的真实场景（应用重启 + 存活实例）未端到端验证；逻辑上依赖 `host_rules` 快照非空 + `proxy_port` 非空。
- `update_hosts_runtime` 当前无调用方（P4 的 `hosts/refresh` 端点接入），带 `#[allow(dead_code)]`——合并 P4 后应移除该 allow。
- 测试稳定性：代理 7 个 TCP 测试在 `cargo test` 默认并行下连跑 3 轮全绿；`duplicate_start` 测试的 p2 改用内核随机端口（`allocate` 的「第一个空闲」语义在并行下两次调用可能返回同一候选）。

## 与 P1 的合并注意（同文件 `instance_service.rs`）

我只碰了：imports（+2 行）、struct 字段（`process` 之后 +2 行）、`new()` 签名/构造（+2 行）、`create()` 端口分配段、`ensure_port_ready`、`launch_and_wait` 步骤 1 的 hosts 段 + 步骤 3 拼参 + `LaunchSpec` + 三处失败路径、`stop`/`stop_all_for_env`/`delete`、文件尾部新增 3 个方法、测试夹具 1 行。P1 的 `kernel` 字段与步骤 2 不在我的 diff 内，但 `cleanup_failed_launch` 替换了步骤 2 的 `mark_error` 调用——合并时步骤 2 若 P1 改了错误处理分支，需保留我的 `cleanup_failed_launch(&ins.id).await` 替换。

## 验证结果（Linux 云桌面，2026-11-27）

- `cargo build --workspace`：exit 0；**我的文件 0 新增 warning**（日志中 7 条 warning 全部为基线既有：diagnostics/extension_service/fetch_mock/profile_service/table_extract/extension_config_repository/login_profile_repository/autostart 的 unused import / unused mut，未动）。
- `cargo test --workspace`：**678 passed, 0 failed, 2 ignored**（`chrome-host-app` 552 / CLI unit 52 / CLI contract 74）。代理 TCP 测试在默认并行下连跑 3 轮全绿。
- 本任务新增单测 24 个：`proxy::server` 5、`proxy::manager` 9（真实走 127.0.0.1 回环 + 假上游，非 mock；含 body_prefix 回归 + CONNECT 无 body 确认）、`domain::hosts` 2（替换原 `resolver_rules_format` 1 个）、`instance_repository` 1、`schema` 1、`process::manager` 2（替换原 2 个）。
- 任务书验证项 `grep -rn 'host-resolver-rules\|no-proxy-server' src-tauri/src` → 空。
- **环境前置**（非本任务改动，记录给后续任务）：本机首次编译 src-tauri 需 (a) Tauri Linux 系统库（lead 已 apt 安装）；(b) `src-tauri/binaries/chrome-host-cli-<triple>` sidecar 存在（gitignored，lead 从主仓库拷入）；(c) cargo 走 `https_proxy=http://127.0.0.1:7890`（crates.io 直连 ~1.5KB/s）；(d) `cargo test` 在 hc pty 里需 `</dev/null`（CLI 既有测试的 TTY 依赖）。
- 完整日志：`/tmp/p2-build.log`、`/tmp/p2-test-full.log`。
