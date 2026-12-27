//! 实例本地正向代理：Chrome 经 `--proxy-server` 接入，hosts 查表在代理内完成，
//! 绕过 Chrome DNS 缓存 → 规则热更新即刻生效（替代启动时固化、无法热更新的 host resolver 规则注入）。
//! 端口由 InstanceService 分配并落库 instances.proxy_port，重启复用。
//! 未命中规则的可选上游代理见 [`upstream`]（Settings 全局一项，命中规则永远直连映射 IP）。
//! 代理套组的本地映射 / 远程改写 / 实例级上游：规则语义在 `domain::proxy_rules`，
//! 本层只做明文 HTTP 的执行与热替换（策略字段级更新，hosts / maps / upstream 互不覆盖）。

mod log;
mod manager;
mod server;
mod upstream;

pub use log::{ProxyLogMeta, ProxyLogStore};
pub use manager::{HostHitView, InstancePolicy, InstanceProxyConfig, ProxyManager, ProxyRegistry, ProxyStatsView};
pub use upstream::parse_upstream;
