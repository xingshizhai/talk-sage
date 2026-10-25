//! 会话存储的数据结构：话题、消息、会话记录、会话元数据。

use super::*;

/// 由首条提问生成话题名：压掉换行、截到 24 个字符。
///
/// 按字符而不是字节截断——中文提问按字节切会把一个字劈成两半。
pub fn auto_thread_title(first_question: &str) -> String {
    let flat = first_question.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut title: String = flat.chars().take(24).collect();
    if flat.chars().count() > 24 {
        title.push('…');
    }
    title
}

/// AI 助手话题（左侧列表用）。
#[derive(Debug, Clone, Serialize)]
pub struct ChatThread {
    pub id: i64,
    /// 话题名；None = 尚未命名（首条提问后自动生成）。
    pub title: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub message_count: u64,
}

/// AI 助手的一条消息。
#[derive(Debug, Clone, Serialize)]
pub struct ChatMessageRecord {
    pub id: i64,
    /// user | assistant
    pub role: String,
    pub content: String,
    pub ts_ms: i64,
}

/// 会话概要（历史列表用）。
#[derive(Debug, Clone, Serialize)]
pub struct SessionRecord {
    pub id: i64,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    /// 用户自定义会话名（None = 未命名，界面回退到 "#id · 时间"）。
    pub title: Option<String>,
    pub segment_count: u64,
    pub term_count: u64,
    /// 会话质量（"clean"/"noise"/"silent"/"low"，老数据为 None）。
    pub quality: Option<String>,
    /// 会话时长（ms）。
    pub duration_ms: Option<u64>,
    /// 语音占比（0..1）。
    pub speech_ratio: Option<f32>,
}

/// 搜索命中（跨会话文本检索）。
#[derive(Debug, Clone, Serialize)]
pub struct SegmentHit {
    pub session_id: i64,
    pub speaker_label: String,
    pub text: String,
    pub ts_ms: u64,
}

/// 会话详情（含全部内容与元数据）。
#[derive(Debug, Clone, Serialize)]
pub struct SessionDetail {
    pub id: i64,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    /// 用户自定义会话名（None = 未命名）。
    pub title: Option<String>,
    pub segments: Vec<TranscriptSegment>,
    pub terms: Vec<String>,
    pub translations: Vec<String>,
    pub key_points: Vec<KeyPointRecord>,
    pub notes: Option<String>,
    /// 三段式智能纪要（JSON 字符串；借鉴 Call.md summary-generator）。
    pub trio: Option<String>,
    /// 会话元数据（统计/质量），老数据为 None。
    pub meta: Option<SessionMeta>,
}

/// 单条流的统计（写入 meta 用）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamMeta {
    pub speaker_label: String,
    pub total_ms: u64,
    pub speech_ms: u64,
    pub final_segments: usize,
    pub avg_rms: f32,
    pub max_rms: f32,
    /// 非语音块平均 RMS（背景噪音水平）。
    #[serde(default)]
    pub non_speech_avg_rms: f32,
    pub recording: Option<String>,
    pub vad_preset: String,
    pub vad_threshold: f32,
    /// final 段词数（会话指标）。旧数据缺省 0。
    #[serde(default)]
    pub words: usize,
    /// final 段问句数。旧数据缺省 0。
    #[serde(default)]
    pub questions: usize,
}

/// 质量评估参数（阈值可配置；auto_detect 时能量阈值自动计算）。
#[derive(Debug, Clone)]
pub struct QualityParams {
    /// 自动检测背景噪音（非语音块 RMS）并自动设置能量阈值。
    pub auto_detect: bool,
    /// 文本噪音评分阈值（0..1）。
    pub text_noise_threshold: f32,
    /// 静音判定：语音占比低于此值。
    pub min_speech_ratio: f32,
    /// 噪音判定：语音占比高于此值（几乎不停顿）。
    pub max_speech_ratio: f32,
    /// 静音能量阈值。
    pub silence_rms: f32,
    /// 高能量噪音阈值。
    pub high_rms: f32,
}

impl Default for QualityParams {
    fn default() -> Self {
        Self {
            auto_detect: true,
            text_noise_threshold: 0.45,
            min_speech_ratio: 0.15,
            max_speech_ratio: 0.85,
            silence_rms: 0.01,
            high_rms: 0.5,
        }
    }
}

impl QualityParams {
    /// 从 talksage-config 的 QualityConfig 构建。
    pub fn from_config(c: &talksage_config::QualityConfig) -> Self {
        Self {
            auto_detect: c.auto_detect,
            text_noise_threshold: c.text_noise_threshold,
            min_speech_ratio: c.min_speech_ratio,
            max_speech_ratio: c.max_speech_ratio,
            silence_rms: c.silence_rms,
            high_rms: c.high_rms,
        }
    }
}

/// 会话元数据：聚合统计 + 质量评估（存于 sessions.meta JSON）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    /// 质量结论：clean / noise / silent / low。
    pub quality: String,
    /// 是否跳过下游分析（要点聚合/简报等）。
    pub skipped_analysis: bool,
    /// 会话总时长（ms，主用户流）。
    pub duration_ms: u64,
    /// 语音时长（ms，主用户流）。
    pub speech_ms: u64,
    /// 语音占比（主用户流）。
    pub speech_ratio: f32,
    /// 平均 RMS（主用户流）。
    pub avg_rms: f32,
    /// 峰值 RMS（主用户流）。
    pub max_rms: f32,
    /// 文本噪音评分（各段平均，0..1）。
    pub text_noise: f32,
    /// 面向普通回放的完整会话录音。单流复用原分轨，双流为左右声道主录音。
    #[serde(default)]
    pub master_recording: Option<String>,
    /// 各流明细。
    pub streams: Vec<StreamMeta>,
    /// 采样时刻（Unix 秒）。
    pub evaluated_at: i64,
    /// 运行环境快照（模型/场景/主要参数）：事后可据此对比不同 ASR 配置的
    /// 转写质量，或按相同参数重放历史录音。旧数据缺省 None。
    #[serde(default)]
    pub runtime_info: Option<SessionRuntimeInfo>,
    /// 这场会钉住的知识库笔记（vault 相对路径）。
    #[serde(default)]
    pub pinned_note_paths: Vec<String>,
}

/// 会话运行环境快照：当时使用的模型、场景模式与主要参数。
///
/// 用于「事后分析」：把会话转写质量与具体 ASR 配置关联起来，对比不同引擎/
/// 参数（paraformer vs whisper vs qwen3、VAD 灵敏度、降噪开关…）的效果，
/// 或按相同配置重放历史录音复现/优化。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRuntimeInfo {
    /// 应用版本（如 "0.1.1"）。
    pub app_version: String,
    /// 场景模式（dictation / conversation / translation / meeting / lecture / custom）。
    pub scene_mode: String,
    /// 用户流引擎（paraformer-zh / zipformer-en / whisper-base / whisper-small / qwen3-asr）。
    pub user_engine: String,
    /// 客户流引擎（None = 单流）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_engine: Option<String>,
    /// 是否双流。
    #[serde(default)]
    pub client_enabled: bool,
    /// VAD 灵敏度预设（sensitive / standard / strict）。
    pub vad_preset: String,
    /// VAD 检测阈值。
    pub vad_threshold: f32,
    /// VAD 段尾静音（ms；覆盖时）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vad_min_silence_ms: Option<u64>,
    /// 降噪开关。
    pub denoise_enabled: bool,
    /// 最短提交时长（ms）。
    pub min_segment_ms: u64,
    /// 输入增益（dB）。自动增益开启时这是上限。
    pub input_gain_db: f32,
    /// 是否开启自动增益。旧会话缺省为关闭（当时是固定增益）。
    #[serde(default)]
    pub auto_gain: bool,
    /// 说话人识别模式（off / channel / voiceprint）。
    pub speaker_mode: String,
    /// 采样率（一般 16000）。
    pub sample_rate: u32,
}

impl SessionMeta {
    /// 质量中文标签（前端展示）。
    pub fn quality_label(&self) -> &'static str {
        match self.quality.as_str() {
            "clean" => "正常",
            "noise" => "噪音",
            "silent" => "静音",
            "low" => "待复核",
            _ => "未知",
        }
    }

    /// 根据各流统计 + 段文本评估会话质量。
    ///
    /// 规则（主用户流"我"为准，阈值来自 `params`）：
    /// - 时长 < 2s → low
    /// - 无语音（speech_ms==0）：能量 < silence_rms → silent；有能量（环境噪音但 VAD 不认）→ noise
    /// - 语音占比 < min_speech_ratio → silent（有语音但极少）
    /// - 语音占比 < 0.4 或平均 RMS > high_rms → noise（语音少 / 环境能量大）
    /// - 语音占比 > max_speech_ratio → noise（几乎无停顿，持续有声：噪音/音乐/旁人说话，VAD 误判为语音）
    /// - 文本噪音评分 > text_noise_threshold → noise（VAD 认为是语音，但内容是重复/语气词噪音）
    /// - 语音占比 < 0.6 → low（待复核）
    /// - 否则 → clean
    ///
    /// `params.auto_detect = true` 时，silence_rms / high_rms 用会话中非语音块的
    /// 背景噪音水平自动计算（覆盖手工设定值）。
    pub fn evaluate(stats: Vec<StreamMeta>, segment_texts: &[String], now: i64, params: &QualityParams) -> Self {
        let main = stats
            .iter()
            .max_by_key(|s| s.total_ms)
            .cloned()
            .unwrap_or_else(|| StreamMeta {
                speaker_label: "我".into(),
                total_ms: 0,
                speech_ms: 0,
                final_segments: 0,
                avg_rms: 0.0,
                max_rms: 0.0,
                non_speech_avg_rms: 0.0,
                recording: None,
                vad_preset: String::new(),
                vad_threshold: 0.0,
                ..Default::default()
            });
        let ratio = if main.total_ms > 0 {
            main.speech_ms as f32 / main.total_ms as f32
        } else {
            0.0
        };
        let text_noise = if segment_texts.is_empty() {
            0.0
        } else {
            segment_texts
                .iter()
                .map(|t| talksage_core::text_noise_score(t))
                .sum::<f32>()
                / segment_texts.len() as f32
        };

        // 自动检测背景噪音 → 自动能量阈值（背景之上 1.5 倍才算语音，5 倍背景/最低 0.2 算高能量）
        let (silence_rms, high_rms) = if params.auto_detect {
            let bg = main.non_speech_avg_rms.max(0.0);
            ((bg * 1.5).max(0.001), (bg * 5.0).max(0.2))
        } else {
            (params.silence_rms, params.high_rms)
        };

        let quality = if main.total_ms < 2000 {
            talksage_core::SessionQuality::Low
        } else if main.speech_ms == 0 {
            // 无语音：能量低 = 静音；有能量 = 环境噪音（VAD 不认为是语音）
            if main.avg_rms < silence_rms {
                talksage_core::SessionQuality::Silent
            } else {
                talksage_core::SessionQuality::Noise
            }
        } else if ratio < params.min_speech_ratio {
            talksage_core::SessionQuality::Silent
        } else if ratio < 0.4 || main.avg_rms > high_rms || ratio > params.max_speech_ratio || text_noise > params.text_noise_threshold {
            talksage_core::SessionQuality::Noise
        } else if ratio < 0.6 {
            talksage_core::SessionQuality::Low
        } else {
            talksage_core::SessionQuality::Clean
        };

        let quality_str = match quality {
            talksage_core::SessionQuality::Clean => "clean",
            talksage_core::SessionQuality::Noise => "noise",
            talksage_core::SessionQuality::Silent => "silent",
            talksage_core::SessionQuality::Low => "low",
        }
        .to_string();

        SessionMeta {
            quality: quality_str,
            skipped_analysis: quality.skip_analysis(),
            duration_ms: main.total_ms,
            speech_ms: main.speech_ms,
            speech_ratio: ratio,
            avg_rms: main.avg_rms,
            max_rms: main.max_rms,
            text_noise,
            master_recording: None,
            streams: stats,
            evaluated_at: now,
            runtime_info: None, // 由调用方（QualityHost）在写入前填充
            pinned_note_paths: Vec::new(),
        }
    }
}


impl SessionMeta {
    /// 从 JSON 解析（容错：损坏返回 None）。
    pub fn from_json(raw: &str) -> Option<Self> {
        serde_json::from_str(raw).ok()
    }
}
