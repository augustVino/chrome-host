//! macOS 每实例独立 `.app` bundle 产物（带环境色 icns + 实例名）。
//!
//! 这里为每个实例生成一个极薄 bundle：`Contents/MacOS/launcher`
//! （`exec "<chrome>" "$@"`）+ `Info.plist`（`CFBundleDisplayName` /
//! `CFBundleIdentifier=com.chromehost.instance.<short>` / `CFBundleIconFile`）+
//! `Contents/Resources/AppIcon.icns`（由环境色标 PNG 经系统自带 `iconutil` 组装）。
//!
//! 启动路径**不**经该 bundle（仍直接 spawn Chrome）：实测 Chrome 159 启动约 1s 后
//! 会向 LaunchServices 重新注册为 `com.google.Chrome`（`lsappinfo` 可复现，包装
//! `.app` 身份被覆盖），无法靠薄包装 bundle 让 Dock 保持独立图标/实例名；改为
//! 保持直接 spawn 以保留原有进程生命周期语义（pid/terminate/is_alive/reaper 不变）。
//! 本模块只负责产出合法 bundle 产物，不做启动编排。
//!
//! 纯适配器：只写文件与调 `iconutil`；`iconutil` 失败仅告警不阻断（无 icns 时
//! 仅产物缺少图标资源，实例启动不受影响）。

use std::path::{Path, PathBuf};

use crate::error::AppError;
use crate::infrastructure::platform::badge_icon;

/// bundle 所在根目录：`<root>/mac-apps`（随数据目录生命周期清理）
fn apps_root(root: &Path) -> PathBuf {
    root.join("mac-apps")
}

/// 实例 bundle 路径：`<root>/mac-apps/chrome-host-{short_id}.app`
pub fn bundle_path(root: &Path, ins_id: &str) -> PathBuf {
    apps_root(root).join(format!(
        "chrome-host-{}.app",
        crate::infrastructure::platform::instance_short_id(ins_id)
    ))
}

/// XML 文本转义（plist 字符串）
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// POSIX sh 单引号转义（路径可能含空格/引号）
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 生成/更新实例 bundle（幂等）：目录结构、Info.plist、launcher 脚本与 icns。
/// 色标未变且 icns 已存在时跳过 icns 重建（`badge-color.txt` 为戳）。
/// 返回 bundle 路径；文件写入失败返回 Err（调用方 warn 后回退直接启动 Chrome）。
pub fn ensure_bundle(
    root: &Path,
    ins_id: &str,
    display_name: &str,
    chrome_executable: &Path,
    rgb: (u8, u8, u8),
) -> Result<PathBuf, AppError> {
    let app = bundle_path(root, ins_id);
    let contents = app.join("Contents");
    let macos = contents.join("MacOS");
    let resources = contents.join("Resources");
    std::fs::create_dir_all(&macos)?;
    std::fs::create_dir_all(&resources)?;

    let short = crate::infrastructure::platform::instance_short_id(ins_id);
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDisplayName</key>
  <string>{name}</string>
  <key>CFBundleName</key>
  <string>{name}</string>
  <key>CFBundleIdentifier</key>
  <string>com.chromehost.instance.{short}</string>
  <key>CFBundleExecutable</key>
  <string>launcher</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleVersion</key>
  <string>1.0</string>
  <key>CFBundleShortVersionString</key>
  <string>1.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
"#,
        name = xml_escape(display_name),
        short = xml_escape(&short),
    );
    std::fs::write(contents.join("Info.plist"), plist)?;

    // launcher：exec 让 Chrome 直接接管该进程（open -W 等它退出）
    let launcher = format!(
        "#!/bin/sh\nexec {} \"$@\"\n",
        sh_quote(chrome_executable.to_string_lossy().as_ref())
    );
    let launcher_path = macos.join("launcher");
    std::fs::write(&launcher_path, launcher)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&launcher_path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&launcher_path, perms)?;
    }

    ensure_icns(&resources, rgb);
    Ok(app)
}

/// 生成 `AppIcon.icns`：色标戳一致且 icns 存在则跳过；否则逐尺寸 PNG 写入
/// `AppIcon.iconset` → `iconutil -c icns`。失败只 warn（保留旧 icns），不阻断。
fn ensure_icns(resources: &Path, rgb: (u8, u8, u8)) {
    let stamp = resources.join("badge-color.txt");
    let icns = resources.join("AppIcon.icns");
    let stamp_value = format!("{},{},{}", rgb.0, rgb.1, rgb.2);
    let stamp_matches = std::fs::read_to_string(&stamp)
        .map(|s| s.trim() == stamp_value)
        .unwrap_or(false);
    if stamp_matches && icns.is_file() {
        return;
    }

    let iconset = resources.join("AppIcon.iconset");
    let _ = std::fs::remove_dir_all(&iconset); // 清理旧 iconset（上次失败/残留）
    if let Err(e) = std::fs::create_dir_all(&iconset) {
        tracing::warn!("[bundle] 创建 iconset 失败（跳过 icns）: {e}");
        return;
    }
    let specs: [(&str, u32); 10] = [
        ("icon_16x16.png", 16),
        ("icon_16x16@2x.png", 32),
        ("icon_32x32.png", 32),
        ("icon_32x32@2x.png", 64),
        ("icon_128x128.png", 128),
        ("icon_128x128@2x.png", 256),
        ("icon_256x256.png", 256),
        ("icon_256x256@2x.png", 512),
        ("icon_512x512.png", 512),
        ("icon_512x512@2x.png", 1024),
    ];
    for (name, size) in specs {
        match badge_icon::build_badge_png(size, rgb) {
            Ok(png) => {
                if let Err(e) = std::fs::write(iconset.join(name), png) {
                    tracing::warn!("[bundle] 写 {name} 失败（跳过 icns）: {e}");
                    let _ = std::fs::remove_dir_all(&iconset);
                    return;
                }
            }
            Err(e) => {
                tracing::warn!("[bundle] {e}（跳过 icns）");
                let _ = std::fs::remove_dir_all(&iconset);
                return;
            }
        }
    }

    let output = std::process::Command::new("iconutil")
        .arg("-c")
        .arg("icns")
        .arg(&iconset)
        .arg("-o")
        .arg(&icns)
        .output();
    let _ = std::fs::remove_dir_all(&iconset); // 成功/失败都清理
    match output {
        Ok(o) if o.status.success() && icns.is_file() => {
            if let Err(e) = std::fs::write(&stamp, &stamp_value) {
                tracing::warn!("[bundle] 写色标戳失败（下次会重建 icns）: {e}");
            }
        }
        Ok(o) => tracing::warn!(
            "[bundle] iconutil 生成 icns 失败（.app 产物缺少/保留旧图标，不阻断启动）: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => tracing::warn!("[bundle] 无法调用 iconutil（跳过 icns）: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cem-bundle-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// bundle 结构完整：plist 字段正确（bundle id 用 com.chromehost，无公司域名）、
    /// launcher 内容/可执行位、色标戳写入；重复生成幂等且清理 iconset
    #[test]
    fn bundle_structure_plist_and_launcher() {
        let root = temp_root("struct");
        let chrome = PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
        let app = ensure_bundle(
            &root,
            "ins_1234567890abcdef",
            "staging & <qa> · Chrome #1",
            &chrome,
            (0x6c, 0x71, 0xe0),
        )
        .unwrap();

        assert_eq!(app, root.join("mac-apps").join("chrome-host-12345678.app"));
        let contents = app.join("Contents");
        assert!(contents.join("Info.plist").is_file());
        assert!(contents.join("MacOS").join("launcher").is_file());
        assert!(contents.join("Resources").join("badge-color.txt").is_file());

        let plist = std::fs::read_to_string(contents.join("Info.plist")).unwrap();
        assert!(plist.contains("<string>com.chromehost.instance.12345678</string>"));
        assert!(plist.contains("<key>CFBundleExecutable</key>"));
        assert!(plist.contains("<string>launcher</string>"));
        assert!(plist.contains("staging &amp; &lt;qa&gt; · Chrome #1"), "XML 转义后的显示名");
        assert!(plist.contains("com.chromehost.instance."));

        let launcher = std::fs::read_to_string(contents.join("MacOS").join("launcher")).unwrap();
        assert!(launcher.starts_with("#!/bin/sh\n"));
        assert!(launcher.contains(
            "exec '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome' \"$@\""
        ));
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(contents.join("MacOS").join("launcher"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111, "launcher 可执行");
        }

        // 色标戳内容 + 无 iconset 残留 + 重复调用幂等
        let stamp = std::fs::read_to_string(contents.join("Resources").join("badge-color.txt")).unwrap();
        assert_eq!(stamp.trim(), "108,113,224");
        assert!(!contents.join("Resources").join("AppIcon.iconset").exists());
        ensure_bundle(&root, "ins_1234567890abcdef", "staging", &chrome, (0x6c, 0x71, 0xe0)).unwrap();
        assert!(!contents.join("Resources").join("AppIcon.iconset").exists());
    }

    /// icns：本机有 iconutil 时生成合法 icns（icns magic）；色标变化触发重建
    #[test]
    fn icns_generated_when_iconutil_available() {
        let has_iconutil = std::process::Command::new("iconutil")
            .arg("--help")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !has_iconutil {
            eprintln!("跳过：本机无 iconutil");
            return;
        }
        let root = temp_root("icns");
        let chrome = PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
        let app = ensure_bundle(&root, "ins_icns_test", "qa · Chrome #1", &chrome, (0x62, 0xa3, 0xe0))
            .unwrap();
        let icns = app.join("Contents").join("Resources").join("AppIcon.icns");
        assert!(icns.is_file(), "iconutil 应产出 AppIcon.icns");
        let bytes = std::fs::read(&icns).unwrap();
        assert_eq!(&bytes[..4], b"icns", "icns 文件魔数");
        assert!(bytes.len() > 1000);
        assert_eq!(
            std::fs::read_to_string(app.join("Contents/Resources/badge-color.txt")).unwrap().trim(),
            "98,163,224"
        );
    }

    /// 短 ID 派生：稳定、只含字母数字、不含 ins 前缀
    #[test]
    fn short_id_is_stable_and_safe() {
        assert_eq!(
            crate::infrastructure::platform::instance_short_id("ins_1234567890abcdef"),
            "12345678"
        );
        assert_eq!(
            crate::infrastructure::platform::instance_short_id("ins_abc"),
            "abc"
        );
        let s = crate::infrastructure::platform::instance_short_id("ins_../evil path");
        assert!(s.chars().all(|c| c.is_ascii_alphanumeric()), "只允许字母数字: {s}");
    }
}
