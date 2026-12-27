pub mod branding;
pub mod copier;

pub mod lock;

use std::path::Path;

/// 老会话判定：该实例 profile 是否已有可恢复的用户数据。
/// 三条件任一成立（Chrome 默认 profile 目录下的落盘证据）：
/// - `Default/History` 存在（浏览历史）
/// - `Default/Secure Preferences` 存在（Cookie/登录态加密库随会话落盘）
/// - `Default/Sessions/` 目录非空（上次未正常关闭留下的会话文件）
///
/// 新克隆/新建的 profile 三者皆无 → 走启动页逻辑；老 profile 走 `--restore-last-session`
/// 保留会话期 Cookie/标签/历史，且不再用 CDP 强开起始页（避免恢复后又多开一页）。
pub fn profile_has_prior_session(user_data_dir: &Path) -> bool {
    let default_dir = user_data_dir.join("Default");
    if default_dir.join("History").is_file() {
        return true;
    }
    if default_dir.join("Secure Preferences").is_file() {
        return true;
    }
    let sessions = default_dir.join("Sessions");
    std::fs::read_dir(&sessions)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cem-profile-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 新 profile（或空目录）：无任何会话证据 → false
    #[test]
    fn fresh_profile_has_no_prior_session() {
        let dir = temp_dir("fresh");
        assert!(!profile_has_prior_session(&dir));
        std::fs::create_dir_all(dir.join("Default").join("Sessions")).unwrap();
        assert!(!profile_has_prior_session(&dir), "空 Sessions 目录不算");
        assert!(!profile_has_prior_session(&temp_dir("missing")));
    }

    /// 三条件各自独立成立
    #[test]
    fn prior_session_detected_by_each_condition() {
        // 1) History
        let a = temp_dir("history");
        std::fs::create_dir_all(a.join("Default")).unwrap();
        std::fs::write(a.join("Default").join("History"), b"x").unwrap();
        assert!(profile_has_prior_session(&a));

        // 2) Secure Preferences
        let b = temp_dir("secure-prefs");
        std::fs::create_dir_all(b.join("Default")).unwrap();
        std::fs::write(b.join("Default").join("Secure Preferences"), b"{}").unwrap();
        assert!(profile_has_prior_session(&b));

        // 3) Sessions 非空
        let c = temp_dir("sessions");
        std::fs::create_dir_all(c.join("Default").join("Sessions")).unwrap();
        std::fs::write(c.join("Default").join("Sessions").join("Session_1"), b"x").unwrap();
        assert!(profile_has_prior_session(&c));
    }
}

