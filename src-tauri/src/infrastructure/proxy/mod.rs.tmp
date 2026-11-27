//! 实例本地正向代理：Chrome 经 `--proxy-server` 接入，hosts 查表在代理内完成，
//! 绕过 Chrome DNS 缓存 → 规则热更新即刻生效（替代启动时固化、无法热更新的 host resolver 规则注入）。
//! 端口由 InstanceService 分配并落库 instances.proxy_port，重启复用。

mod manager;
mod server;

pub use manager::{ProxyManager, ProxyRegistry};
