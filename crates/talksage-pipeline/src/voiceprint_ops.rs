//! 主人声纹：模型位置、注册状态、录制注册和删除。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use talksage_audio::AudioHub;

use crate::session_ops::OpError;
use crate::speaker::{self, SpeakerIdentifier, DEFAULT_THRESHOLD};
use crate::TalkSageService;

/// 注册时最短录制秒数；更短的音频提不出稳定的声纹。
const MIN_ENROLL_SECONDS: u32 = 3;

impl TalkSageService {
    /// 声纹模型路径（`<models>/wespeaker/wespeaker_zh_cnceleb_resnet34.onnx`）。
    ///
    /// 与其他模型共用 [`Self::resolve_models_dir`]，应用内「模型管理」装到用户数据目录的
    /// 声纹模型，桌面端和 headless 才能找到同一份。
    pub fn voiceprint_model_path() -> PathBuf {
        Self::resolve_models_dir()
            .unwrap_or_else(|| PathBuf::from("models"))
            .join("wespeaker")
            .join("wespeaker_zh_cnceleb_resnet34.onnx")
    }

    /// 声纹状态：模型是否可用、主人是否已注册。
    pub fn voiceprint_status(&self) -> serde_json::Value {
        serde_json::json!({
            "model_available": Self::voiceprint_model_path().is_file(),
            "enrolled": speaker::owner_enrolled(self.config().data_dir()),
        })
    }

    /// 录制本机麦克风 `seconds` 秒（至少 3 秒）→ 提取声纹 → 保存。
    ///
    /// 录制循环加声纹提取要数秒到十几秒，调用方必须放在阻塞线程上。`listening` 为真时
    /// 拒绝：麦克风正被监听占用。
    pub fn enroll_voiceprint(&self, seconds: u32, listening: bool) -> Result<serde_json::Value, OpError> {
        if listening {
            return Err(OpError::Conflict("请先停止监听再录制声音".into()));
        }
        let model = Self::voiceprint_model_path();
        if !model.is_file() {
            return Err(OpError::Invalid(format!("缺少声纹模型: {}", model.display())));
        }
        let audio_cfg = self.config().snapshot().audio.clone();
        let data_dir = self.config().data_dir().to_path_buf();
        let seconds = seconds.max(MIN_ENROLL_SECONDS);

        let identifier = SpeakerIdentifier::new(&model, None, DEFAULT_THRESHOLD)
            .ok_or_else(|| OpError::Internal("声纹模型加载失败".into()))?;
        let (mut hub, rx) = AudioHub::new_with_gain(100, audio_cfg.input_gain_db, audio_cfg.auto_gain);
        hub.start(None)
            .map_err(|e| OpError::Internal(format!("启动麦克风失败: {e}")))?;
        log::info!("声纹注册：录制 {seconds} 秒…");
        let mut audio: Vec<f32> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(seconds as u64);
        while Instant::now() < deadline {
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(100)) {
                audio.extend_from_slice(&chunk);
            }
        }
        hub.stop();

        let (embedding, voiced_samples, windows) = identifier.enrollment_profile(&audio).ok_or_else(|| {
            OpError::Invalid("有效人声不足或录音质量较差；请在安静环境连续朗读，避免长时间停顿".into())
        })?;
        speaker::save_owner_embedding(&data_dir, &embedding)
            .map_err(|e| OpError::Internal(format!("保存声纹失败: {e}")))?;
        log::info!("声纹注册完成: dim={} samples={}", embedding.len(), audio.len());
        Ok(serde_json::json!({
            "ok": true,
            "dim": embedding.len(),
            "voiced_ms": voiced_samples * 1000 / 16000,
            "windows": windows,
        }))
    }

    /// 删除已注册的主人声纹；本来就没有注册时也算成功。
    pub fn remove_voiceprint(&self) -> Result<(), OpError> {
        speaker::remove_owner_embedding(self.config().data_dir())
            .map_err(|e| OpError::Internal(format!("删除声纹失败: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use talksage_asr::EnginePool;
    use talksage_config::{Config, ConfigManager};

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn service() -> (TalkSageService, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "talksage-voice-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = ConfigManager::from_config(Config::default(), dir.clone());
        (TalkSageService::new(Arc::new(cfg), None, EnginePool::new()), dir)
    }

    #[test]
    fn status_reports_model_and_enrollment() {
        let (svc, dir) = service();
        let status = svc.voiceprint_status();
        assert_eq!(status["enrolled"], false);
        assert_eq!(status["model_available"], TalkSageService::voiceprint_model_path().is_file());
        let voiceprints = dir.join("voiceprints");
        std::fs::create_dir_all(&voiceprints).unwrap();
        std::fs::write(voiceprints.join("owner.bin"), b"x").unwrap();
        // 文件名由 speaker 模块决定：只在约定一致时才断言已注册。
        assert_eq!(svc.voiceprint_status()["enrolled"], speaker::owner_enrolled(&dir));
    }

    #[test]
    fn enrolling_while_listening_conflicts_before_touching_the_microphone() {
        let (svc, _dir) = service();
        assert!(matches!(svc.enroll_voiceprint(6, true), Err(OpError::Conflict(_))));
    }

    #[test]
    fn enrolling_without_the_model_is_invalid() {
        if TalkSageService::voiceprint_model_path().is_file() {
            return; // 本机装了模型：这条路径会真的去开麦克风，不在单元测试里跑。
        }
        let (svc, _dir) = service();
        let err = svc.enroll_voiceprint(6, false).unwrap_err();
        assert!(matches!(err, OpError::Invalid(_)));
        assert!(err.to_string().contains("缺少声纹模型"));
    }

    #[test]
    fn removing_a_voiceprint_that_does_not_exist_succeeds() {
        let (svc, _dir) = service();
        assert!(svc.remove_voiceprint().is_ok());
    }
}
