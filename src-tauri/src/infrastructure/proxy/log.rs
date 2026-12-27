//! 代理日志存储：内存环 + 异步落盘（JSONL，按行裁剪）。
//!
//! 落盘不阻塞转发热路径：`record` 只做「环入队 + 待写队列入队」，
//! 达到批量阈值或定时器（200ms）触发时把批次交给 `spawn_blocking` 写文件；
//! shutdown / clear / Drop 时尽力同步刷盘，保证不静默丢数据。
//!
//! 披露（不静默）：溢出丢最旧累计 `dropped`；文件超 `PROXY_LOG_FILE_MAX_LINES`
//! 裁剪最旧行累计 `truncatedLines`；`persistedLines` 报告当前文件行数；落盘失败
//! 的行累计到 `persistedFailedLines`（warn + 计数，三条落盘路径共用同一收口）。

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::watch;

use crate::domain::proxy_log::{
    ProxyKind, ProxyLogEntry, ProxyLogRing, PROXY_LOG_CAPACITY, PROXY_LOG_FILE_MAX_LINES,
};
use crate::infrastructure::lock::lock_or_poison;

/// 待写队列达到该条数立即触发一次异步落盘（否则由定时器兜底）
const FLUSH_BATCH: usize = 20;
/// 定时刷盘间隔
const FLUSH_INTERVAL: Duration = Duration::from_millis(200);

/// 日志证据边界（stats 响应的 meta 数据源）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyLogMeta {
    /// 环溢出累计丢弃条数（清日志归零）
    pub dropped: u64,
    /// 环固定容量
    pub capacity: usize,
    /// 是否配置了落盘（无数据目录的测试替身为 false）；未运行回读时同样为 true
    pub persisted: bool,
    /// 当前落盘文件行数（未运行回读时为文件总行数，含损坏行；清日志归零）
    pub persisted_lines: u64,
    /// 因文件超过上限被裁剪掉的旧行数累计（清日志归零；回读历史文件无法还原 → 0）
    pub truncated_lines: u64,
    /// 落盘失败累计行数（清日志归零）：非零 = 文件比内存环缺行，落盘证据不完整。
    /// `persistedLines` 只计成功写入的行，两者相加才是本进程经手过的行数；
    /// 代理未运行时的回读路径拿不到进程内计数，恒为 0
    pub persisted_failed_lines: usize,
}

/// 落盘文件句柄与计数：所有写操作在同一把锁下串行，epoch 防「清空后旧批次回写」
struct FileSink {
    path: PathBuf,
    write_lock: Mutex<()>,
    persisted_lines: AtomicU64,
    truncated_lines: AtomicU64,
    /// 落盘失败行数累计（见 [`ProxyLogMeta::persisted_failed_lines`]）
    persisted_failed_lines: AtomicU64,
    /// 最近一次落盘失败的原因摘要（关闭时的汇总日志用；成功写入后不清，保留最后现场）
    last_write_error: Mutex<Option<String>>,
    /// clear 递增；批次携带入队时的 epoch，不匹配即丢弃（避免清空后被在途批次写脏）
    epoch: AtomicU64,
}

impl FileSink {
    fn new(path: PathBuf) -> Self {
        let persisted_lines = count_lines(&path);
        FileSink {
            path,
            write_lock: Mutex::new(()),
            persisted_lines: AtomicU64::new(persisted_lines),
            truncated_lines: AtomicU64::new(0),
            persisted_failed_lines: AtomicU64::new(0),
            last_write_error: Mutex::new(None),
            epoch: AtomicU64::new(0),
        }
    }

    fn append_blocking(&self, epoch: u64, lines: &[String]) -> std::io::Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        let result = self.append_locked(epoch, lines);
        if let Err(e) = &result {
            self.note_write_failure(lines.len(), e);
        }
        result
    }

    /// 落盘失败的唯一收口（批量 spawn / 定时 flusher / Drop 三条路径都经
    /// [`Self::append_blocking`] 到这里）：计数 + 记最近原因 + warn。不记的话磁盘满 /
    /// 权限变更时文件缺行却毫无痕迹，证据边界失真
    fn note_write_failure(&self, lines: usize, e: &std::io::Error) {
        self.persisted_failed_lines
            .fetch_add(lines as u64, Ordering::SeqCst);
        *lock_or_poison(&self.last_write_error) = Some(e.to_string());
        tracing::warn!(
            "[proxy] 代理日志落盘失败 {lines} 行（内存环仍可读，文件缺行）: {e}"
        );
    }

    fn append_locked(&self, epoch: u64, lines: &[String]) -> std::io::Result<()> {
        let _guard = lock_or_poison(&self.write_lock);
        if self.epoch.load(Ordering::SeqCst) != epoch {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut buf = String::new();
        for line in lines {
            buf.push_str(line);
            buf.push('\n');
        }
        {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            file.write_all(buf.as_bytes())?;
        }
        let total = self
            .persisted_lines
            .fetch_add(lines.len() as u64, Ordering::SeqCst)
            + lines.len() as u64;
        if total > PROXY_LOG_FILE_MAX_LINES as u64 {
            // 行已落盘：裁剪失败只是文件暂超上限（下次追加再裁），不算落盘失败
            if let Err(e) = self.trim_locked() {
                tracing::warn!("[proxy] 代理日志超限裁剪失败（文件暂超上限，下次追加重试）: {e}");
            }
        }
        Ok(())
    }

    /// 裁剪到最新 `PROXY_LOG_FILE_MAX_LINES` 行（调用方持 write_lock）
    fn trim_locked(&self) -> std::io::Result<()> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let lines: Vec<&str> = text.lines().collect();
        let limit = PROXY_LOG_FILE_MAX_LINES;
        if lines.len() <= limit {
            self.persisted_lines.store(lines.len() as u64, Ordering::SeqCst);
            return Ok(());
        }
        let drop_n = lines.len() - limit;
        let kept = &lines[drop_n..];
        let mut out = String::new();
        for line in kept {
            out.push_str(line);
            out.push('\n');
        }
        // 原子替换：先写临时文件再 rename，避免进程中途退出留下半截 JSONL
        let tmp = self.path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        {
            let mut f = File::create(&tmp)?;
            f.write_all(out.as_bytes())?;
        }
        std::fs::rename(&tmp, &self.path)?;
        self.persisted_lines.store(kept.len() as u64, Ordering::SeqCst);
        self.truncated_lines
            .fetch_add(drop_n as u64, Ordering::SeqCst);
        Ok(())
    }

    fn truncate_blocking(&self) -> std::io::Result<()> {
        let _guard = lock_or_poison(&self.write_lock);
        // 先推进 epoch：在途旧批次拿锁后看到不匹配即放弃，避免清空后被写回
        self.epoch.fetch_add(1, Ordering::SeqCst);
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        self.persisted_lines.store(0, Ordering::SeqCst);
        self.truncated_lines.store(0, Ordering::SeqCst);
        self.persisted_failed_lines.store(0, Ordering::SeqCst);
        Ok(())
    }
}

fn count_lines(path: &Path) -> u64 {
    let Ok(file) = File::open(path) else {
        return 0;
    };
    BufReader::new(file).lines().count() as u64
}

struct PendingLine {
    epoch: u64,
    line: String,
}

/// 单实例的代理日志存储（内存环 + 可选落盘）
pub struct ProxyLogStore {
    ring: Mutex<ProxyLogRing>,
    pending: Mutex<Vec<PendingLine>>,
    sink: Option<Arc<FileSink>>,
    closed: AtomicBool,
}

impl ProxyLogStore {
    /// `path = None` 时不落盘（仅内存环；单测/无数据目录场景）
    pub fn new(path: Option<PathBuf>) -> Arc<Self> {
        Arc::new(ProxyLogStore {
            ring: Mutex::new(ProxyLogRing::new(PROXY_LOG_CAPACITY)),
            pending: Mutex::new(Vec::new()),
            sink: path.map(|p| Arc::new(FileSink::new(p))),
            closed: AtomicBool::new(false),
        })
    }

    /// 记录一条日志：环入队 + 待写队列（达阈值触发异步落盘）。任何失败都不影响转发。
    pub fn record(self: &Arc<Self>, entry: ProxyLogEntry) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let line = match self.sink {
            Some(_) => match serde_json::to_string(&entry) {
                Ok(l) => Some(l),
                Err(e) => {
                    tracing::warn!("[proxy] 日志序列化失败（仅入内存环）: {e}");
                    None
                }
            },
            None => None,
        };
        {
            let mut ring = lock_or_poison(&self.ring);
            ring.push(entry);
        }
        let Some(sink) = &self.sink else {
            return;
        };
        let Some(line) = line else {
            return;
        };
        let batch = {
            let mut pending = lock_or_poison(&self.pending);
            pending.push(PendingLine {
                epoch: sink.epoch.load(Ordering::SeqCst),
                line,
            });
            if pending.len() >= FLUSH_BATCH {
                std::mem::take(&mut *pending)
            } else {
                Vec::new()
            }
        };
        if batch.is_empty() {
            return;
        }
        let sink = Arc::clone(sink);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            // 转发热路径只做入队 + spawn，文件写入在 blocking 线程池完成；
            // 失败已在 flush_batch / sink 内告警并计数，这里无需再处理
            handle.spawn(async move {
                let _ = flush_batch(sink, batch).await;
            });
        } else {
            write_batch_sync(&sink, &batch);
        }
    }

    /// 把待写队列刷到文件（shutdown / 定时器调用）
    pub async fn flush(&self) -> std::io::Result<()> {
        let Some(sink) = &self.sink else {
            return Ok(());
        };
        let batch = {
            let mut pending = lock_or_poison(&self.pending);
            std::mem::take(&mut *pending)
        };
        if batch.is_empty() {
            return Ok(());
        }
        flush_batch(Arc::clone(sink), batch).await
    }

    /// 停止接收新条目并尽力刷盘（shutdown / destroy 调用）。关闭即定稿：有过落盘
    /// 失败时把累计缺口与最近原因汇成一行 WARN，给「证据不完整」留排障入口
    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Err(e) = self.flush().await {
            tracing::warn!("[proxy] 关闭时刷盘失败（已尽力）: {e}");
        }
        if let Some(sink) = &self.sink {
            let failed = sink.persisted_failed_lines.load(Ordering::SeqCst);
            if failed > 0 {
                let last = lock_or_poison(&sink.last_write_error).clone();
                tracing::warn!(
                    "[proxy] 代理日志关闭：累计 {failed} 行落盘失败（文件缺行），最近原因: {}",
                    last.unwrap_or_else(|| "未知".into())
                );
            }
        }
    }

    /// 清空内存环、待写队列并截断日志文件（重置 dropped/truncatedLines/persistedLines/
    /// persistedFailedLines）
    pub async fn clear(&self) -> std::io::Result<()> {
        lock_or_poison(&self.ring).clear();
        lock_or_poison(&self.pending).clear();
        let Some(sink) = &self.sink else {
            return Ok(());
        };
        let sink = Arc::clone(sink);
        blocking_io(move || sink.truncate_blocking()).await
    }

    /// 最新 `limit` 条（时间正序）；可选 kind 过滤在取尾部前应用
    pub fn snapshot(&self, limit: usize, kinds: Option<&[ProxyKind]>) -> Vec<ProxyLogEntry> {
        lock_or_poison(&self.ring).snapshot(limit, kinds)
    }

    pub fn meta(&self) -> ProxyLogMeta {
        let ring = lock_or_poison(&self.ring);
        ProxyLogMeta {
            dropped: ring.dropped(),
            capacity: ring.capacity(),
            persisted: self.sink.is_some(),
            persisted_lines: self
                .sink
                .as_ref()
                .map(|s| s.persisted_lines.load(Ordering::SeqCst))
                .unwrap_or(0),
            truncated_lines: self
                .sink
                .as_ref()
                .map(|s| s.truncated_lines.load(Ordering::SeqCst))
                .unwrap_or(0),
            persisted_failed_lines: self
                .sink
                .as_ref()
                .map(|s| saturating_usize(s.persisted_failed_lines.load(Ordering::SeqCst)))
                .unwrap_or(0),
        }
    }

    /// 定时刷盘任务：每 200ms 或收到取消信号时刷一批（取消时最后刷一次再退出）
    pub async fn run_flusher(self: Arc<Self>, mut cancel: watch::Receiver<bool>) {
        let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    // IO 失败已在 sink 内告警并计数；这里只剩 blocking 任务异常退出
                    if let Err(e) = self.flush().await {
                        tracing::warn!("[proxy] 日志定时刷盘任务异常（继续下一轮）: {e}");
                    }
                }
                _ = cancel.changed() => {
                    let _ = self.flush().await;
                    break;
                }
            }
        }
    }
}

impl Drop for ProxyLogStore {
    fn drop(&mut self) {
        // 进程退出 / 代理销毁时尽力把剩余待写条目同步落盘；失败已在 sink 内计数告警，
        // 这里绝不 panic
        let Some(sink) = &self.sink else {
            return;
        };
        // 锁中毒也取回待写队列：丢掉它们等于静默丽数据
        let pending = std::mem::take(&mut *lock_or_poison(&self.pending));
        for item in pending {
            let _ = sink.append_blocking(item.epoch, std::slice::from_ref(&item.line));
        }
    }
}

fn write_batch_sync(sink: &FileSink, batch: &[PendingLine]) {
    let mut by_epoch: Vec<(u64, Vec<String>)> = Vec::new();
    for item in batch {
        match by_epoch.iter_mut().find(|(e, _)| *e == item.epoch) {
            Some((_, lines)) => lines.push(item.line.clone()),
            None => by_epoch.push((item.epoch, vec![item.line.clone()])),
        }
    }
    for (epoch, lines) in by_epoch {
        // 失败由 append_blocking 统一计数告警
        let _ = sink.append_blocking(epoch, &lines);
    }
}

async fn flush_batch(sink: Arc<FileSink>, batch: Vec<PendingLine>) -> std::io::Result<()> {
    // blocking 任务异常退出（panic）= 整批未落盘：按失败记账告警后上抛；IO 失败在
    // append_blocking 内已记账告警，不会走到这里
    let for_failure = Arc::clone(&sink);
    let lines = batch.len();
    match blocking_io(move || {
        write_batch_sync(&sink, &batch);
        Ok(())
    })
    .await
    {
        Err(e) => {
            for_failure.note_write_failure(lines, &e);
            Err(e)
        }
        ok => ok,
    }
}

/// u64 计数对外以 usize 披露（32 位目标饱和截断，不回绕）
fn saturating_usize(v: u64) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

/// 在 blocking 线程池执行文件 IO；无 tokio runtime（同步单测）时退化为直接执行
async fn blocking_io<F>(f: F) -> std::io::Result<()>
where
    F: FnOnce() -> std::io::Result<()> + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => match handle.spawn_blocking(f).await {
            Ok(r) => r,
            Err(e) => Err(std::io::Error::other(format!("日志落盘任务失败: {e}"))),
        },
        Err(_) => f(),
    }
}

/// 读取落盘 JSONL 的尾部 `limit` 条合法条目（时间正序，跳过损坏/空行；可选 kind
/// 过滤在取尾部前应用）并返回文件总行数（含损坏行，与 [`count_lines`] 同口径；
/// 始终是物理行数，不因过滤变化）。文件不存在 → `(空, 0)`。
/// 供「代理未运行/无 handle」时回读持久化日志（分层：格式解析只在本模块）。
pub fn read_log_tail(
    path: &Path,
    limit: usize,
    kinds: Option<&[ProxyKind]>,
) -> (Vec<ProxyLogEntry>, u64) {
    let Ok(file) = File::open(path) else {
        return (Vec::new(), 0);
    };
    let mut total: u64 = 0;
    let mut tail: VecDeque<ProxyLogEntry> = VecDeque::new();
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            // 运行中文件被截断/编码异常：保留已解析的尾部，不 panic
            break;
        };
        total += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<ProxyLogEntry>(trimmed) {
            Ok(entry) => {
                if limit == 0 {
                    continue;
                }
                if let Some(ks) = kinds {
                    if !ks.contains(&entry.kind) {
                        continue;
                    }
                }
                if tail.len() >= limit {
                    tail.pop_front();
                }
                tail.push_back(entry);
            }
            Err(e) => {
                tracing::debug!("[proxy] 跳过损坏日志行（继续读取）: {e}");
            }
        }
    }
    (tail.into_iter().collect(), total)
}

/// 无运行中代理时清空指定实例的日志文件（不存在视为成功）
pub async fn truncate_log_file(path: PathBuf) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    blocking_io(move || {
        if !path.exists() {
            return Ok(());
        }
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .map(|_| ())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cem-proxy-log-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(host: &str) -> ProxyLogEntry {
        ProxyLogEntry {
            ts: "2024-03-09T16:00:00.500Z".into(),
            kind: ProxyKind::Hosts,
            method: "GET".into(),
            host: host.into(),
            url: format!("http://{host}/x"),
            status: Some(200),
            duration_ms: Some(5),
            upstream: "127.0.0.1:80".into(),
            error: None,
        }
    }

    fn file_lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// 追加落盘：定时/显式 flush 后每行一条合法 JSON；目录自动创建
    #[tokio::test]
    async fn records_append_jsonl_and_create_dir() {
        let dir = temp_dir("append");
        let path = dir.join("logs").join("proxy").join("ins_a.jsonl");
        let store = ProxyLogStore::new(Some(path.clone()));
        store.record(entry("a.example.com"));
        store.record(entry("b.example.com"));
        store.flush().await.unwrap();
        let lines = file_lines(&path);
        assert_eq!(lines.len(), 2);
        let parsed: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(parsed["host"], "a.example.com");
        assert_eq!(parsed["kind"], "hosts");
        let meta = store.meta();
        assert!(meta.persisted);
        assert_eq!(meta.persisted_lines, 2);
        assert_eq!(meta.dropped, 0);
    }

    /// 批量阈值触发异步落盘（不依赖定时器）
    #[tokio::test]
    async fn flush_threshold_writes_batch_without_timer() {
        let dir = temp_dir("batch");
        let path = dir.join("ins_b.jsonl");
        let store = ProxyLogStore::new(Some(path.clone()));
        for i in 0..FLUSH_BATCH {
            store.record(entry(&format!("h{i}.example.com")));
        }
        // 异步 write 在 blocking 线程执行：短轮询等落盘可见
        for _ in 0..100 {
            if file_lines(&path).len() == FLUSH_BATCH {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(file_lines(&path).len(), FLUSH_BATCH);
    }

    /// 文件超上限裁剪保留最新 `PROXY_LOG_FILE_MAX_LINES` 行，并披露 truncatedLines
    #[tokio::test]
    async fn file_is_trimmed_to_latest_lines() {
        let dir = temp_dir("trim");
        let path = dir.join("ins_t.jsonl");
        // 预置超限文件（上限 + 1000 行）
        let pre_lines = PROXY_LOG_FILE_MAX_LINES + 1000;
        let mut pre = String::new();
        for i in 0..pre_lines {
            pre.push_str(&format!("{{\"n\":{i}}}\n"));
        }
        std::fs::write(&path, pre).unwrap();
        let store = ProxyLogStore::new(Some(path.clone()));
        store.record(entry("last.example.com"));
        store.flush().await.unwrap();
        let lines = file_lines(&path);
        assert_eq!(lines.len(), PROXY_LOG_FILE_MAX_LINES);
        assert!(lines.last().unwrap().contains("last.example.com"), "保留最新条目");
        assert!(lines[0].contains("\"n\":1001"), "最旧 1001 行被裁剪");
        let meta = store.meta();
        assert_eq!(meta.truncated_lines, 1001);
        assert_eq!(meta.persisted_lines, PROXY_LOG_FILE_MAX_LINES as u64);
    }

    /// clear：内存环/dropped/文件全部清空并归零计数；清空后新条目仍可写
    #[tokio::test]
    async fn clear_wipes_ring_dropped_and_file() {
        let dir = temp_dir("clear");
        let path = dir.join("ins_c.jsonl");
        let store = ProxyLogStore::new(Some(path.clone()));
        store.record(entry("a.example.com"));
        store.flush().await.unwrap();
        assert_eq!(file_lines(&path).len(), 1);
        store.clear().await.unwrap();
        assert!(store.snapshot(10, None).is_empty());
        assert_eq!(store.meta().dropped, 0);
        assert_eq!(store.meta().persisted_lines, 0);
        assert_eq!(file_lines(&path).len(), 0);
        store.record(entry("b.example.com"));
        store.flush().await.unwrap();
        assert_eq!(file_lines(&path).len(), 1, "清空后可继续追加");
    }

    /// 环溢出披露：超容量后 dropped 累计、snapshot 取最新尾部
    #[tokio::test]
    async fn ring_overflow_is_disclosed_via_dropped() {
        let store = ProxyLogStore::new(None);
        for i in 0..PROXY_LOG_CAPACITY + 5 {
            store.record(entry(&format!("h{i}.example.com")));
        }
        let meta = store.meta();
        assert_eq!(meta.capacity, PROXY_LOG_CAPACITY);
        assert_eq!(meta.dropped, 5);
        let snap = store.snapshot(3, None);
        assert_eq!(snap.len(), 3);
        assert_eq!(snap[2].host, format!("h{}.example.com", PROXY_LOG_CAPACITY + 4));
    }

    /// 不落盘模式（path=None）：仅内存环，meta.persisted=false
    #[tokio::test]
    async fn memory_only_mode_has_no_file() {
        let store = ProxyLogStore::new(None);
        store.record(entry("a.example.com"));
        assert_eq!(store.snapshot(10, None).len(), 1);
        assert!(!store.meta().persisted);
        assert_eq!(store.meta().capacity, PROXY_LOG_CAPACITY);
        assert_eq!(store.meta().dropped, 0);
    }

    /// close 停止接收新条目并刷盘
    #[tokio::test]
    async fn close_flushes_and_stops_accepting() {
        let dir = temp_dir("close");
        let path = dir.join("ins_cl.jsonl");
        let store = ProxyLogStore::new(Some(path.clone()));
        store.record(entry("a.example.com"));
        store.close().await;
        assert_eq!(file_lines(&path).len(), 1);
        store.record(entry("b.example.com"));
        store.flush().await.unwrap();
        assert_eq!(file_lines(&path).len(), 1, "close 后不再接收");
    }

    /// 回读落盘尾部：跳过损坏行、保持时间正序、limit 只取最新合法条目、total 计全部行
    #[test]
    fn read_log_tail_skips_corrupt_lines_and_limits() {
        let dir = temp_dir("read-tail");
        let missing = dir.join("missing.jsonl");
        let (entries, total) = read_log_tail(&missing, 10, None);
        assert!(entries.is_empty() && total == 0, "文件不存在 → 空且 0 行");

        let path = dir.join("ins_tail.jsonl");
        let make = |host: &str, ts: &str| ProxyLogEntry {
            ts: ts.to_string(),
            kind: ProxyKind::Hosts,
            method: "CONNECT".into(),
            host: host.to_string(),
            url: format!("https://{host}:443"),
            status: None,
            duration_ms: Some(1),
            upstream: "127.0.0.1:443".into(),
            error: None,
        };
        let mut text = String::new();
        for i in 0..5 {
            text.push_str(&serde_json::to_string(&make(&format!("h{i}.example.com"), &format!("2024-03-09T16:00:0{i}.000Z"))).unwrap());
            text.push('\n');
        }
        // 在 h2 行之前整行插入损坏行，末尾追加空行（两者计入总行数、不进入结果）
        let h2 = text.find("h2.example.com").unwrap();
        let line_start = text[..h2].rfind('\n').map(|i| i + 1).unwrap_or(0);
        text.insert_str(line_start, "not-json\n");
        text.push_str("\n");
        std::fs::write(&path, &text).unwrap();

        let (entries, total) = read_log_tail(&path, 2, None);
        assert_eq!(total, 7, "5 条合法 + 1 损坏 + 1 空行 的物理行数");
        let hosts: Vec<&str> = entries.iter().map(|e| e.host.as_str()).collect();
        assert_eq!(hosts, vec!["h3.example.com", "h4.example.com"], "尾部 2 条合法，时间正序");
        let (all, _) = read_log_tail(&path, 100, None);
        assert_eq!(all.len(), 5, "损坏行被跳过但其余全部可读");
        assert_eq!(all[0].host, "h0.example.com");
        assert_eq!(all[4].ts, "2024-03-09T16:00:04.000Z");
        let (none, total) = read_log_tail(&path, 0, None);
        assert!(none.is_empty());
        assert_eq!(total, 7, "limit=0 仍披露文件总行数");
    }

    /// kind 过滤：内存环与落盘回读都先过滤再取尾部；total 仍是文件物理行数
    #[tokio::test]
    async fn kind_filter_applies_before_tail_on_ring_and_file() {
        let dir = temp_dir("kind-filter");
        let path = dir.join("ins_k.jsonl");
        let store = ProxyLogStore::new(Some(path.clone()));
        let make = |host: &str, kind: ProxyKind| {
            let mut e = entry(host);
            e.kind = kind;
            e
        };
        store.record(make("d1.example.com", ProxyKind::Direct));
        store.record(make("h1.example.com", ProxyKind::Hosts));
        store.record(make("d2.example.com", ProxyKind::Direct));
        store.record(make("e1.example.com", ProxyKind::Error));
        store.flush().await.unwrap();

        let direct = store.snapshot(10, Some(&[ProxyKind::Direct]));
        assert_eq!(
            direct.iter().map(|e| e.host.as_str()).collect::<Vec<_>>(),
            vec!["d1.example.com", "d2.example.com"]
        );
        let tail_direct = store.snapshot(1, Some(&[ProxyKind::Direct]));
        assert_eq!(tail_direct[0].host, "d2.example.com", "过滤后取尾部");
        assert_eq!(store.snapshot(2, Some(&[ProxyKind::Hosts, ProxyKind::Error])).len(), 2);
        assert!(store.snapshot(10, Some(&[])).is_empty(), "空过滤集合无匹配");

        let (hosts, total) = read_log_tail(&path, 10, Some(&[ProxyKind::Hosts]));
        assert_eq!(total, 4, "total 是文件物理行数，不因过滤变化");
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].host, "h1.example.com");
        let (tail, total) = read_log_tail(&path, 1, Some(&[ProxyKind::Direct]));
        assert_eq!(total, 4);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].host, "d2.example.com", "文件回读同样过滤后取尾部");
        let (none, total) = read_log_tail(&path, 0, Some(&[ProxyKind::Hosts]));
        assert!(none.is_empty());
        assert_eq!(total, 4, "limit=0 仍披露物理总行数");
    }

    /// 落盘失败不静默：路径不可写时 `persistedFailedLines` 累计（显式 flush 与批量阈值
    /// 触发的异步 spawn 两条路径），`persistedLines` 不虚增、内存环不受影响、
    /// `persisted` 语义不变；恢复可写后 clear 归零并能继续落盘。用「父路径是普通
    /// 文件」制造确定性失败（不依赖权限位，root / Windows 同样成立）
    #[tokio::test]
    async fn write_failures_are_counted_and_disclosed_in_meta() {
        let dir = temp_dir("write-fail");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"").unwrap();
        let store = ProxyLogStore::new(Some(blocker.join("logs").join("ins_fail.jsonl")));

        // 显式 flush 路径
        store.record(entry("a.example.com"));
        store.record(entry("b.example.com"));
        store.flush().await.unwrap();
        let meta = store.meta();
        assert!(meta.persisted, "配置了 sink 即 persisted=true（语义不变）");
        assert_eq!(meta.persisted_lines, 0, "失败的行不计入 persistedLines");
        assert_eq!(meta.persisted_failed_lines, 2, "失败行数可观测");
        assert_eq!(store.snapshot(10, None).len(), 2, "失败只在落盘，内存环不受影响");
        assert_eq!(
            serde_json::to_value(&meta).unwrap()["persistedFailedLines"],
            2,
            "对外字段名固定为 persistedFailedLines"
        );

        // 批量阈值触发的异步 spawn 路径（此前 `let _ =` 整批吞掉）
        for i in 0..FLUSH_BATCH {
            store.record(entry(&format!("h{i}.example.com")));
        }
        let expected = 2 + FLUSH_BATCH;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while store.meta().persisted_failed_lines < expected && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(store.meta().persisted_failed_lines, expected, "异步路径的失败同样计数");

        // 不落盘模式恒为 0
        assert_eq!(ProxyLogStore::new(None).meta().persisted_failed_lines, 0);

        // 恢复可写：clear 把失败计数与其它账本一起归零，之后恢复正常落盘
        std::fs::remove_file(&blocker).unwrap();
        store.clear().await.unwrap();
        assert_eq!(store.meta().persisted_failed_lines, 0, "清日志归零");
        store.record(entry("c.example.com"));
        store.flush().await.unwrap();
        let meta = store.meta();
        assert_eq!((meta.persisted_lines, meta.persisted_failed_lines), (1, 0), "恢复后正常落盘");
    }

    /// 无代理时清空日志文件；文件不存在也成功
    #[tokio::test]
    async fn truncate_log_file_handles_missing_and_existing() {
        let dir = temp_dir("trunc");
        let path = dir.join("ghost.jsonl");
        truncate_log_file(path.clone()).await.unwrap();
        assert!(!path.exists(), "不存在时不创建空文件");
        std::fs::write(&path, "x\n").unwrap();
        truncate_log_file(path.clone()).await.unwrap();
        assert_eq!(file_lines(&path).len(), 0);
    }
}
