//! Windows 系统调用封装：只处理系统调用本身，不含业务语义。

#[cfg(target_os = "windows")]
use std::{
    io,
    os::windows::process::CommandExt,
    process::{Command, Output},
};

/// 子进程不创建控制台窗口。tokio 的 Command 直接用它设置 creation_flags。
#[cfg(target_os = "windows")]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 启动控制台程序且不弹窗（同步版本）。
#[cfg(target_os = "windows")]
pub fn hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// 执行 PowerShell 脚本。脚本只应输出 ASCII：重定向输出的编码随系统代码页变化，
/// 含路径的比对要在脚本内完成，不要把路径输出回来再比。
#[cfg(target_os = "windows")]
pub fn powershell(script: &str) -> io::Result<Output> {
    hidden_command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
}

/// 转为 PowerShell 单引号字面量。PowerShell 把弯引号也视为单引号，需一并双写。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn ps_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::ps_quote;

    #[test]
    fn ps_quote_wraps_plain_path() {
        assert_eq!(ps_quote(r"C:\Users\alice\AppData"), r"'C:\Users\alice\AppData'");
    }

    #[test]
    fn ps_quote_doubles_ascii_single_quote() {
        assert_eq!(ps_quote("a'b"), "'a''b'");
    }

    #[test]
    fn ps_quote_doubles_typographic_quotes() {
        for q in ['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'] {
            assert_eq!(ps_quote(&format!("x{q}y")), format!("'x{q}{q}y'"));
        }
    }

    #[test]
    fn ps_quote_handles_empty_and_non_ascii() {
        assert_eq!(ps_quote(""), "''");
        assert_eq!(ps_quote("C:\\Users\\张三"), "'C:\\Users\\张三'");
    }
}
