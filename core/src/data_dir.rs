//! 运行数据目录分离：Windows 四级判定。
//!
//! 四级优先级判定：
//! 1. `--data-dir <path>` 命令行参数
//! 2. `HALCYON_DATA_DIR` 环境变量
//! 3. exe 旁 `data\` 目录存在 → portable
//! 4. `%APPDATA%\CodexSwitch`（安装版）
//!
//! macOS 不走此判定，由调用方直接返回固定目录。

use std::path::{Path, PathBuf};

/// 数据目录解析结果。
#[derive(Debug, Clone, PartialEq)]
pub struct DataDirResult {
    pub path: PathBuf,
    /// true = exe 旁 data\（便携模式）；false = 安装版 / macOS 固定目录。
    pub is_portable: bool,
}

/// 纯函数：四级优先级判定；不涉及文件系统读取（由调用方提供状态）。
pub fn select_data_dir(
    cli_data_dir: Option<&str>,
    env_data_dir: Option<&str>,
    exe_dir: &Path,
    roaming_dir: &Path,
    exe_side_data_exists: bool,
) -> DataDirResult {
    // 1. 命令行参数
    if let Some(dir) = cli_data_dir.filter(|s| !s.trim().is_empty()) {
        return DataDirResult {
            path: PathBuf::from(dir),
            is_portable: false,
        };
    }
    // 2. 环境变量
    if let Some(dir) = env_data_dir.filter(|s| !s.trim().is_empty()) {
        return DataDirResult {
            path: PathBuf::from(dir),
            is_portable: false,
        };
    }
    // 3. exe 旁 data\ 存在 → portable
    if exe_side_data_exists {
        return DataDirResult {
            path: exe_dir.join("data"),
            is_portable: true,
        };
    }
    // 4. 安装版默认目录
    DataDirResult {
        path: roaming_dir.to_path_buf(),
        is_portable: false,
    }
}

/// From `std::env::args` parse `--data-dir <path>` or `--data-dir=<path>`;
/// ignore empty strings; do not match other startup args (`--autostart` etc).
pub fn parse_cli_data_dir(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--data-dir" {
            if let Some(val) = iter.next() {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        } else if let Some(val) = arg.strip_prefix("--data-dir=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// 运行时解析：读取命令行 / 环境变量 / 文件系统状态。
/// macOS / Linux 直接返回固定目录。
pub fn resolve(cli_data_dir: Option<&str>) -> DataDirResult {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let path = home
            .join("Library")
            .join("Application Support")
            .join("CodexSwitch");
        return DataDirResult {
            path,
            is_portable: false,
        };
    }
    #[cfg(not(target_os = "macos"))]
    {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        let roaming_dir = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("CodexSwitch");
        let env_data_dir = std::env::var("HALCYON_DATA_DIR").ok();
        let exe_side_data = exe_dir.join("data");
        select_data_dir(
            cli_data_dir,
            env_data_dir.as_deref(),
            &exe_dir,
            &roaming_dir,
            exe_side_data.is_dir(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn exe_dir() -> PathBuf {
        PathBuf::from("C:\\app")
    }
    fn roaming() -> PathBuf {
        PathBuf::from("C:\\Users\\u\\AppData\\Roaming\\CodexSwitch")
    }

    #[test]
    fn portable_data_marker_is_portable() {
        let r = select_data_dir(None, None, &exe_dir(), &roaming(), true);
        assert_eq!(r.path, exe_dir().join("data"));
        assert!(r.is_portable);
    }

    #[test]
    fn priority_4_installed_when_no_portable_marker() {
        let r = select_data_dir(None, None, &exe_dir(), &roaming(), false);
        assert_eq!(r.path, roaming());
        assert!(!r.is_portable);
    }

    #[test]
    fn priority_1_cli_arg() {
        let r = select_data_dir(
            Some("D:\\custom"),
            Some("E:\\env"),
            &exe_dir(),
            &roaming(),
            true,
        );
        assert_eq!(r.path, Path::new("D:\\custom"));
        assert!(!r.is_portable);
    }

    #[test]
    fn priority_2_env_var() {
        let r = select_data_dir(None, Some("E:\\env"), &exe_dir(), &roaming(), true);
        assert_eq!(r.path, Path::new("E:\\env"));
        assert!(!r.is_portable);
    }

    #[test]
    fn parse_cli_data_dir_space_form() {
        let args = vec![
            "halcyon".to_string(),
            "--data-dir".to_string(),
            "D:\\custom".to_string(),
        ];
        assert_eq!(parse_cli_data_dir(&args), Some("D:\\custom".to_string()));
    }

    #[test]
    fn parse_cli_data_dir_equals_form() {
        let args = vec!["halcyon".to_string(), "--data-dir=D:\\custom".to_string()];
        assert_eq!(parse_cli_data_dir(&args), Some("D:\\custom".to_string()));
    }

    #[test]
    fn parse_cli_data_dir_empty_value_ignored() {
        let args = vec![
            "halcyon".to_string(),
            "--data-dir".to_string(),
            "".to_string(),
        ];
        assert_eq!(parse_cli_data_dir(&args), None);
    }

    #[test]
    fn parse_cli_data_dir_ignores_other_args() {
        let args = vec![
            "halcyon".to_string(),
            "--autostart".to_string(),
            "--data-dir".to_string(),
            "D:\\custom".to_string(),
        ];
        assert_eq!(parse_cli_data_dir(&args), Some("D:\\custom".to_string()));
    }

    #[test]
    fn parse_cli_data_dir_none_when_absent() {
        let args = vec!["halcyon".to_string(), "--autostart".to_string()];
        assert_eq!(parse_cli_data_dir(&args), None);
    }
}
