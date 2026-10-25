//! 实时管道的配置类型：运行参数、说话人配置、输入源和每条流的配置。

use super::*;

/// 运行期可调参数（监听中可实时修改，无需重启；跨线程共享）。
///
/// 参考 WhisperLiveKit 的"会话状态与计算解耦"思想：把运行期可调状态集中管理，
/// 未来新增参数（实时切换 VAD 灵敏度、降噪强度等）只需在此扩展。
pub struct RuntimeParams {
    /// 噪音电平阈值（f32 bits；0 = 关闭）：块 RMS 低于该值的音频静音。
    pub noise_level: Arc<AtomicU32>,
    /// 暂停时继续排空实时设备队列，但不录音、不识别、不推进音频时钟。
    pub paused: Arc<AtomicBool>,
    /// 文件输入速度（f32 bits，1.0 = 实时，0 = 极速）。
    pub playback_speed: Arc<AtomicU32>,
}

impl Default for RuntimeParams {
    fn default() -> Self {
        Self::with_noise_level(0.0)
    }
}

impl RuntimeParams {
    pub fn with_noise_level(level: f32) -> Self {
        Self {
            noise_level: Arc::new(AtomicU32::new(level.clamp(0.0, 0.5).to_bits())),
            paused: Arc::new(AtomicBool::new(false)),
            playback_speed: Arc::new(AtomicU32::new(1.0f32.to_bits())),
        }
    }

    pub fn set_playback_speed(&self, speed: f32) {
        let speed = if speed <= 0.0 { 0.0 } else { speed.clamp(0.25, 16.0) };
        self.playback_speed.store(speed.to_bits(), Ordering::Release);
    }

    pub fn playback_speed(&self) -> f32 {
        f32::from_bits(self.playback_speed.load(Ordering::Acquire))
    }
}

/// 说话人识别配置（可选）。
#[derive(Clone)]
pub struct SpeakerConfig {
    /// wespeaker 声纹模型路径。
    pub model: PathBuf,
    /// 主人声纹（已注册时 Some）。
    pub owner_embedding: Option<Vec<f32>>,
    /// 判定阈值（余弦相似度）。
    pub threshold: f32,
    /// 双流时麦克风角色已经确定，不再用声纹覆盖；单流会议才识别麦克风内多人。
    pub classify_user_stream: bool,
}

/// 事件发射器（Tauri 侧桥接 app.emit；headless 侧桥接 WS）。Arc 共享，可跨线程。
pub type EventSink = Arc<dyn Fn(DomainEvent) + Send + Sync>;

/// 音频输入源。
#[derive(Debug, Clone)]
pub enum AudioInput {
    /// 麦克风（device 为 None 时用默认设备）。
    Mic(Option<String>),
    /// wav 文件（模拟麦克风，用于无 GUI 验证）。
    File(std::path::PathBuf),
    /// 系统回环（WASAPI loopback，Windows；客户语音来源）。
    Loopback,
}

/// 单条流配置。
#[derive(Debug, Clone)]
pub struct StreamConfig {
    /// 引擎类型。
    pub engine_kind: EngineKind,
    /// 引擎模型目录。
    pub model_dir: PathBuf,
    /// 音频输入源。
    pub input: AudioInput,
    /// 说话人 id（事件用）。
    pub speaker_id: u32,
    /// 说话人标签（事件用）。
    pub speaker_label: String,
    /// 该会话的热词上下文；不同上下文使用不同引擎池键。
    pub engine_options: EngineOptions,
    /// 低延迟确定性术语纠错（误识别 → 标准术语）。
    pub terminology: talksage_config::TerminologyConfig,
}


/// 实时管道配置。
#[derive(Clone)]
pub struct LivePipelineConfig {
    /// silero VAD 模型路径。
    pub vad_model: PathBuf,
    /// 音频分块毫秒。
    pub chunk_ms: u64,
    /// VAD 参数（灵敏度预设 + 覆盖）。
    pub vad: VadConfig,
    /// 音频预处理（背景噪音处理）。
    pub denoise: DenoiseConfig,
    /// 流式 partial 稳定性端点参数。
    pub endpoint: EndpointConfig,
    /// ASR 推理线程数。
    pub asr_threads: usize,
    /// 麦克风输入增益；只作用于 AudioInput::Mic。自动增益开启时这是上限。
    pub input_gain_db: f32,
    /// 麦克风自动增益。关闭时按 `input_gain_db` 固定放大。
    pub auto_gain: bool,
    /// 用户流（中文）。
    pub user: StreamConfig,
    /// 客户流（英文，可选）。
    pub client: Option<StreamConfig>,
    /// 插件上下文（知识库/LLM 共享）。
    pub plugin_ctx: talksage_plugins::PluginContext,
    /// 录音目录（Some 时监听期间把每条流的原始音频保存为 `{ts}_{speaker_label}.wav`）。
    pub recording_dir: Option<PathBuf>,
    /// 运行期可调参数（噪音电平阈值等，监听中实时可调）。
    pub runtime: Arc<RuntimeParams>,
    /// 说话人识别（可选；None = 无声纹/模型，保持流默认标签）。
    pub speaker: Option<SpeakerConfig>,
    /// ASR 引擎池（Some = 引擎常驻复用，监听热启动；None = 每次新建）。
    /// 参考 WhisperLiveKit 引擎单例设计。
    pub engine_pool: Option<Arc<EnginePool>>,
    /// 是否启用标点恢复与语义分段（流式引擎且模型已安装时生效）。
    pub punct_enabled: bool,
    /// 阿里云 AccessKey ID（云端 ASR 用）。
    pub aliyun_access_key_id: String,
    /// 阿里云 AccessKey Secret（云端 ASR 用）。
    pub aliyun_access_key_secret: String,
    /// 阿里云语音识别 AppKey。
    pub aliyun_app_key: String,
    /// 启动音频设备前已经解析、校验过的实际执行路线。
    pub asr_route: talksage_asr::AsrRoute,
    /// Tokio 运行时句柄（云端引擎必须；从调用方上下文捕获）。
    pub tokio_handle: Option<tokio::runtime::Handle>,
    /// 插件钩子（filter 链 + observer）。由 TalkSageService 用
    /// talksage_plugins::build_registry 装配。
    ///
    /// **必须整份克隆给每个 StreamWorker**：`HookRegistry` 克隆的是
    /// `Arc<dyn EventFilter>`，两条流因此共享同一个 `CrossStreamDedupFilter`
    /// 实例（内部历史共享）—— 这是跨流去重能工作的前提。
    pub hooks: talksage_plugins::HookRegistry,
    /// 段级引擎（whisper.cpp）的最大段时长（ms）；超限强制切分，避免长段积累。
    /// 0 = 不限制（流式引擎自动禁用此功能）。
    pub force_segment_ms: u64,
}
