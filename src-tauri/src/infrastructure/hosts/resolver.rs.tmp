//! hosts 拉取与合并。
//! 关键决策：reqwest 强制 `no_proxy()`——hosts 源常为内网地址，
//! 不能被终端代理环境变量劫持，并补齐双超时防挂起。

use std::time::Duration;

use once_cell::sync::Lazy;

use crate::domain::hosts::HostRules;
use crate::domain::environment::HostsSource;
use crate::error::AppError;

static CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("构建 hosts HTTP 客户端失败")
});

const LOCAL_HOSTS_PATH: &str = "/etc/hosts";

/// 读取本地 hosts 打底；读不到（权限/平台差异）返回空映射，不阻断启动
pub fn read_local_hosts() -> HostRules {
    std::fs::read_to_string(LOCAL_HOSTS_PATH)
        .map(|text| HostRules::parse(&text))
        .unwrap_or_default()
}

/// 拉取远程 hosts；非 2xx 显式报错
pub async fn fetch_remote(url: &str) -> Result<HostRules, AppError> {
    let resp = CLIENT
        .get(url)
        .send()
        .await?
        .error_for_status()
        .map_err(|e| {
            AppError::business(500, "HOSTS_FETCH_FAILED", format!("HTTP 请求失败: {e}"))
        })?;
    let text = resp.text().await?;
    Ok(HostRules::parse(&text))
}

/// 解析实例要注入的 HostRules（local / remote 同构：源自身非空才继续，本地 /etc/hosts 打底，源同名覆盖）：
/// - None → Ok(None)（不注入）
/// - Local(text) → 文本解析后为空（全注释/全无效）→ HOSTS_EMPTY；否则与 /etc/hosts 合并
/// - Remote(url) → 现拉后同样「源自身为空 → HOSTS_EMPTY」；拉取失败 → HOSTS_FETCH_FAILED
///   （不接受缓存降级，由调用方决定：Instance 启动即失败，不起"缺环境"实例）
///
/// 「源自身为空」独立于「合并后为空」判定（why）：/etc/hosts 打底是代理必须承担的
/// （走 --proxy-server 后 Chrome 不再查系统 hosts），但它不是用户配的源——用户填了空文本
/// 却靠打底通过创建校验，启动时才发现没规则，违背前移校验目的。原代码只判合并后非空，
/// 本机 /etc/hosts 有非回环条目时空源也能过，v0.8.0 一并修（remote 同样适用）。
///
/// 创建/编辑环境时的前移校验也走本函数（environment_service），保证「创建时能过」
/// 与「启动时能起」是同一套语义，不会出现校验通过但启动失败的裂缝。
pub async fn resolve(source: &HostsSource) -> Result<Option<HostRules>, AppError> {
    let source_rules = match source {
        HostsSource::None => return Ok(None),
        HostsSource::Local(text) => HostRules::parse(text),
        HostsSource::Remote(url) => match fetch_remote(url).await {
            Ok(r) => r,
            Err(e) => {
                return Err(AppError::business(
                    500,
                    "HOSTS_FETCH_FAILED",
                    format!("拉取 DNS 配置失败({url}): {e}"),
                ))
            }
        },
    };

    merge_or_empty(&read_local_hosts(), &source_rules, source)
}

/// 源自身判空 + 合并（纯函数，便于不依赖本机 /etc/hosts 地单测）。
/// 源自身为空 → HOSTS_EMPTY，不管 local_base 是否有内容（见 resolve 注释 why）。
/// 源非空时合并结果必非空，无需再判合并后空。
fn merge_or_empty(
    local_base: &HostRules,
    source_rules: &HostRules,
    source: &HostsSource,
) -> Result<Option<HostRules>, AppError> {
    if source_rules.is_empty() {
        let what = match source {
            HostsSource::Local(_) => "本地文本".to_string(),
            HostsSource::Remote(url) => format!("源: {url}"),
            HostsSource::None => unreachable!("resolve 对 None 已提前返回"),
        };
        return Err(AppError::business(
            500,
            "HOSTS_EMPTY",
            format!("hosts 配置为空（源无有效记录）: {what}"),
        ));
    }
    Ok(Some(HostRules::merge(local_base, source_rules)))
}

#[cfg(test)]
mod tests {
       use super::*;
    use crate::domain::hosts::HostRules;

    /// None → 不注入（不出网络、不读文件）
    #[tokio::test]
    async fn none_source_yields_none() {
        assert!(matches!(resolve(&HostsSource::None).await, Ok(None)));
    }

    /// Local：文本解析后与 /etc/hosts 合并（本地打底、文本覆盖）。
    /// 断言「文本里的条目一定在」而不是具体条数——/etc/hosts 因机器而异，
    /// 但文本条目丢失就是 bug；再断言文本条目的 IP 是文本给的（同名覆盖方向）。
    #[tokio::test]
    async fn local_text_merges_over_etc_hosts() {
        let rules = resolve(&HostsSource::Local(
            "# 内网映射\n10.7.7.7 p4-local.test\n10.7.7.8 p4-other.test\n".into(),
        ))
        .await
        .unwrap()
        .expect("有有效条目 → Some");
        let json = rules.to_snapshot_json();
        assert!(json.contains("p4-local.test") && json.contains("10.7.7.7"));
        assert!(json.contains("p4-other.test"));
        // 合并而不是替换：结果不应少于文本自身的条目数
        assert!(rules.len() >= HostRules::parse("10.7.7.7 p4-local.test\n10.7.7.8 p4-other.test\n").len());
    }

    /// Local 空文本（全注释/全无效）→ HOSTS_EMPTY，**即使 /etc/hosts 打底非空也拒绝**。
    /// 这是前移校验的核心价值：用户填了空文本就不能创建成功，不能靠打底蒙混。
    /// 直接调 merge_or_empty 传构造的 base：不依赖本机 /etc/hosts（走 resolve 整体会被
    /// 本机打底内容影响，测试结果随机器变）。
    #[test]
    fn local_empty_text_is_hosts_empty_even_with_local_base() {
        let empty = HostRules::parse("# 只有注释\n\n");
        let err = merge_or_empty(&HostRules::default(), &empty, &HostsSource::Local("".into()))
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_EMPTY");

        let base = HostRules::parse("10.9.9.9 base.test\n");
        let err = merge_or_empty(&base, &empty, &HostsSource::Local("".into())).unwrap_err();
        assert_eq!(err.code(), "HOSTS_EMPTY", "打底非空不掩盖源为空");
    }

    /// 非空源 + 打底 → 合并结果含两者（打底条目不丢，源条目在）
    #[test]
    fn nonempty_source_merges_with_local_base() {
        let base = HostRules::parse("10.9.9.9 base.test\n");
        let src = HostRules::parse("10.5.5.5 src.test\n");
        let merged = merge_or_empty(&base, &src, &HostsSource::Local("x".into()))
            .unwrap()
            .unwrap();
        assert_eq!(merged.len(), 2);
        let json = merged.to_snapshot_json();
        assert!(json.contains("base.test") && json.contains("src.test"));
    }

    /// Remote 返回纯注释（源自身为空）→ HOSTS_EMPTY，与 local 同构（原代码只判合并后非空，
    /// 本机 /etc/hosts 有条目时空内容也能过——v0.8.0 一并修）
    #[tokio::test]
    async fn remote_comment_only_body_is_hosts_empty() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let body = "# 没有任何映射\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, resp.as_bytes()).await;
        });
        let err = resolve(&HostsSource::Remote(format!("http://{addr}/hosts")))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_EMPTY");
    }

    /// Remote 拉取失败 → HOSTS_FETCH_FAILED（假上游直接关连接），不接受缓存降级
    #[tokio::test]
    async fn remote_unreachable_is_fetch_failed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // 收到连接即丢弃：客户端读响应失败
            let _ = listener.accept().await;
        });
        let err = resolve(&HostsSource::Remote(format!("http://{addr}/hosts")))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_FETCH_FAILED");
    }

    /// Remote 正常路径：本地 TcpListener 假上游回 hosts 文本 → 合并结果含其条目
    #[tokio::test]
    async fn remote_fetch_merges_text() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let body = "10.5.5.5 p4-remote.test\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, resp.as_bytes()).await;
        });
        let rules = resolve(&HostsSource::Remote(format!("http://{addr}/hosts")))
            .await
            .unwrap()
            .expect("有有效条目 → Some");
        let json = rules.to_snapshot_json();
        assert!(json.contains("p4-remote.test") && json.contains("10.5.5.5"));
    }
}
