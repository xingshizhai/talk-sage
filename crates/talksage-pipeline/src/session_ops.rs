//! 会话级用例：纪要、智能纪要、要点整理、配置保存。
//!
//! Tauri、HTTP 和 CLI 三个载体共用这里的流程，各自只负责参数解析、鉴权和把
//! [`OpError`] 映射成 IPC 字符串、HTTP 状态码或进程退出码。

use std::fmt;
use std::path::PathBuf;

use talksage_notes::{NotesGenerator, TrioGenerator, TrioSummary};
use talksage_plugins::PluginConfigIssue;

use crate::TalkSageService;

/// 会话用例的失败分类。载体按分类选状态码，`Display` 给出可直接展示的中文文案。
#[derive(Debug)]
pub enum OpError {
    /// 缺少前置配置（LLM 未配置）。
    NotConfigured(String),
    /// 请求参数不合法（未知模板）。
    Invalid(String),
    /// 引用的会话或进行中的任务不存在。
    NotFound(String),
    /// 与当前状态冲突（正在监听、已在下载）。
    Conflict(String),
    /// 生成或落库失败。
    Internal(String),
}

impl fmt::Display for OpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpError::NotConfigured(m) | OpError::Invalid(m) | OpError::NotFound(m) | OpError::Conflict(m) | OpError::Internal(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for OpError {}

/// [`TalkSageService::save_config`] 的失败。
#[derive(Debug)]
pub enum SaveConfigError {
    /// 插件配置未通过校验，配置文件未被改动。
    InvalidPlugins(Vec<PluginConfigIssue>),
    /// 写入配置文件失败。
    Write(String),
}

impl fmt::Display for SaveConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SaveConfigError::InvalidPlugins(issues) => {
                let details = issues.iter().map(ToString::to_string).collect::<Vec<_>>().join("；");
                write!(f, "插件配置无效：{details}")
            }
            SaveConfigError::Write(m) => write!(f, "保存配置失败: {m}"),
        }
    }
}

impl std::error::Error for SaveConfigError {}

const LLM_NOT_CONFIGURED: &str = "未配置 LLM（请设置 llm.providers.<provider>.api_key）";

/// 取知识库片段时的条数上限。
const KNOWLEDGE_TOP_K: usize = 8;

impl TalkSageService {
    fn session_store(&self) -> Result<&talksage_session::SessionStore, OpError> {
        self.sessions()
            .map(|s| s.as_ref())
            .ok_or_else(|| OpError::NotConfigured("会话存储不可用".into()))
    }

    fn llm_or_err(&self) -> Result<std::sync::Arc<dyn talksage_llm::LLMProvider>, OpError> {
        Self::build_llm(self.config()).ok_or_else(|| OpError::NotConfigured(LLM_NOT_CONFIGURED.into()))
    }

    /// 按模板为已落库会话生成纪要并保存，返回纪要正文。
    pub fn generate_notes(&self, session_id: i64, template_id: &str) -> Result<String, OpError> {
        let llm = self.llm_or_err()?;
        let template = talksage_notes::get_template(template_id)
            .ok_or_else(|| OpError::Invalid(format!("未知模板: {template_id}")))?;
        let store = self.session_store()?;
        let detail = store
            .get_session(session_id)
            .map_err(|e| OpError::NotFound(format!("读取会话 #{session_id} 失败: {e}")))?;
        let query = talksage_notes::build_knowledge_query(
            detail.title.as_deref(),
            None,
            &detail.key_points,
            &detail.segments,
        );
        let knowledge = self.knowledge().block_for_query(&query, KNOWLEDGE_TOP_K);
        let notes = NotesGenerator::new(llm)
            .generate(
                &detail.segments,
                &detail.terms,
                &detail.translations,
                &detail.key_points,
                &template,
                &knowledge,
            )
            .map_err(|e| OpError::Internal(format!("纪要生成失败: {e}")))?;
        store
            .set_notes(session_id, &notes)
            .map_err(|e| OpError::Internal(format!("保存纪要失败: {e}")))?;
        Ok(notes)
    }

    /// 生成三段式智能纪要（概述 / 归属要点 / 行动项）并保存。
    ///
    /// `meeting_name` 缺省时回落到会话标题，用于检索知识库。
    pub fn generate_trio_notes(
        &self,
        session_id: i64,
        meeting_name: Option<&str>,
        meeting_description: Option<&str>,
    ) -> Result<TrioSummary, OpError> {
        let llm = self.llm_or_err()?;
        let store = self.session_store()?;
        let detail = store
            .get_session(session_id)
            .map_err(|e| OpError::NotFound(format!("读取会话 #{session_id} 失败: {e}")))?;
        let query = talksage_notes::build_knowledge_query(
            meeting_name.or(detail.title.as_deref()),
            meeting_description,
            &detail.key_points,
            &detail.segments,
        );
        let knowledge = self.knowledge().block_for_query(&query, KNOWLEDGE_TOP_K);
        let trio = TrioGenerator::new(llm)
            .generate(&detail.segments, &detail.key_points, meeting_name, meeting_description, &knowledge)
            .map_err(|e| OpError::Internal(format!("智能纪要生成失败: {e}")))?;
        let json = serde_json::to_string(&trio)
            .map_err(|e| OpError::Internal(format!("序列化纪要失败: {e}")))?;
        store
            .set_trio(session_id, &json)
            .map_err(|e| OpError::Internal(format!("保存智能纪要失败: {e}")))?;
        Ok(trio)
    }

    /// 整理已落库会话的会中要点。只返回结果，不落库。
    pub fn generate_highlights(&self, session_id: i64) -> Result<Vec<String>, OpError> {
        let llm = self.llm_or_err()?;
        let detail = self
            .session_store()?
            .get_session(session_id)
            .map_err(|e| OpError::NotFound(format!("读取会话 #{session_id} 失败: {e}")))?;
        talksage_notes::generate_highlights(&detail.key_points, &detail.segments, &llm)
            .map_err(|e| OpError::Internal(format!("要点整理失败: {e}")))
    }

    fn session_detail(&self, session_id: i64) -> Result<talksage_session::SessionDetail, OpError> {
        self.session_store()?
            .get_session(session_id)
            .map_err(|e| OpError::NotFound(format!("读取会话 #{session_id} 失败: {e}")))
    }

    /// 会话导出为 Markdown 单文件内容（不落盘）。
    pub fn export_markdown(&self, session_id: i64) -> Result<String, OpError> {
        Ok(talksage_session::export_markdown(&self.session_detail(session_id)?))
    }

    /// 会话导出为纯文本转写内容（不落盘）。
    pub fn export_text(&self, session_id: i64) -> Result<String, OpError> {
        Ok(talksage_session::export_transcript_text(&self.session_detail(session_id)?))
    }

    /// 会话完整录音（master wav）的源文件路径。没有录音或文件缺失时返回可读错误。
    pub fn master_recording_path(&self, session_id: i64) -> Result<PathBuf, OpError> {
        let detail = self.session_detail(session_id)?;
        let master = detail
            .meta
            .as_ref()
            .and_then(|m| m.master_recording.clone())
            .ok_or_else(|| OpError::NotFound("该会话没有完整录音（可能未开启录音，或录音文件缺失）".into()))?;
        let src = PathBuf::from(master);
        if !src.is_file() {
            return Err(OpError::NotFound(format!("录音文件不存在: {}", src.display())));
        }
        Ok(src)
    }

    /// 导出目录 `<data_dir>/sessions/{id}/exports`，不存在则创建。
    fn exports_dir(&self, session_id: i64) -> Result<PathBuf, OpError> {
        let dir = talksage_config::session_exports_dir(self.config().data_dir(), session_id);
        std::fs::create_dir_all(&dir).map_err(|e| OpError::Internal(format!("创建导出目录失败: {e}")))?;
        Ok(dir)
    }

    /// 把导出内容写入 `exports/session-{id}.{ext}`，返回文件路径。
    pub fn write_export(&self, session_id: i64, ext: &str, content: &str) -> Result<PathBuf, OpError> {
        let path = self.exports_dir(session_id)?.join(format!("session-{session_id}.{ext}"));
        std::fs::write(&path, content).map_err(|e| OpError::Internal(format!("写入导出文件失败: {e}")))?;
        Ok(path)
    }

    /// 把完整录音复制到 `exports/session-{id}.wav`，返回目标路径。
    pub fn copy_export_audio(&self, session_id: i64) -> Result<PathBuf, OpError> {
        let src = self.master_recording_path(session_id)?;
        let dst = self.exports_dir(session_id)?.join(format!("session-{session_id}.wav"));
        std::fs::copy(&src, &dst).map_err(|e| OpError::Internal(format!("复制录音失败: {e}")))?;
        Ok(dst)
    }

    /// 校验并保存前端提交的配置更新，随后刷新知识库索引。
    ///
    /// 校验失败时配置文件不变。载体特有的收尾（如桌面端刷新录音 asset scope）
    /// 在本方法成功返回之后自行处理。
    pub fn save_config(&self, updates: &serde_json::Value) -> Result<(), SaveConfigError> {
        if let Some(plugins) = updates.get("plugins") {
            let issues = talksage_plugins::validate_plugin_updates(plugins);
            if !issues.is_empty() {
                return Err(SaveConfigError::InvalidPlugins(issues));
            }
        }
        let keys: Vec<&str> = updates
            .as_object()
            .map(|m| m.keys().map(String::as_str).collect())
            .unwrap_or_default();
        log::info!("save_config: 收到配置更新 keys={keys:?}");
        self.config()
            .update(|c| talksage_config::apply_updates(c, updates))
            .map_err(|e| SaveConfigError::Write(e.to_string()))?;
        self.knowledge().invalidate();
        self.knowledge().refresh();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use talksage_asr::EnginePool;
    use talksage_config::{Config, ConfigManager};
    use talksage_session::SessionStore;

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "talksage-ops-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn service(config: Config) -> (TalkSageService, Dir) {
        let dir = Dir::new();
        let cfg = ConfigManager::from_config(config, dir.0.clone());
        let store = SessionStore::open(&dir.0.join("sessions.db").to_string_lossy()).unwrap();
        (
            TalkSageService::new(Arc::new(cfg), Some(Arc::new(store)), EnginePool::new()),
            dir,
        )
    }

    fn config_with_llm_key() -> Config {
        let mut c = Config::default();
        let name = c.llm.default.clone();
        c.llm.providers.entry(name).or_default().api_key = "test-key".into();
        c
    }

    #[test]
    fn notes_without_llm_key_report_not_configured() {
        let (svc, _dir) = service(Config::default());
        assert!(matches!(svc.generate_notes(1, "general"), Err(OpError::NotConfigured(_))));
        assert!(matches!(svc.generate_trio_notes(1, None, None), Err(OpError::NotConfigured(_))));
        assert!(matches!(svc.generate_highlights(1), Err(OpError::NotConfigured(_))));
    }

    #[test]
    fn unknown_template_is_invalid_and_missing_session_is_not_found() {
        let (svc, _dir) = service(config_with_llm_key());
        assert!(matches!(svc.generate_notes(1, "no-such-template"), Err(OpError::Invalid(_))));
        let template_id = talksage_notes::builtin_templates().remove(0).id;
        assert!(matches!(svc.generate_notes(999, &template_id), Err(OpError::NotFound(_))));
        assert!(matches!(svc.generate_trio_notes(999, None, None), Err(OpError::NotFound(_))));
        assert!(matches!(svc.generate_highlights(999), Err(OpError::NotFound(_))));
    }

    #[test]
    fn save_config_rejects_invalid_plugins_without_touching_the_file() {
        let (svc, dir) = service(Config::default());
        let bad = serde_json::json!({ "plugins": { "no-such-plugin": { "enabled": true } } });
        match svc.save_config(&bad) {
            Err(SaveConfigError::InvalidPlugins(issues)) => assert!(!issues.is_empty()),
            other => panic!("expected InvalidPlugins, got {other:?}"),
        }
        assert!(!dir.0.join("talksage.toml").exists());
    }

    #[test]
    fn save_config_persists_valid_updates() {
        let (svc, _dir) = service(Config::default());
        let updates = serde_json::json!({ "llm": { "default": "ollama" } });
        svc.save_config(&updates).unwrap();
        assert_eq!(svc.config().snapshot().llm.default, "ollama");
    }

    #[test]
    fn exports_report_missing_session_and_missing_recording() {
        let (svc, _dir) = service(Config::default());
        assert!(matches!(svc.export_markdown(999), Err(OpError::NotFound(_))));
        assert!(matches!(svc.export_text(999), Err(OpError::NotFound(_))));
        assert!(matches!(svc.master_recording_path(999), Err(OpError::NotFound(_))));

        let id = svc.sessions().unwrap().start_session(1_700_000_000).unwrap();
        assert!(svc.export_markdown(id).is_ok());
        let err = svc.master_recording_path(id).unwrap_err();
        assert!(matches!(err, OpError::NotFound(_)));
        assert!(err.to_string().contains("没有完整录音"));
    }

    #[test]
    fn write_export_creates_file_under_session_exports_dir() {
        let (svc, dir) = service(Config::default());
        let id = svc.sessions().unwrap().start_session(1_700_000_000).unwrap();
        let text = svc.export_text(id).unwrap();
        let path = svc.write_export(id, "txt", &text).unwrap();
        assert!(path.starts_with(&dir.0));
        assert_eq!(path.file_name().unwrap().to_string_lossy(), format!("session-{id}.txt"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }

    #[test]
    fn asr_bench_report_is_empty_object_without_a_saved_report() {
        let (svc, _dir) = service(Config::default());
        assert_eq!(svc.asr_bench_report(), serde_json::json!({}));
    }
}
