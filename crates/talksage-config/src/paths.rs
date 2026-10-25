//! 数据目录、配置文件和会话子目录的路径约定。

use super::*;

/// 用户数据根目录（`TALKSAGE_DATA_DIR` 优先，默认 `~/.talksage`）。
///
/// 数据目录与配置目录分离（v0.2+）：数据（sessions.db / 录音 / 导出 / 声纹 /
/// 窗口状态 / tmp）放这里；`talksage.toml` 见 [`default_config_file`]。
pub fn default_data_dir() -> PathBuf {
    if let Ok(d) = env::var("TALKSAGE_DATA_DIR") {
        if !d.trim().is_empty() {
            return PathBuf::from(d);
        }
    }
    dirs_home().join(".talksage")
}

/// 配置文件（`talksage.toml`）路径：`TALKSAGE_CONFIG_DIR` 优先；
/// 未设时与数据目录相同（`<data_dir>/talksage.toml`，兼容旧版单目录布局）。
pub fn default_config_file(data_dir: &Path) -> PathBuf {
    if let Ok(d) = env::var("TALKSAGE_CONFIG_DIR") {
        if !d.trim().is_empty() {
            return PathBuf::from(d).join("talksage.toml");
        }
    }
    data_dir.join("talksage.toml")
}

/// 会话目录：`<data_dir>/sessions/<id>/`。
///
/// 一个会话的所有文件（录音分轨 / master 主录音 / 导出 md/txt）都放在这里，
/// 便于按会话归档与清理。返回前**不创建**目录（调用方按需创建）。
pub fn session_dir(data_dir: &Path, session_id: i64) -> PathBuf {
    data_dir.join("sessions").join(format!("{session_id}"))
}

/// 会话录音目录：`<data_dir>/sessions/<id>/recordings/`。
pub fn session_recordings_dir(data_dir: &Path, session_id: i64) -> PathBuf {
    session_dir(data_dir, session_id).join("recordings")
}

/// 会话导出目录：`<data_dir>/sessions/<id>/exports/`。
pub fn session_exports_dir(data_dir: &Path, session_id: i64) -> PathBuf {
    session_dir(data_dir, session_id).join("exports")
}

/// 跨平台用户主目录。
pub(crate) fn dirs_home() -> PathBuf {
    if let Ok(h) = env::var("USERPROFILE") {
        return PathBuf::from(h);
    }
    if let Ok(h) = env::var("HOME") {
        return PathBuf::from(h);
    }
    PathBuf::from(".")
}
