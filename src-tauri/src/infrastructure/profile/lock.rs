//! Chrome profile 的 Singleton 锁清理（仅 infrastructure 层的文件操作纯函数）。
//!
//! 为什么需要：profile 目录下的 `lockfile` 与 `Singleton{Lock,Cookie,Socket}`
//! 是 Chrome 的进程级排他锁。正常退出时 Chrome 自清；被强杀（SIGKILL/崩溃）
//! 会留下残留，下次启动可能表现为「profile 已被占用 / 打开新窗口」。
//! 只在**确认进程已退出后**调用——进程存活时删锁等于破坏排他性，第二个 Chrome
//! 会共用同一 profile 造成 cookie/LevelDB 撕裂。

use std::path::Path;

/// Chrome 在 profile 根目录留下的 Singleton 锁文件名（macOS/Linux 布局）
const SINGLETON_LOCK_FILES: [&str; 4] = [
    "lockfile",
    "SingletonLock",
    "SingletonCookie",
    "SingletonSocket",
];

/// 删除 profile 下的 Singleton 锁文件（存在才删；删失败只 warn 不 panic）。
/// 只动这四个已知名字，其它文件（含 Chrome 数据）不受影响。
pub fn clear_singleton_locks(profile_dir: &Path) {
    for name in SINGLETON_LOCK_FILES {
        let path = profile_dir.join(name);
        // symlink_metadata 不跟随符号链接：SingletonLock/SingletonSocket 指向
        // `<hostname>-<pid>`，remove_file 删链接本身而非目标
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {
                if let Err(e) = std::fs::remove_file(&path) {
                    tracing::warn!("清理 Singleton 锁失败: {}: {e}", path.display());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("读取 Singleton 锁元数据失败: {}: {e}", path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_profile() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cem-profile-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 强杀残留的四个锁文件都要删掉；profile 里的其它文件（Chrome 数据）绝不能被误删
    #[test]
    fn clears_all_singleton_lock_files_and_keeps_other_files() {
        let dir = temp_profile();
        for name in SINGLETON_LOCK_FILES {
            std::fs::write(dir.join(name), "stale").unwrap();
        }
        std::fs::write(dir.join("Local State"), "{}").unwrap();
        std::fs::write(dir.join("lockfile.bak"), "keep").unwrap();

        clear_singleton_locks(&dir);

        for name in SINGLETON_LOCK_FILES {
            assert!(!dir.join(name).exists(), "{name} 应被删除");
        }
        assert!(dir.join("Local State").exists(), "其它文件不得被删");
        assert!(dir.join("lockfile.bak").exists(), "只删已知锁文件名");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 正常退出（锁本就不存在）或目录不存在时不得 panic/报错
    #[test]
    fn missing_locks_and_missing_dir_are_silent() {
        let dir = temp_profile();
        clear_singleton_locks(&dir);
        clear_singleton_locks(&dir.join("no-such-profile"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
