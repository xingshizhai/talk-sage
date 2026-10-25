//! TalkSage v2 实时管道：AudioHub → VAD 分段 → 流式 ASR → 领域事件。
//!
//! 双流架构：
//!   user   （麦克风，speaker_id=0，中文 paraformer）→ 用户自己的语音
//!   client （系统回环/文件，speaker_id=1，英文 zipformer）→ 客户语音
//!
//! 每条流独立 VAD 分段 + 流式 ASR（增量 partial → 段结束 final）。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sherpa_onnx::{SileroVadModelConfig, VadModelConfig, VoiceActivityDetector};

use talksage_asr::{EngineKind, EngineOptions, EnginePool};
use talksage_audio::{AudioHub, Preprocessor};
use talksage_config::{DenoiseConfig, EndpointConfig, VadConfig};
use talksage_core::{AudioClock, DomainEvent, StatusStage, TranscriptSegment};

pub mod chat;
pub mod finalize;
pub mod knowledge;
mod model_ops;
mod endpoint;
mod input_scheduler;
pub mod offline;
mod plugin_executor;
pub mod runtime;
mod session_writer;
mod segment;
pub mod service;
pub mod session_ops;
pub mod speaker;
mod speaker_assignment;
mod speaker_change;
pub mod speaker_diarization;
mod status_ops;
mod voiceprint_ops;
mod statistics;

pub use runtime::SessionRuntime;
pub use service::{ClientCapture, RecoveryReport, RunningListen, StartListen, TalkSageService};
pub use model_ops::{ModelDownload, ModelDownloadJob, ProgressSink};
pub use session_ops::{OpError, SaveConfigError};
pub use knowledge::KnowledgeHub;

use input_scheduler::{poll_audio, AudioPoll, FilePacer, RoundRobin};
use segment::{PartialUpdate, SegmentLifecycle};
use speaker_assignment::SpeakerAssignment;
use speaker_change::SpeakerChangeWorker;
use statistics::{StreamStatistics, StreamStatisticsSnapshot};

/// 停止管道时等待工作线程收尾的时限。超时返回，不卡死 UI；后台仍可能继续 ASR `finish`。
pub const STOP_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// 插件 `run`（含 LLM）结果超过此时长则丢弃，避免停止后迟到事件。
pub const PLUGIN_RUN_TIMEOUT: Duration = Duration::from_secs(15);

/// 每条流 worker → ASR 线程的音频队列容量（块数，1 块 = `chunk_ms`）。
///
/// 这个队列**必须有界**：段级推理（whisper 一次 2~3s）期间音频仍在产生，
/// 无界通道会让「推理慢于实时」直接变成无上限的内存增长。128 块 @100ms
/// ≈ 12.8s，足够覆盖一次正常段级推理加抖动，又把每条流的内存钉在
/// 128 × 6.4KB ≈ 820KB；真的持续慢于实时就丢块（记 overrun）并告警，
/// 而不是把内存吃光 —— 与采集队列（[`talksage_audio::CAPTURE_QUEUE_CAP`]）
/// 同一套「宁可丢帧也不阻塞、也不无限涨」的策略。
pub const ASR_AUDIO_QUEUE_CAP: usize = 128;

/// 把音频块送入有界 ASR 队列：满时丢弃新块并计数，**绝不阻塞事件循环**。
///
/// 只有音频（`Accept`）走这里。`Reset` / `Finish` / `Stop` 是低频且必须保序的
/// 控制命令，走阻塞 `send` —— ASR 线程在持续消费，等待只是短暂背压，不会死锁。
pub(crate) fn push_audio_bounded<T>(
    tx: &mpsc::SyncSender<T>,
    item: T,
    overruns: &AtomicU64,
) -> bool {
    match tx.try_send(item) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(_)) => {
            let n = overruns.fetch_add(1, Ordering::Relaxed) + 1;
            // 与采集队列同样节流：第 1 次与每 32 次打一条，过载时不刷屏
            if n == 1 || n % 32 == 0 {
                log::warn!(
                    "ASR 音频队列满（容量 {ASR_AUDIO_QUEUE_CAP}，推理慢于实时），丢弃音频块 overrun={n}"
                );
            }
            false
        }
        // 对端已退出：不算 overrun（那是收尾竞态，不是过载）
        Err(mpsc::TrySendError::Disconnected(_)) => false,
    }
}

/// 旁路 `join`：`std::thread::JoinHandle` 无超时，用轮询 `is_finished` 实现。
/// 可重入：超时返回 `false` 后句柄仍在，可再次调用继续等待（收尾数据完整性
/// 需要；见 [`LivePipeline::join_remaining`]）。
fn join_with_timeout(handle: &mut std::thread::JoinHandle<()>, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while !handle.is_finished() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// 按值 join（不重入）：用于不再需要句柄的收尾场景（如插件 worker 池 drain）。
pub(crate) fn join_owned_with_timeout(handle: std::thread::JoinHandle<()>, timeout: Duration) -> bool {
    let mut handle = handle;
    join_with_timeout(&mut handle, timeout)
}

mod asr_channel;
mod live_config;
mod run_loop;
mod stream_worker;

pub use live_config::*;
use asr_channel::*;
use run_loop::*;
use stream_worker::*;

/// 实时管道：持有组件并在专用线程中运行事件循环。
pub struct LivePipeline {
    cfg: Arc<LivePipelineConfig>,
    tx_stop: Option<mpsc::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// 运行期参数（与 cfg 共享，`set_noise_level` 实时更新）。
    runtime: Arc<RuntimeParams>,
    /// 停止/取消标志（插件线程在发出结果前检查）。
    cancel: Arc<AtomicBool>,
}

impl LivePipeline {
    pub fn new(cfg: LivePipelineConfig) -> Self {
        let runtime = cfg.runtime.clone();
        Self {
            cfg: Arc::new(cfg),
            tx_stop: None,
            handle: None,
            runtime,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 实时调节噪音电平阈值（0 = 关闭；0..0.1 常用范围）。
    /// 无需停止监听，下一音频块即生效。
    pub fn set_noise_level(&self, level: f32) {
        let level = level.clamp(0.0, 0.5);
        self.runtime.noise_level.store(level.to_bits(), Ordering::Relaxed);
        log::info!("运行时噪音电平阈值已更新: {level:.4}");
    }

    /// 当前噪音电平阈值。
    pub fn noise_level(&self) -> f32 {
        f32::from_bits(self.runtime.noise_level.load(Ordering::Relaxed))
    }

    pub fn set_paused(&self, paused: bool) {
        self.runtime.paused.store(paused, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.runtime.paused.load(Ordering::Acquire)
    }

    /// 管道线程已经退出，但 `stop()` 还没把句柄收走。
    pub fn has_exited(&self) -> bool {
        self.handle.as_ref().is_some_and(|handle| handle.is_finished())
    }

    pub fn set_playback_speed(&self, speed: f32) {
        self.runtime.set_playback_speed(speed);
    }

    /// 在专用线程中启动管道；返回后可用 `stop()` 停止。
    pub fn start(&mut self, emit: EventSink) -> anyhow::Result<()> {
        self.cancel.store(false, Ordering::Relaxed);
        let (tx_stop, rx_stop) = mpsc::channel::<()>();
        let cfg = self.cfg.clone();
        let cancel = self.cancel.clone();
        let handle = std::thread::Builder::new()
            .name("talksage-pipeline".into())
            .spawn(move || {
                if let Err(e) = run_loop(cfg, rx_stop, emit, cancel) {
                    log::error!("pipeline 退出异常: {e}");
                }
            })?;
        self.tx_stop = Some(tx_stop);
        self.handle = Some(handle);
        Ok(())
    }

    /// 停止管道：发停止信号并等待线程结束（默认 [`STOP_JOIN_TIMEOUT`]）。
    pub fn stop(&mut self) {
        let _ = self.stop_with_timeout(STOP_JOIN_TIMEOUT);
    }

    /// 停止管道并在时限内 join。超时返回 `false`（不卡死调用方）；
    /// 句柄**保留**，可再调 [`Self::join_remaining`] 继续等待。
    pub fn stop_with_timeout(&mut self, timeout: Duration) -> bool {
        // stop channel 表示正常停止：管道仍需排空已提交的插件任务，
        // 并在 writer 关闭前整理最后一批要点。`cancel` 只留给真正的
        // 强制取消，不能在正常 stop 路径提前置位。
        if let Some(tx) = self.tx_stop.take() {
            let _ = tx.send(());
        }
        match self.handle.as_mut() {
            Some(h) => {
                if join_with_timeout(h, timeout) {
                    self.handle = None;
                    true
                } else {
                    log::warn!("管道停止超时 ({timeout:?})，后台线程仍在收尾");
                    false
                }
            }
            None => true,
        }
    }

    /// 继续等待管道线程退出（`stop_with_timeout` 超时后调用）。
    /// 收尾数据（录音 flush、会话统计）在管道线程内完成，必须在
    /// `finish()` 读取统计之前就绪，否则历史回放会缺主录音/元数据。
    pub fn join_remaining(&mut self, timeout: Duration) -> bool {
        match self.handle.as_mut() {
            Some(h) => {
                if join_with_timeout(h, timeout) {
                    self.handle = None;
                    true
                } else {
                    false
                }
            }
            None => true,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Unix 秒 → "YYYY-MM-DD_HH-MM-SS"（UTC；Hinnant civil date 算法，无 chrono 依赖）。
fn chrono_like_ts(unix_secs: u64) -> String {
    let days = (unix_secs / 86400) as i64;
    let sod = unix_secs % 86400;
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        y,
        m,
        d,
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// 创建 silero VAD（参数化：灵敏度由配置决定）。
fn create_vad(
    model: &PathBuf,
    threshold: f32,
    min_speech: f32,
    min_silence: f32,
    window: i32,
    max_speech: f32,
) -> anyhow::Result<VoiceActivityDetector> {
    let vad_cfg = VadModelConfig {
        silero_vad: SileroVadModelConfig {
            model: Some(model.to_string_lossy().into()),
            threshold,
            min_silence_duration: min_silence,
            min_speech_duration: min_speech,
            window_size: window,
            max_speech_duration: max_speech,
        },
        ten_vad: Default::default(),
        sample_rate: 16000,
        num_threads: 1,
        provider: Some("cpu".into()),
        debug: false,
    };
    VoiceActivityDetector::create(&vad_cfg, 30.0)
        .ok_or_else(|| anyhow::anyhow!("创建 VAD 失败（模型路径错误？）"))
}

#[cfg(test)]
mod pipeline_config_tests {
    use super::*;

    #[test]
    fn capture_recover_waits_for_a_real_mic_stall_and_then_backs_off() {
        assert!(!capture_recover_due(None, None, false));
        assert!(!capture_recover_due(Some(CAPTURE_STALL_WARN_MS), None, false));
        assert!(capture_recover_due(Some(CAPTURE_RECOVER_AFTER_MS), None, false));
        assert!(!capture_recover_due(
            Some(CAPTURE_RECOVER_AFTER_MS),
            Some(Duration::from_secs(1)),
            false
        ));
        assert!(capture_recover_due(
            Some(CAPTURE_RECOVER_AFTER_MS),
            Some(CAPTURE_RECOVER_INTERVAL),
            false
        ));
        assert!(capture_recover_due(None, None, true));
        assert!(!capture_recover_due(None, Some(Duration::from_millis(500)), true));
    }

    #[test]
    fn pipeline_config_has_aliyun_fields() {
        // Verify the new fields exist and have the right default values by
        // using a closure that references them (compile-time field name check).
        let _ = |cfg: &LivePipelineConfig| {
            assert!(cfg.aliyun_access_key_id.is_empty());
            assert!(cfg.aliyun_access_key_secret.is_empty());
            assert!(cfg.aliyun_app_key.is_empty());
            assert_eq!(cfg.asr_route, talksage_asr::AsrRoute::Local {
                backend: talksage_asr::GpuBackend::None,
            });
        };
    }
}

#[cfg(test)]
mod asr_queue_tests {
    use super::*;

    /// 队列满时必须丢弃并计数，而不是阻塞事件循环 —— 这正是无界通道
    /// （旧实现）在推理慢于实时时会无限涨内存的根因。
    #[test]
    fn audio_push_drops_and_counts_when_full() {
        let (tx, _rx) = mpsc::sync_channel::<u32>(2);
        let overruns = AtomicU64::new(0);
        assert!(push_audio_bounded(&tx, 1, &overruns));
        assert!(push_audio_bounded(&tx, 2, &overruns));
        assert!(!push_audio_bounded(&tx, 3, &overruns), "队列满应丢弃而不是阻塞");
        assert!(!push_audio_bounded(&tx, 4, &overruns));
        assert_eq!(overruns.load(Ordering::Relaxed), 2);
    }

    /// 对端退出是收尾竞态，不是过载，不应污染 overrun 计数（否则收尾日志会误导）。
    #[test]
    fn audio_push_reports_disconnect_without_counting() {
        let (tx, rx) = mpsc::sync_channel::<u32>(1);
        drop(rx);
        let overruns = AtomicU64::new(0);
        assert!(!push_audio_bounded(&tx, 1, &overruns));
        assert_eq!(overruns.load(Ordering::Relaxed), 0);
    }

    /// 容量要同时满足两个约束：覆盖一次正常段级推理（whisper 2~3s）而不丢音频，
    /// 又小到仍有背压意义。
    #[test]
    fn audio_queue_capacity_covers_a_segment_inference() {
        let seconds = ASR_AUDIO_QUEUE_CAP as u64 * 100 / 1000;
        assert!(seconds >= 10, "容量应至少覆盖 10s 段级推理，实际 {seconds}s");
        assert!(seconds <= 30, "容量过大将失去有界意义，实际 {seconds}s");
    }

    /// 控制命令与音频共用一条有界通道：队列被音频占满时 `Reset` 仍必须
    /// 送达（阻塞等待消费），否则切段状态会与引擎内部状态错位。
    #[test]
    fn control_command_still_reaches_a_full_queue() {
        let (tx, rx) = mpsc::sync_channel::<AsrCmd>(2);
        let overruns = AtomicU64::new(0);
        assert!(push_audio_bounded(&tx, AsrCmd::Reset, &overruns));
        assert!(push_audio_bounded(&tx, AsrCmd::Reset, &overruns));
        assert!(!push_audio_bounded(&tx, AsrCmd::Reset, &overruns), "音频路径满即丢弃");

        // 消费者腾出一个槽位后，控制命令的阻塞 send 必须成功。
        assert!(matches!(rx.recv(), Ok(AsrCmd::Reset)));
        tx.send(AsrCmd::Stop).expect("控制命令必须能送达");
        assert!(matches!(rx.recv(), Ok(AsrCmd::Reset)));
        assert!(matches!(rx.recv(), Ok(AsrCmd::Stop)));
    }
}

#[cfg(test)]
mod stop_timeout_tests {
    use super::*;

    #[test]
    fn join_with_timeout_returns_true_when_thread_exits() {
        let mut h = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(20)));
        assert!(join_with_timeout(&mut h, Duration::from_millis(500)));
    }

    #[test]
    fn join_with_timeout_returns_false_when_exceeded() {
        let mut h = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(400)));
        assert!(!join_with_timeout(&mut h, Duration::from_millis(50)));
        // 句柄保留，可继续等待（收尾数据完整性）
        assert!(join_with_timeout(&mut h, Duration::from_millis(1000)));
    }

}
