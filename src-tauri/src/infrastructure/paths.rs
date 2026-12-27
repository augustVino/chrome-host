/// 运行时路径唯一定义处。
/// 禁止在业务代码中散落拼接路径，一律经由本结构。
#[derive(Debug, Clone)]
pub struct AppPaths {
    /// Tauri app_data_dir
    pub root: std::path::PathBuf,
}

impl AppPaths {
    pub fn new(root: std::path::PathBuf) -> Self {
        AppPaths { root }
    }

    pub fn db_file(&self) -> std::path::PathBuf {
        self.root.join("manager.db")
    }

    /// 日志目录：`<root>/logs`（Windows release 写文件日志用）
    pub fn log_dir(&self) -> std::path::PathBuf {
        self.root.join("logs")
    }

    /// 日志文件：`<root>/logs/chrome-host.log`（轮转旧文件为 `.log.old`）。
    /// 调用点只在 Windows release（main.rs 的文件日志初始化），其它平台编译期无引用
    #[allow(dead_code)]
    pub fn log_file(&self) -> std::path::PathBuf {
        self.log_dir().join("chrome-host.log")
    }

    /// 代理归因日志目录：`<root>/logs/proxy`
    pub fn proxy_log_dir(&self) -> std::path::PathBuf {
        self.log_dir().join("proxy")
    }

    /// 单实例代理日志：`<root>/logs/proxy/<ins_id>.jsonl`（一行一条 JSON）
    pub fn proxy_log_file(&self, ins_id: &str) -> std::path::PathBuf {
        self.proxy_log_dir().join(format!("{ins_id}.jsonl"))
    }

    /// 删除实例的代理日志文件（best-effort，NotFound 容忍）
    pub fn remove_proxy_log(&self, ins_id: &str) {
        let path = self.proxy_log_file(ins_id);
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("清理实例代理日志失败（继续）: {} - {e}", path.display());
            }
        }
    }

    pub fn environments_root(&self) -> std::path::PathBuf {
        self.root.join("environments")
    }

    pub fn environment_dir(&self, env_id: &str) -> std::path::PathBuf {
        self.environments_root().join(env_id)
    }

    pub fn instances_root(&self, env_id: &str) -> std::path::PathBuf {
        self.environment_dir(env_id).join("instances")
    }

    /// 实例独立 profile：<root>/environments/<env_id>/instances/<ins_id>
    pub fn instance_profile(&self, env_id: &str, ins_id: &str) -> std::path::PathBuf {
        self.instances_root(env_id).join(ins_id)
    }

    /// 登录态母本：<root>/environments/<env_id>/login-profile
    pub fn login_profile_dir(&self, env_id: &str) -> std::path::PathBuf {
        self.environment_dir(env_id).join("login-profile")
    }

    /// 删除实例的物化扩展目录（best-effort，NotFound 容忍）。
    /// 实例删除编排（instance/environment service 两处）共用，与写入点
    /// （extension_service 物化管道）同源拼接，防漂移
    pub fn remove_instance_generated_extensions(&self, ins_id: &str) {
        let dir = generated_extensions_dir(&self.root, ins_id);
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("清理实例物化扩展目录失败（继续）: {} - {e}", dir.display());
            }
        }
    }

    /// 孤儿对账兜底（启动编排调用）：删 generated-extensions/ 下不在存活实例集
    /// 的顶层目录，返回删除数。历史残留（删除编排缺满前遗留）一次清
    pub fn prune_orphan_generated_extensions(&self, live_ins_ids: &[String]) -> usize {
        let root = self.root.join("generated-extensions");
        let Ok(entries) = std::fs::read_dir(&root) else {
            return 0; // 目录不存在 = 无孤儿
        };
        let live: std::collections::HashSet<&str> =
            live_ins_ids.iter().map(String::as_str).collect();
        let mut removed = 0;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if live.contains(name.as_str()) {
                continue;
            }
            match std::fs::remove_dir_all(entry.path()) {
                Ok(()) => {
                    tracing::info!("[extensions] 清理孤儿物化目录: {name}");
                    removed += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!("清理孤儿物化目录失败（继续）: {name} - {e}"),
            }
        }
        removed
    }

    /// 实例私有 Cookie 导出（关闭时尽力导出，随实例目录生命周期自动清理）。
    /// 保险库文件布局（session-vault.json / history）定义于 session_vault.rs，不经由本结构
    pub fn instance_cookies(&self, env_id: &str, ins_id: &str) -> std::path::PathBuf {
        self.instance_profile(env_id, ins_id).join("chrome-host-cookies.json")
    }

    pub fn host_id_file(&self) -> std::path::PathBuf {
        self.root.join(HOST_ID_FILE)
    }

    /// 每次启动生成新标识并原子覆写（tmp + rename）。调用点：main.rs 启动装配，须早于 API 起来——
    /// 保证 API 能返回 hostId 时文件必已存在。
    ///
    /// 为什么不「存在则不重写」：数据目录会随 Migration Assistant / 备份恢复被整体克隆到另一台
    /// 机器，持久化标识等于把身份一起复制过去（同机误判）。每启动重写把窗口收窄到
    /// 「主机运行中被克隆、且另一端的应用从未启动」。
    pub fn write_host_id(&self) -> std::io::Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        let tmp = self.root.join(format!("{HOST_ID_FILE}.tmp-{}", std::process::id()));
        std::fs::write(&tmp, &id)?;
        match std::fs::rename(&tmp, self.host_id_file()) {
            Ok(()) => Ok(id),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    /// 读标识（API 侧每份快照读一次；文件是唯一事实源，不缓存——与 CLI 读到的永远同一份）。
    pub fn read_host_id(&self) -> Option<String> {
        read_host_id_from(&self.host_id_file())
    }
}

/// 主机标识文件名（数据目录内）。API 经 /api/v1/health 原样透出，CLI 读**本地**同名文件比对：
/// 相等 = CLI 与应用同机，本地路径可直接用于 page upload 等主机侧操作。
/// 格式契约（长度上限 / trim / 非空）两侧必须一致：CLI 侧镜像实现在 crates/cli diag.rs `read_host_id`。
pub const HOST_ID_FILE: &str = "host-id";
/// 读取上限：UUID 36 字符；上限只防异常 / 恶意大文件（路径经 API 传到远端 CLI，属不可信输入）。
const HOST_ID_MAX_LEN: u64 = 256;

/// 读标识：仅普通文件、至多 HOST_ID_MAX_LEN 字节、trim 后非空；否则 None。
/// 先 stat 再 open：FIFO 的 open 会阻塞到有写者为止，不能等 open 之后再判类型。
fn read_host_id_from(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    let md = std::fs::metadata(path).ok()?;
    if !md.is_file() || md.len() > HOST_ID_MAX_LEN {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(HOST_ID_MAX_LEN + 1)
        .read_to_string(&mut text)
        .ok()?;
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// 实例物化扩展目录：<data_root>/generated-extensions/<ins_id>。
/// 自由函数（extension_service 持 data_root 而非 AppPaths）；唯一拼接源，
/// AppPaths 的清理/对账方法与物化写入点都经由这里
pub fn generated_extensions_dir(data_root: &std::path::Path, ins_id: &str) -> std::path::PathBuf {
    data_root.join("generated-extensions").join(ins_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ins_dir(root: &std::path::Path, ins_id: &str) -> std::path::PathBuf {
        let dir = generated_extensions_dir(root, ins_id);
        std::fs::create_dir_all(dir.join("environment-label")).unwrap();
        std::fs::write(dir.join("environment-label").join("manifest.json"), "{}").unwrap();
        dir
    }

    /// 删除编排：实例物化目录整体移除；目录不存在视为已清理（NotFound 容忍，
    /// 重复删除幂等）
    #[test]
    fn remove_instance_generated_extensions_is_idempotent() {
        let root = std::env::temp_dir().join(format!("cem-paths-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::new(root.clone());
        let dir = ins_dir(&root, "ins_a");
        assert!(dir.is_dir());
        paths.remove_instance_generated_extensions("ins_a");
        assert!(!dir.exists());
        paths.remove_instance_generated_extensions("ins_a"); // 幂等：不 panic 不告警路径
    }

    /// 启动对账：孤儿目录删除、存活实例目录保留、根目录不存在静默 0
    #[test]
    fn prune_removes_orphans_keeps_live() {
        let root = std::env::temp_dir().join(format!("cem-paths-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::new(root.clone());
        let live = ins_dir(&root, "ins_live");
        let orphan = ins_dir(&root, "ins_gone");

        let removed = paths.prune_orphan_generated_extensions(&["ins_live".to_string()]);
        assert_eq!(removed, 1);
        assert!(live.exists(), "存活实例目录不误删");
        assert!(!orphan.exists(), "孤儿目录被清");

        let none = std::env::temp_dir().join(format!("cem-paths-{}", uuid::Uuid::new_v4()));
        assert_eq!(AppPaths::new(none).prune_orphan_generated_extensions(&[]), 0, "根目录不存在 → 0");
    }

    /// 代理日志路径：`<root>/logs/proxy/<ins_id>.jsonl`；删除幂等（NotFound 容忍）
    #[test]
    fn proxy_log_path_and_remove() {
        let paths = temp_paths("proxy-log");
        let file = paths.proxy_log_file("ins_a");
        assert_eq!(file, paths.root.join("logs").join("proxy").join("ins_a.jsonl"));
        assert_eq!(paths.proxy_log_dir(), paths.root.join("logs").join("proxy"));
        std::fs::create_dir_all(paths.proxy_log_dir()).unwrap();
        std::fs::write(&file, "{\"kind\":\"hosts\"}\n").unwrap();
        paths.remove_proxy_log("ins_a");
        assert!(!file.exists());
        paths.remove_proxy_log("ins_a"); // 幂等
        paths.remove_proxy_log("never_existed");
    }

    fn temp_paths(tag: &str) -> AppPaths {
        let root = std::env::temp_dir().join(format!("cem-paths-host-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        AppPaths::new(root)
    }

    /// 写入 → 可读回同一标识；无临时文件残留；再写一次标识必变（每启动重生成，防克隆误判）
    #[test]
    fn host_id_is_regenerated_per_write_and_leaves_no_tmp() {
        let paths = temp_paths("regen");
        assert!(paths.read_host_id().is_none(), "未写入 → None");
        let a = paths.write_host_id().unwrap();
        assert_eq!(paths.read_host_id().as_deref(), Some(a.as_str()));
        assert_eq!(a.len(), 36, "UUID v4 文本形态");
        let b = paths.write_host_id().unwrap();
        assert_ne!(a, b, "每次写入重生成");
        assert_eq!(paths.read_host_id().as_deref(), Some(b.as_str()));
        let leftovers: Vec<_> = std::fs::read_dir(&paths.root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("host-id."))
            .collect();
        assert!(leftovers.is_empty(), "不得残留临时文件：{leftovers:?}");
    }

    /// 读取契约：trim 后非空；空文件 / 目录 / 超限文件一律 None（CLI 侧镜像实现须与此一致）
    #[test]
    fn host_id_read_rejects_invalid_shapes() {
        let paths = temp_paths("shapes");
        std::fs::write(paths.host_id_file(), "  abc\n").unwrap();
        assert_eq!(paths.read_host_id().as_deref(), Some("abc"), "两侧以 trim 后的值比对");
        std::fs::write(paths.host_id_file(), "  \n").unwrap();
        assert!(paths.read_host_id().is_none(), "空白 → None");
        std::fs::write(paths.host_id_file(), "x".repeat(300)).unwrap();
        assert!(paths.read_host_id().is_none(), "超限 → None");
        std::fs::remove_file(paths.host_id_file()).unwrap();
        std::fs::create_dir(paths.host_id_file()).unwrap();
        assert!(paths.read_host_id().is_none(), "非普通文件 → None");
    }

    /// FIFO 的 open 会阻塞到有写者为止：必须 stat 在前、按类型拒绝。读在子线程里跑并限时——
    /// 若实现回退成先 open，此处会超时失败而不是挂死整个测试进程。
    #[cfg(unix)]
    #[test]
    fn host_id_read_does_not_block_on_fifo() {
        let paths = temp_paths("fifo");
        let fifo = paths.host_id_file();
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(paths.read_host_id());
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("读取阻塞：实现先 open 后判类型");
        assert_eq!(got, None);
    }
}
