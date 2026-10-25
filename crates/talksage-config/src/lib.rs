//! TalkSage v2 分层配置。
//!
//! 分层合并（简化版 DSH patch 思想）：
//!   内置默认 → 用户 `talksage.toml` → 环境变量（`TALKSAGE_*`）→ 代码调用方覆盖。
//!
//! M0 范围：内置默认 + 用户文件覆盖 + 环境变量覆盖（基础键）。

use std::env;
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};

/// 配置错误。
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("读取配置文件失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("解析配置文件失败: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("序列化配置失败: {0}")]
    Ser(#[from] toml::ser::Error),
}

mod manager;
mod paths;
mod scene;
mod secrets;
mod updates;

pub use manager::*;
pub use paths::*;
pub use scene::*;
pub use secrets::*;
pub use updates::*;

/// 顶层配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub asr: AsrConfig,
    pub audio: AudioConfig,
    pub llm: LlmConfig,
    pub plugins: PluginsConfig,
    pub recording: RecordingConfig,
    pub quality: QualityConfig,
    pub privacy: PrivacyConfig,
    pub server: ServerConfig,
    pub knowledge_base: KnowledgeBaseConfig,
    pub webhooks: WebhooksConfig,
    pub scene: SceneConfig,
    pub network: NetworkConfig,
    /// 场景可以绑定的词库。键是词库 id，只在该场景开始监听时合并进识别。
    pub lexicons: std::collections::BTreeMap<String, LexiconPack>,
}

/// 一场会话可以带上的术语、纠错和人名。不写入全局 `[asr.terminology]`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LexiconPack {
    pub label: String,
    /// 这份词库用在什么场合。
    #[serde(default)]
    pub description: String,
    /// 项目名、模块名、缩写。
    pub terms: Vec<String>,
    /// 常见误识别 → 正确写法。
    pub corrections: std::collections::BTreeMap<String, String>,
    /// 每人一组称呼，第一项是任务汇总时显示的名字。
    pub people: Vec<Vec<String>>,
}

impl Default for LexiconPack {
    fn default() -> Self {
        Self {
            label: String::new(),
            description: String::new(),
            terms: Vec::new(),
            corrections: Default::default(),
            people: Vec::new(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            asr: AsrConfig::default(),
            audio: AudioConfig::default(),
            llm: LlmConfig::default(),
            plugins: PluginsConfig::default(),
            recording: RecordingConfig::default(),
            quality: QualityConfig::default(),
            privacy: PrivacyConfig::default(),
            server: ServerConfig::default(),
            knowledge_base: KnowledgeBaseConfig::default(),
            webhooks: WebhooksConfig::default(),
            scene: SceneConfig::default(),
            network: NetworkConfig::default(),
            lexicons: Default::default(),
        }
    }
}

/// 网络代理配置。
/// 代理仅对外网请求生效（模型下载、LLM API、Webhook）；
/// 阿里云 ASR 等国内服务始终直连，不受此配置影响。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    /// HTTP/HTTPS 代理地址（如 `http://127.0.0.1:7890`）。
    /// 留空或不填表示直连。
    pub proxy: String,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self { proxy: String::new() }
    }
}

impl NetworkConfig {
    /// 返回有效的代理 URL；空字符串时返回 `None`。
    pub fn proxy_url(&self) -> Option<&str> {
        let s = self.proxy.trim();
        if s.is_empty() { None } else { Some(s) }
    }
}

/// 会议结束 Webhook（借鉴 Call.md workflow-webhook）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebhooksConfig {
    /// 总开关。
    pub enabled: bool,
    /// 目标 URL 列表（http/https；调用前做 SSRF 防护，拒绝内网/回环地址）。
    pub urls: Vec<String>,
}

impl Default for WebhooksConfig {
    fn default() -> Self {
        Self { enabled: false, urls: Vec::new() }
    }
}

/// 客户简报知识库配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeBaseConfig {
    pub enabled: bool,
    pub folder: String,
}

impl Default for KnowledgeBaseConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            folder: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AsrConfig {
    /// 中文场景使用的引擎（两流均用此引擎）。
    #[serde(alias = "user_engine")]
    pub engine_zh: String,
    /// 英文场景使用的引擎（两流均用此引擎）。
    #[serde(alias = "client_engine")]
    pub engine_en: String,
    /// 本地推理后端：auto | cpu | cuda | metal。Apple GPU 由独立
    /// whisper.cpp/Metal 引擎管理，不使用 sherpa-onnx CoreML provider。
    pub backend: String,
    /// 专业术语热词和确定性纠错配置。
    pub terminology: TerminologyConfig,
    /// 是否启用标点恢复与语义分段（流式引擎且模型已安装时生效）。
    pub punct_enabled: bool,
    /// 阿里云智能语音 AccessKey ID。
    #[serde(default)]
    pub aliyun_access_key_id: String,
    /// 阿里云智能语音 AccessKey Secret。
    #[serde(default)]
    pub aliyun_access_key_secret: String,
    /// 阿里云 NLS 项目 AppKey。
    #[serde(default)]
    pub aliyun_app_key: String,
    /// ASR 模式："auto" | "local" | "cloud"。
    #[serde(default = "default_asr_mode")]
    pub asr_mode: String,
    /// 语言策略："scene"（按场景设定每条流的语言，whisper.cpp 固定解码语言，
    /// 避免自动检测在短句/口音/专业词时漂移到英文）| "auto"（模型自动检测）。
    #[serde(default = "default_language_mode")]
    pub language_mode: String,
}

fn default_language_mode() -> String { "scene".into() }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminologyConfig {
    pub enabled: bool,
    /// 上下文偏置强度；仅支持热词的模型使用。
    pub hotword_score: f32,
    /// 每项一个产品名、人名、缩写或行业术语。
    pub terms: Vec<String>,
    /// 常见误识别 → 正确术语。匹配在 ASR 输出后同步完成，不增加推理延迟。
    pub corrections: std::collections::BTreeMap<String, String>,
}

impl Default for TerminologyConfig {
    fn default() -> Self {
        Self { enabled: false, hotword_score: 1.5, terms: Vec::new(), corrections: Default::default() }
    }
}

impl TerminologyConfig {
    pub fn normalized_terms(&self) -> Vec<String> {
        if !self.enabled { return Vec::new(); }
        let mut terms: Vec<String> = self.terms.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        terms.sort();
        terms.dedup();
        terms.truncate(256);
        terms
    }

    pub fn correct(&self, text: &str) -> String {
        if !self.enabled { return text.to_string(); }
        let mut entries: Vec<_> = self.corrections.iter()
            .filter(|(wrong, right)| !wrong.is_empty() && !right.is_empty())
            .take(256)
            .collect();
        // 长别名优先，避免“向量”先替换导致“向量数据库”规则失效。
        entries.sort_by_key(|(wrong, _)| std::cmp::Reverse(wrong.chars().count()));
        entries.into_iter().fold(text.to_string(), |out, (wrong, right)| out.replace(wrong, right))
    }
}

impl Default for AsrConfig {
    fn default() -> Self {
        Self {
            engine_zh: "qwen3-asr".into(),
            engine_en: "qwen3-asr".into(),
            backend: "auto".into(),
            terminology: TerminologyConfig::default(),
            punct_enabled: true,
            aliyun_access_key_id: String::new(),
            aliyun_access_key_secret: String::new(),
            aliyun_app_key: String::new(),
            asr_mode: "auto".into(),
            language_mode: "scene".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub mic_device: Option<i32>,
    pub loopback_device: Option<i32>,
    /// 采集源："mic"（麦克风，默认）| "loopback"（系统音频，用于视频会议识别对方）。
    #[serde(default = "AudioConfig::default_audio_source")]
    pub audio_source: String,
    /// 麦克风输入增益（dB，0..24）。自动增益开启时这是上限；关闭时按它固定放大。
    pub input_gain_db: f32,
    /// 自动增益。开启时从 0 dB 起步，热麦留在限位之下，安静麦才加到 `input_gain_db`。
    #[serde(default = "AudioConfig::default_auto_gain")]
    pub auto_gain: bool,
    pub ducking: DuckingConfig,
    pub vad: VadConfig,
    pub denoise: DenoiseConfig,
    /// 流式 ASR 文本稳定性端点：结合短暂停顿自然提交。
    pub endpoint: EndpointConfig,
    /// 最短提交时长（ms）：final 段时长低于该值的丢弃（噪音短段抑制，
    /// 减少"无效短段"污染转写/历史）；None/0 = 不限制。
    pub min_segment_ms: Option<u64>,
}

impl AudioConfig {
    fn default_audio_source() -> String { "mic".into() }
    fn default_auto_gain() -> bool { true }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            mic_device: None,
            loopback_device: None,
            audio_source: Self::default_audio_source(),
            input_gain_db: 12.0,
            auto_gain: true,
            ducking: DuckingConfig::default(),
            vad: VadConfig::default(),
            denoise: DenoiseConfig::default(),
            endpoint: EndpointConfig::default(),
            min_segment_ms: None,
        }
    }
}

/// 流式识别的低开销混合端点配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EndpointConfig {
    pub enabled: bool,
    pub stable_ms: u64,
    pub quiet_ms: u64,
    /// 即使文本仍变化，连续强停顿达到该时长也提交。
    pub force_quiet_ms: u64,
    pub quiet_rms: f32,
    pub min_segment_ms: u64,
}

impl Default for EndpointConfig {
    fn default() -> Self {
        Self { enabled: true, stable_ms: 350, quiet_ms: 450, force_quiet_ms: 850, quiet_rms: 0.008, min_segment_ms: 1000 }
    }
}

/// 识别灵敏度预设。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VadPreset {
    /// 标准：平衡灵敏度与抗噪。
    Standard,
    /// 灵敏：捕获弱语音/短句（会议室轻声、快速问答）。
    Sensitive,
    /// 严格：抗背景噪音，长段稳定。
    Strict,
}

impl Default for VadPreset {
    fn default() -> Self {
        Self::Standard
    }
}

impl VadPreset {
    /// 预设参数 (threshold, min_speech_s, min_silence_s, window, max_speech_s)。
    pub fn params(&self) -> (f32, f32, f32, i32, f32) {
        match self {
            VadPreset::Standard => (0.50, 0.25, 0.50, 512, 30.0),
            VadPreset::Sensitive => (0.35, 0.15, 0.30, 512, 30.0),
            VadPreset::Strict => (0.65, 0.35, 0.80, 512, 30.0),
        }
    }
}

/// 流式 VAD 参数（预设 + 可覆盖）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VadConfig {
    /// 灵敏度预设。
    pub preset: VadPreset,
    /// 覆盖：检测阈值（None = 用预设）。
    pub threshold: Option<f32>,
    /// 覆盖：最小语音时长（秒）。
    pub min_speech_ms: Option<u64>,
    /// 覆盖：段结束静音（秒）。
    pub min_silence_ms: Option<u64>,
    /// 覆盖：最长语音（秒）。
    pub max_speech_ms: Option<u64>,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            preset: VadPreset::Standard,
            threshold: None,
            min_speech_ms: None,
            min_silence_ms: None,
            max_speech_ms: None,
        }
    }
}

impl VadConfig {
    /// 解析实际生效参数。
    pub fn effective(&self) -> (f32, f32, f32, i32, f32) {
        let (t, ms, msil, w, maxs) = self.preset.params();
        (
            self.threshold.unwrap_or(t),
            self.min_speech_ms.map(|v| v as f32 / 1000.0).unwrap_or(ms),
            self.min_silence_ms.map(|v| v as f32 / 1000.0).unwrap_or(msil),
            w,
            self.max_speech_ms.map(|v| v as f32 / 1000.0).unwrap_or(maxs),
        )
    }
}

/// 音频预处理（背景噪音处理）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DenoiseConfig {
    /// 总开关。
    pub enabled: bool,
    /// 噪声门：低于该 RMS 的块视为静音（抑制稳态背景噪音）。
    pub gate_threshold: f32,
    /// 高通滤波开关（去除低频轰鸣/空调声）。
    pub highpass: bool,
    /// 高通截止频率（Hz）。
    pub highpass_cutoff_hz: f32,
}

impl Default for DenoiseConfig {
    fn default() -> Self {
        Self {
            // 默认关闭降噪：噪声门会把远端/轻声的弱信号块整体静音，导致 VAD 判"无声"。
            // 保持默认关闭以保留弱语音识别能力；嘈杂环境可在设置页手动开启（gate 0.008 较温和）。
            enabled: false,
            gate_threshold: 0.008,
            highpass: true,
            highpass_cutoff_hz: 100.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DuckingConfig {
    pub enabled: bool,
    pub threshold: f32,
    pub factor: f32,
}

impl Default for DuckingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold: 0.04,
            factor: 0.35,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    pub default: String,
    pub providers: std::collections::HashMap<String, LlmProviderConfig>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        let mut providers = std::collections::HashMap::new();
        providers.insert(
            "deepseek".into(),
            LlmProviderConfig {
                base_url: Some("https://api.deepseek.com/v1".into()),
                model: "deepseek-chat".into(),
                api_key: String::new(),
            },
        );
        providers.insert(
            "ollama".into(),
            LlmProviderConfig {
                base_url: Some("http://localhost:11434/v1".into()),
                model: "llama3".into(),
                api_key: "ollama".into(),
            },
        );
        Self {
            default: "deepseek".into(),
            providers,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmProviderConfig {
    pub base_url: Option<String>,
    pub model: String,
    pub api_key: String,
}

impl Default for LlmProviderConfig {
    fn default() -> Self {
        Self {
            base_url: None,
            model: "deepseek-chat".into(),
            api_key: String::new(),
        }
    }
}

/// 插件配置表。
///
/// **通用表，不认识具体插件。** 键是插件 id，值的结构由插件自己的
/// `default_config()` 定义；这里只负责原样存取。缺省是空表 —— 每个插件的
/// 默认值归插件自己，配置文件里没写就是「用默认」。
///
/// 破坏性变更（设计 §4）：阶段 5 之前这里是 `term_explainer` /`translator` /
/// `brief_retriever` 三个具名字段。旧配置文件里的这三段会被原样读进
/// `entries`，键名相同，所以 `enabled` / `cooldown_seconds` 仍然生效；
/// 不做读时迁移。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginsConfig {
    /// 通用插件表：键是插件 id，值由插件自己的 default_config() 定义结构。
    #[serde(flatten)]
    pub entries: std::collections::BTreeMap<String, serde_json::Value>,
    /// 纪要模板 —— 不是插件配置，是宿主自己的设置，保持具名。
    pub notes: NotesConfig,
}

impl PluginsConfig {
    /// 读某个插件的某个布尔键（表里没有该插件 / 该键时返回 `default`）。
    /// 只给宿主展示用（doctor / API），真正的合并在 `build_registry` 里。
    pub fn get_bool(&self, id: &str, key: &str, default: bool) -> bool {
        self.entries
            .get(id)
            .and_then(|v| v.get(key))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(default)
    }

    /// 读某个插件的字符串键。
    pub fn get_str(&self, id: &str, key: &str, default: &str) -> String {
        self.entries
            .get(id)
            .and_then(|v| v.get(key))
            .and_then(serde_json::Value::as_str)
            .unwrap_or(default)
            .to_string()
    }

    pub fn has_plugin(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }

    /// 应用前端提交的 `plugins` 表（设置面板 / API 保存）。
    ///
    /// 逐插件逐键合并，不认识具体插件 —— 前端提交什么 id 就存什么 id，
    /// 校验归插件自己（读配置时 `get_*` 都带默认值）。`notes` 不是插件，
    /// 单独走具名字段。
    pub fn apply_updates(&mut self, updates: &serde_json::Value) {
        let Some(obj) = updates.as_object() else {
            return;
        };
        for (id, patch) in obj {
            if id == "notes" {
                if let Some(t) = patch.get("template").and_then(|v| v.as_str()) {
                    self.notes.template = t.to_string();
                }
                continue;
            }
            self.merge_entry(id, patch);
        }
    }

    /// 把 `patch` 里的键并进 `[plugins.<id>]`（未提交的键保留）。
    pub fn merge_entry(&mut self, id: &str, patch: &serde_json::Value) {
        let Some(patch) = patch.as_object() else {
            return;
        };
        let entry = self
            .entries
            .entry(id.to_string())
            .or_insert_with(|| serde_json::Value::Object(Default::default()));
        if !entry.is_object() {
            *entry = serde_json::Value::Object(Default::default());
        }
        let Some(dst) = entry.as_object_mut() else {
            return;
        };
        for (k, v) in patch {
            dst.insert(k.clone(), v.clone());
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotesConfig {
    pub template: String,
}

impl Default for NotesConfig {
    fn default() -> Self {
        Self {
            template: "standard_meeting".into(),
        }
    }
}

/// 会议录音配置（边用边录，形成"录制 → 裁剪 → 回放验证"闭环）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingConfig {
    /// 监听时是否自动保存录音。
    pub enabled: bool,
    /// 录音目录（相对 data_dir 或绝对路径；空 = `<data_dir>/recordings`）。
    pub dir: String,
    /// 是否自动做静音裁剪（预留：当前由 `talksage trim` 手动完成）。
    pub clean_silence: bool,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: String::new(),
            clean_silence: false,
        }
    }
}

impl RecordingConfig {
    /// 解析录音目录：相对 data_dir 解析；绝对路径原样返回。
    pub fn resolve_dir(&self, data_dir: &Path) -> PathBuf {
        let p = PathBuf::from(&self.dir);
        if p.is_absolute() {
            p
        } else if self.dir.trim().is_empty() {
            data_dir.join("recordings")
        } else {
            data_dir.join(p)
        }
    }
}

/// 会话质量评估配置（噪音检测阈值）。
///
/// 用于判定"有效语音 / 噪音 / 静音"会话并决定是否跳过下游分析。
/// `auto_detect = true` 时，能量类阈值（silence_rms / high_rms）会根据
/// 会话中非语音块的背景噪音水平自动计算，覆盖手工设定值。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct QualityConfig {
    /// 自动检测背景噪音并自动设置能量阈值。
    pub auto_detect: bool,
    /// 文本噪音评分阈值（0..1）：段文本噪音分高于此值判噪音。默认 0.45。
    pub text_noise_threshold: f32,
    /// 静音判定：语音占比低于此值（0..1）。默认 0.15。
    pub min_speech_ratio: f32,
    /// 噪音判定：语音占比高于此值（0..1，几乎不停顿 = 持续噪音/旁人说话）。默认 0.85。
    pub max_speech_ratio: f32,
    /// 静音能量阈值（avg_rms 低于此值且无语音 → 静音）。默认 0.01。
    pub silence_rms: f32,
    /// 高能量噪音阈值（avg_rms 高于此值 → 环境噪音大）。默认 0.5。
    pub high_rms: f32,
}

impl Default for QualityConfig {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacyConfig {
    pub recording_consent_accepted: bool,
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            recording_consent_accepted: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub token: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "127.0.0.1".into(),
            port: 8080,
            token: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 已下线的 `[session]` 段（sqlite / export_markdown / record_audio 三个开关
    /// 从来没有代码读，删掉了）不能让老配置文件加载失败 —— 用户机器上还留着它。
    #[test]
    fn removed_session_section_is_ignored_by_old_config_files() {
        let raw = r#"
[asr]
engine_zh = "qwen3-asr"

[session]
sqlite = true
export_markdown = true
record_audio = true
"#;
        let cfg: Config = toml::from_str(raw).expect("含已下线段的老配置仍应能加载");
        assert_eq!(cfg.asr.engine_zh, "qwen3-asr", "其余字段照常解析");
        assert!(cfg.audio.auto_gain, "没写 auto_gain 的旧配置默认开启");
    }

    #[test]
    fn auto_gain_switch_round_trips_and_can_be_turned_off() {
        let raw = r#"
[audio]
input_gain_db = 12.0
auto_gain = false
"#;
        let cfg: Config = toml::from_str(raw).expect("应能解析自动增益开关");
        assert!(!cfg.audio.auto_gain);
        let mut cfg = Config::default();
        apply_updates(&mut cfg, &serde_json::json!({ "audio": { "auto_gain": false } }));
        assert!(!cfg.audio.auto_gain);
        apply_updates(&mut cfg, &serde_json::json!({ "audio": { "auto_gain": true, "input_gain_db": 6 } }));
        assert!(cfg.audio.auto_gain);
        assert!((cfg.audio.input_gain_db - 6.0).abs() < 1e-4);
    }

    #[test]
    fn session_dirs_follow_per_session_layout() {
        let data = std::path::Path::new("/data");
        assert_eq!(
            session_dir(data, 7),
            std::path::PathBuf::from("/data/sessions/7")
        );
        assert_eq!(
            session_recordings_dir(data, 7),
            std::path::PathBuf::from("/data/sessions/7/recordings")
        );
        assert_eq!(
            session_exports_dir(data, 7),
            std::path::PathBuf::from("/data/sessions/7/exports")
        );
        // 不同会话隔离
        assert_ne!(session_dir(data, 7), session_dir(data, 8));
    }

    /// `ConfigManager::load` 末尾会调 `apply_env_overrides` 读进程环境变量，
    /// 而 `env_overrides_win` 会 `set_var` —— 环境变量是进程全局的，Rust 测试
    /// 默认并行，两者相撞时读方会拿到别人设的值（实测连跑 5 次失败 4 次，
    /// 现象是 user_file_overrides_defaults 读到 7070 而非文件里的 9090）。
    ///
    /// 所有触碰环境变量的测试在此串行。
    static ENV_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        // 只需互斥、不共享状态，前一个测试 panic 导致的毒化可以忽略。
        ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn defaults_load_without_file() {
        let _env = env_lock();
        let mgr = ConfigManager::load(None, None).unwrap();
        let c = mgr.snapshot();
        assert_eq!(c.asr.engine_zh, "qwen3-asr");
        assert_eq!(c.server.host, "127.0.0.1");
        assert!(!c.server.enabled);
        assert_eq!(c.audio.vad.effective(), (0.50, 0.25, 0.50, 512, 30.0));
    }

    #[test]
    fn user_file_overrides_defaults() {
        let _env = env_lock();
        let dir = std::env::temp_dir().join(format!("talksage-cfg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("talksage.toml");
        std::fs::write(
            &file,
            r#"
[asr]
backend = "cuda"

[server]
enabled = true
port = 9090

[audio]
min_segment_ms = 600
"#,
        )
        .unwrap();
        let mgr = ConfigManager::load(None, Some(&file)).unwrap();
        let c = mgr.snapshot();
        assert_eq!(c.asr.backend, "cuda");
        assert!(c.server.enabled);
        assert_eq!(c.server.port, 9090);
        // 最短提交时长（噪音短段抑制）
        assert_eq!(c.audio.min_segment_ms, Some(600));
        // 未覆盖字段保持默认
        assert_eq!(c.asr.engine_zh, "qwen3-asr");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn old_knowledge_base_section_migrates_into_obsidian_source() {
        let _env = env_lock();
        let dir = std::env::temp_dir().join(format!("talksage-cfg-kb-mig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("talksage.toml");
        std::fs::write(
            &file,
            r#"
[knowledge_base]
enabled = true
folder = "D:\\Obsidian"
"#,
        )
        .unwrap();
        let c = ConfigManager::load(None, Some(&file)).unwrap().snapshot();
        assert_eq!(c.plugins.get_str("knowledge_obsidian", "folder", ""), "D:\\Obsidian");
        assert!(c.plugins.get_bool("knowledge_obsidian", "enabled", false));
        assert_eq!(c.knowledge_base.folder, "D:\\Obsidian");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn existing_obsidian_plugin_folder_is_not_overwritten_by_old_key() {
        let _env = env_lock();
        let dir = std::env::temp_dir().join(format!("talksage-cfg-kb-keep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("talksage.toml");
        std::fs::write(
            &file,
            r#"
[plugins.knowledge_obsidian]
enabled = true
folder = "C:\\Vault"

[knowledge_base]
enabled = false
folder = "D:\\Obsidian"
"#,
        )
        .unwrap();
        let c = ConfigManager::load(None, Some(&file)).unwrap().snapshot();
        assert_eq!(c.plugins.get_str("knowledge_obsidian", "folder", ""), "C:\\Vault");
        assert_eq!(c.knowledge_base.folder, "C:\\Vault", "投影以源插件为准");
        assert!(c.knowledge_base.enabled);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn env_overrides_win() {
        let _env = env_lock();
        unsafe {
            std::env::set_var("TALKSAGE_SERVER_PORT", "7070");
        }
        let mgr = ConfigManager::load(None, None).unwrap();
        assert_eq!(mgr.snapshot().server.port, 7070);
        unsafe {
            std::env::remove_var("TALKSAGE_SERVER_PORT");
        }
    }

    /// 模板建议的敏感字段环境变量（TALKSAGE_LLM_API_KEY / ALIYUN_*）必须真正生效。
    #[test]
    fn env_overrides_sensitive_fields() {
        let _env = env_lock();
        unsafe {
            std::env::set_var("TALKSAGE_LLM_API_KEY", "sk-env-test");
            std::env::set_var("ALIYUN_ACCESS_ID", "akid-env");
            std::env::set_var("ALIYUN_ACCESS_SECRET", "aksec-env");
            std::env::set_var("ALIYUN_APP_ID", "appkey-env");
        }
        let mgr = ConfigManager::load(None, None).unwrap();
        let snap = mgr.snapshot();
        // 默认 provider 是 deepseek
        assert_eq!(snap.llm.providers["deepseek"].api_key, "sk-env-test");
        assert_eq!(snap.asr.aliyun_access_key_id, "akid-env");
        assert_eq!(snap.asr.aliyun_access_key_secret, "aksec-env");
        assert_eq!(snap.asr.aliyun_app_key, "appkey-env");
        unsafe {
            std::env::remove_var("TALKSAGE_LLM_API_KEY");
            std::env::remove_var("ALIYUN_ACCESS_ID");
            std::env::remove_var("ALIYUN_ACCESS_SECRET");
            std::env::remove_var("ALIYUN_APP_ID");
        }
    }

    #[test]
    fn update_persists_and_reloads() {
        let dir = std::env::temp_dir().join(format!("talksage-cfg-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("talksage.toml");
        let mgr = ConfigManager::load(Some(dir.clone()), Some(&file)).unwrap();
        mgr.update(|c| {
            c.llm.default = "kimi".into();
            c.plugins
                .merge_entry("translator", &serde_json::json!({ "enabled": false }));
        })
        .unwrap();

        // 重新加载同一目录，应读到更新后的值
        let reloaded = ConfigManager::load(Some(dir.clone()), Some(&file)).unwrap();
        assert_eq!(reloaded.snapshot().llm.default, "kimi");
        assert!(!reloaded.snapshot().plugins.get_bool("translator", "enabled", true));
        // 未修改字段保持默认
        assert_eq!(reloaded.snapshot().asr.engine_zh, "qwen3-asr");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn config_file_follows_config_dir_env() {
        let _env = env_lock();
        let cfg_dir = std::env::temp_dir().join(format!("talksage-cfg-cfgdir-{}", std::process::id()));
        std::fs::create_dir_all(&cfg_dir).unwrap();
        unsafe {
            std::env::set_var("TALKSAGE_CONFIG_DIR", &cfg_dir);
        }
        // 数据目录与配置目录分离：配置文件落在 TALKSAGE_CONFIG_DIR，而非数据目录
        let data_dir = std::env::temp_dir().join(format!("talksage-cfg-datadir-{}", std::process::id()));
        let file = default_config_file(&data_dir);
        assert_eq!(file, cfg_dir.join("talksage.toml"));
        unsafe {
            std::env::remove_var("TALKSAGE_CONFIG_DIR");
        }
        // 未设时回退到数据目录（兼容旧版）
        let file = default_config_file(&data_dir);
        assert_eq!(file, data_dir.join("talksage.toml"));
        std::fs::remove_dir_all(&cfg_dir).ok();
    }

    #[test]
    fn snapshot_returns_independent_clone() {
        let dir = std::env::temp_dir().join(format!("talksage-cfg-snap-{}", std::process::id()));
        let mgr = ConfigManager::from_config(Config::default(), dir.clone());
        let mut snap = mgr.snapshot();
        snap.server.port = 12345;
        assert_eq!(mgr.snapshot().server.port, 8080);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn scene_conversation_is_the_default() {
        let cfg = Config::default();
        let p = cfg.scene.effective();
        assert_eq!(cfg.scene.mode, SceneMode::Conversation);
        assert_eq!(p.vad_preset, VadPreset::Standard);
        assert!(!p.denoise_enabled);
        assert_eq!(p.min_segment_ms, 300);
        assert_eq!(p.asr_segment_ms, 4_000);
        assert_eq!(p.user_engine, "qwen3-asr");
        assert!(p.client_enabled);
        assert_eq!(p.language, "zh");
        assert_eq!(
            p.plugin_allowlist,
            vec!["term_explainer", "brief_retriever", "key_point_llm"]
        );
        assert_eq!(p.speaker_mode, SpeakerMode::Channel);
        assert_eq!(p.translation_mode, TranslationMode::Off);
        // 与场景 to_* 转换一致
        assert_eq!(p.to_vad_config().effective(), (0.50, 0.25, 0.50, 512, 30.0));
    }

    #[test]
    fn scene_templates_express_distinct_workloads() {
        let dictation = scene_params(SceneMode::Dictation);
        let bilingual = scene_params(SceneMode::Bilingual);
        let live_translation = scene_params(SceneMode::LiveTranslation);
        let meeting = scene_params(SceneMode::Meeting);
        let lecture = scene_params(SceneMode::Lecture);

        assert_eq!(dictation.vad_preset, VadPreset::Sensitive);
        assert!(!dictation.client_enabled, "听写场景应单流");
        assert!(dictation.plugin_allowlist.contains(&"key_point_llm".to_string()), "听写场景应允许要点聚合");
        assert_eq!(dictation.vad_min_silence_ms, Some(600));
        assert_eq!(dictation.asr_segment_ms, 5_000);

        assert_eq!(bilingual.translation_mode, TranslationMode::Bidirectional);
        assert_eq!(bilingual.language, "zh");
        assert_eq!(bilingual.client_language, "en");
        assert!(bilingual.client_enabled);

        assert_eq!(live_translation.translation_mode, TranslationMode::Bidirectional);
        assert!(!live_translation.client_enabled, "实时翻译默认单流");
        assert!(live_translation.plugin_allowlist.contains(&"translator".to_string()));
        assert_eq!(live_translation.language, "zh");
        assert_eq!(live_translation.client_language, "en");
        assert_eq!(live_translation.asr_segment_ms, 3_000);

        assert_eq!(meeting.speaker_mode, SpeakerMode::Voiceprint);
        assert_eq!(meeting.language, "zh");
        assert_eq!(meeting.asr_segment_ms, 6_000);

        assert_eq!(lecture.vad_max_speech_ms, Some(60_000));

        let cfg = SceneConfig { mode: SceneMode::Meeting, custom: scene_params(SceneMode::Custom), presets: default_scene_presets(), active_preset: None, lexicon_ids: Default::default() };
        assert_eq!(cfg.effective().vad_preset, meeting.vad_preset);

        let cfg_custom = SceneConfig { mode: SceneMode::Custom, custom: dictation.clone(), presets: default_scene_presets(), active_preset: None, lexicon_ids: Default::default() };
        assert_eq!(cfg_custom.effective().vad_preset, VadPreset::Sensitive);
    }

    #[test]
    fn scene_custom_roundtrip_via_toml() {
        let _env = env_lock();
        let dir = std::env::temp_dir().join(format!("talksage-cfg-scene-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("talksage.toml");
        std::fs::write(
            &file,
            r#"
[scene]
mode = "dictation"
"#,
        )
        .unwrap();
        let mgr = ConfigManager::load(None, Some(&file)).unwrap();
        let cfg = mgr.snapshot();
        assert_eq!(cfg.scene.mode, SceneMode::Dictation);
        assert_eq!(cfg.scene.effective().vad_preset, VadPreset::Sensitive);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plugins_config_is_a_generic_table() {
        let mut c = Config::default();
        c.plugins.entries.insert(
            "term_explainer".into(),
            serde_json::json!({ "enabled": false, "cooldown_seconds": 99.0 }),
        );
        let toml = toml::to_string(&c).expect("应可序列化");
        assert!(toml.contains("term_explainer"), "通用表应写进 toml");
    }

    /// 通用表要能装宿主完全不认识的插件 —— 这是「加插件不用改配置结构」的前提。
    #[test]
    fn unknown_plugin_ids_survive_a_toml_roundtrip() {
        let _env = env_lock();
        let dir = std::env::temp_dir().join(format!("talksage-cfg-plug-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("talksage.toml");
        std::fs::write(
            &file,
            r#"
[plugins.some_future_plugin]
enabled = true
knob = 42
"#,
        )
        .unwrap();
        let cfg = ConfigManager::load(None, Some(&file)).unwrap().snapshot();
        assert_eq!(
            cfg.plugins.entries.get("some_future_plugin").and_then(|v| v.get("knob")),
            Some(&serde_json::json!(42))
        );
        // notes 仍是具名字段，不该被吸进通用表
        assert!(!cfg.plugins.entries.contains_key("notes"), "notes 不是插件");
        assert_eq!(cfg.plugins.notes.template, "standard_meeting");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 场景用 allowlist：不在列表里的插件一律关闭。
    /// 用 allowlist 而非 denylist —— 新增插件不会因为某个场景忘了更新而意外开启。
    #[test]
    fn dictation_scene_allows_key_point_llm_only() {
        let allow = scene_params(SceneMode::Dictation).plugin_allowlist;
        assert!(allow.contains(&"key_point_llm".to_string()), "听写模式应允许要点聚合");
        for id in ["term_explainer", "translator", "brief_retriever"] {
            assert!(!allow.contains(&id.to_string()), "听写模式不应允许 {id}");
        }
    }

    #[test]
    fn meeting_scene_allows_all_analysis_plugins() {
        let allow = scene_params(SceneMode::Meeting).plugin_allowlist;
        for id in ["term_explainer", "translator", "brief_retriever", "key_point_llm"] {
            assert!(allow.contains(&id.to_string()), "会议模式应允许 {id}");
        }
    }

    #[test]
    fn bilingual_scene_allows_all_analysis_plugins() {
        let allow = scene_params(SceneMode::Bilingual).plugin_allowlist;
        for id in ["term_explainer", "translator", "brief_retriever", "key_point_llm"] {
            assert!(allow.contains(&id.to_string()), "双语模式应允许 {id}");
        }
    }

    #[test]
    fn bilingual_scene_enables_translator() {
        let p = scene_params(SceneMode::Bilingual);
        assert!(p.plugin_allowlist.contains(&"translator".to_string()));
        assert_eq!(p.language, "zh");
        assert_eq!(p.client_language, "en");
    }

    /// 演讲保留简报插件，但没有客户流 —— 检索主讲人由 pipeline 的 include_user 覆盖实现。
    #[test]
    fn lecture_keeps_brief_retriever_without_a_client_stream() {
        let p = scene_params(SceneMode::Lecture);
        assert!(!p.client_enabled, "演讲是单流");
        assert!(
            p.plugin_allowlist.contains(&"brief_retriever".to_string()),
            "演讲应保留简报，而不是从 allowlist 拿掉"
        );
    }

    #[test]
    fn apply_scene_params_replaces_the_whole_allowlist() {
        let mut p = scene_params(SceneMode::Meeting);
        apply_scene_params(&mut p, &serde_json::json!({ "plugin_allowlist": ["translator"] }));
        assert_eq!(p.plugin_allowlist, vec!["translator"]);
        // 未提交时保留原值
        apply_scene_params(&mut p, &serde_json::json!({ "denoise_enabled": true }));
        assert_eq!(p.plugin_allowlist, vec!["translator"]);
    }

    #[test]
    fn apply_scene_params_clamps_asr_segment_duration() {
        let mut p = scene_params(SceneMode::Custom);
        apply_scene_params(&mut p, &serde_json::json!({ "asr_segment_ms": 3500 }));
        assert_eq!(p.asr_segment_ms, 3500);
        apply_scene_params(&mut p, &serde_json::json!({ "asr_segment_ms": 120_000 }));
        assert_eq!(p.asr_segment_ms, 60_000);
        apply_scene_params(&mut p, &serde_json::json!({ "asr_segment_ms": 0 }));
        assert_eq!(p.asr_segment_ms, 0);
    }

    #[test]
    fn apply_scene_params_updates_language_translation_and_speaker_policy() {
        let mut p = scene_params(SceneMode::Custom);
        apply_scene_params(
            &mut p,
            &serde_json::json!({
                "language": "en",
                "client_language": "zh",
                "translation_mode": "client_to_user",
                "speaker_mode": "voiceprint"
            }),
        );
        assert_eq!(p.language, "en");
        assert_eq!(p.client_language, "zh");
        assert_eq!(p.translation_mode, TranslationMode::ClientToUser);
        assert_eq!(p.speaker_mode, SpeakerMode::Voiceprint);
    }

    #[test]
    fn old_user_language_key_still_works_in_apply_scene_params() {
        let mut p = scene_params(SceneMode::Custom);
        apply_scene_params(
            &mut p,
            &serde_json::json!({ "user_language": "en" }),
        );
        assert_eq!(p.language, "en", "旧键 user_language 应映射到 language");
    }

    #[test]
    fn builtin_scene_presets_resolve_over_base_template() {
        let presets = default_scene_presets();
        let ids: Vec<_> = presets.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&"interview_debrief"));
        assert!(ids.contains(&"quality_assurance"));
        assert!(ids.contains(&"sales_visit"));
        let mut seen = std::collections::HashSet::new();
        for id in &ids {
            assert!(seen.insert(id), "预设 id 重复: {id}");
        }
        // 面试复盘：以 meeting 为基底，只覆盖 asr_segment_ms
        let interview = presets.iter().find(|p| p.id == "interview_debrief").unwrap();
        assert_eq!(interview.base, SceneMode::Meeting);
        let p = interview.resolve();
        assert_eq!(p.speaker_mode, SpeakerMode::Voiceprint, "基底 meeting 的声纹策略应保留");
        assert_eq!(p.asr_segment_ms, 8000, "覆盖参数应生效");
        assert_eq!(p.plugin_allowlist, scene_params(SceneMode::Meeting).plugin_allowlist);
    }

    #[test]
    fn apply_preset_update_materializes_custom_params() {
        let mut cfg = Config::default();
        apply_updates(&mut cfg, &serde_json::json!({ "scene": { "apply_preset": "sales_visit" } }));
        assert_eq!(cfg.scene.mode, SceneMode::Custom, "套用模板应切到自定义模式");
        assert_eq!(cfg.scene.active_preset.as_deref(), Some("sales_visit"));
        let conv = scene_params(SceneMode::Conversation);
        assert_eq!(cfg.scene.custom.client_enabled, conv.client_enabled);
        assert_eq!(cfg.scene.custom.language, "zh");
        assert_eq!(cfg.scene.custom.asr_segment_ms, 5000, "sales_visit 覆盖 asr_segment_ms");
        assert_eq!(cfg.plugins.notes.template, "negotiation", "预设应联动全局默认纪要模板");
        // 未知 id：静默忽略，不破坏现状
        let mut cfg2 = Config::default();
        apply_updates(&mut cfg2, &serde_json::json!({ "scene": { "apply_preset": "nope" } }));
        assert_eq!(cfg2.scene.mode, SceneMode::Conversation);
        assert_eq!(cfg2.scene.active_preset, None);
        assert_eq!(cfg2.plugins.notes.template, "standard_meeting");
        // 切回内置模式清除 active 标记
        let mut cfg3 = Config::default();
        apply_updates(&mut cfg3, &serde_json::json!({ "scene": { "apply_preset": "quality_assurance" } }));
        apply_updates(&mut cfg3, &serde_json::json!({ "scene": { "mode": "lecture" } }));
        assert_eq!(cfg3.scene.active_preset, None);
    }

    #[test]
    fn user_defined_scene_preset_survives_toml_roundtrip() {
        let _env = env_lock();
        let dir = std::env::temp_dir().join(format!("talksage-cfg-preset-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("talksage.toml");
        std::fs::write(
            &file,
            r#"[scene]
mode = "conversation"

[[scene.presets]]
id = "court_review"
label = "庭审核对"
description = "会议基底的庭审录音复盘（自定义模板示例）"
base = "meeting"
notes_template = "negotiation"

[scene.presets.overrides]
asr_segment_ms = 10000
min_segment_ms = 0
"#,
        )
        .unwrap();
        let cfg = ConfigManager::load(None, Some(&file)).unwrap().snapshot();
        let court = cfg.scene.presets.iter().find(|p| p.id == "court_review").expect("自定义模板应解析");
        assert_eq!(court.label, "庭审核对");
        assert_eq!(court.base, SceneMode::Meeting);
        assert_eq!(court.notes_template.as_deref(), Some("negotiation"), "自定义模板的 notes_template 应往返保留");
        assert_eq!(court.resolve().asr_segment_ms, 10_000);
        assert_eq!(court.resolve().speaker_mode, SpeakerMode::Voiceprint);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bilingual_mode_deserializes_from_old_translation_key() {
        let _env = env_lock();
        let dir = std::env::temp_dir().join(format!("talksage-cfg-bilingual-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("talksage.toml");
        std::fs::write(&file, "[scene]\nmode = \"translation\"\n").unwrap();
        let cfg = ConfigManager::load(None, Some(&file)).unwrap().snapshot();
        assert_eq!(cfg.scene.mode, SceneMode::Bilingual, "旧 translation 配置应反序列化为 Bilingual");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scene_custom_params_persist() {
        let dir = std::env::temp_dir().join(format!("talksage-cfg-scenec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("talksage.toml");
        let mgr = ConfigManager::load(Some(dir.clone()), Some(&file)).unwrap();
        mgr.update(|c| {
            c.scene.mode = SceneMode::Custom;
            c.scene.custom.vad_preset = VadPreset::Strict;
            c.scene.custom.min_segment_ms = 500;
            c.scene.custom.client_enabled = false;
        })
        .unwrap();
        let reloaded = ConfigManager::load(Some(dir.clone()), Some(&file)).unwrap();
        let c = reloaded.snapshot();
        assert_eq!(c.scene.mode, SceneMode::Custom);
        let p = c.scene.effective();
        assert_eq!(p.vad_preset, VadPreset::Strict);
        assert_eq!(p.min_segment_ms, 500);
        assert!(!p.client_enabled);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn terminology_normalizes_and_corrects_long_alias_first() {
        let mut terminology = TerminologyConfig {
            enabled: true,
            hotword_score: 1.5,
            terms: vec![" TalkSage ".into(), "".into(), "TalkSage".into(), "向量数据库".into()],
            corrections: Default::default(),
        };
        terminology.corrections.insert("向量".into(), "Vector".into());
        terminology.corrections.insert("向量数据库".into(), "Vector DB".into());
        terminology.corrections.insert("拓思者".into(), "TalkSage".into());
        assert_eq!(terminology.normalized_terms(), vec!["TalkSage", "向量数据库"]);
        assert_eq!(terminology.correct("拓思者使用向量数据库"), "TalkSage使用Vector DB");
    }

    #[test]
    fn asr_config_has_aliyun_fields() {
        let cfg = AsrConfig::default();
        assert_eq!(cfg.engine_zh, "qwen3-asr");
        assert_eq!(cfg.engine_en, "qwen3-asr");
        assert!(cfg.aliyun_access_key_id.is_empty());
        assert!(cfg.aliyun_access_key_secret.is_empty());
        assert!(cfg.aliyun_app_key.is_empty());
        assert_eq!(cfg.asr_mode, "auto");
    }

    #[test]
    fn disabled_terminology_is_a_passthrough() {
        let mut terminology = TerminologyConfig::default();
        terminology.terms.push("TalkSage".into());
        terminology.corrections.insert("拓思者".into(), "TalkSage".into());
        assert!(terminology.normalized_terms().is_empty());
        assert_eq!(terminology.correct("拓思者"), "拓思者");
    }
}

/// 设置页配置面：快照出口与更新入口的行为锁。
///
/// 这一组测试守的是同一件事 —— 设置页读到什么就该能原样写回什么。
/// 破了它，用户的表现就是「打开设置页点一下保存，配置被清空」。
#[cfg(test)]
mod config_plane_tests {
    use super::*;

    fn plugins_stub() -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::new()
    }

    fn masked(cfg: &Config) -> serde_json::Value {
        ui_config_json(cfg, plugins_stub(), SecretPolicy::Mask)
    }

    #[test]
    fn snapshot_carries_every_top_level_config_section() {
        // 手挑字段的快照每加一个配置段就漏一个（scene / recording / quality /
        // network 都漏过）。这里直接对着 Config 的序列化结果比键集合：
        // 新增配置段却没进快照 —— 也就是设置页读不到 —— 会当场红。
        let cfg = Config::default();
        let full = serde_json::to_value(&cfg).unwrap();
        let snapshot = masked(&cfg);
        for key in full.as_object().unwrap().keys() {
            assert!(
                snapshot.get(key).is_some(),
                "快照缺少配置段 `{key}`：设置页会拿默认值当真值，保存时覆盖用户配置"
            );
        }
    }

    #[test]
    fn snapshot_masks_credentials_but_keeps_identifiers() {
        let mut cfg = Config::default();
        cfg.llm.providers.insert(
            "deepseek".into(),
            LlmProviderConfig { base_url: None, model: "deepseek-chat".into(), api_key: "sk-1234567890abcdef".into() },
        );
        cfg.asr.aliyun_access_key_id = "LTAI5tSomeKeyId".into();
        cfg.asr.aliyun_access_key_secret = "verySecretValue123".into();
        cfg.asr.aliyun_app_key = "app-key-plain".into();
        cfg.server.token = "server-token-value".into();

        let v = masked(&cfg);
        let body = v.to_string();
        for secret in ["sk-1234567890abcdef", "verySecretValue123", "server-token-value"] {
            assert!(!body.contains(secret), "密钥明文出现在 headless 快照里: {secret}");
        }
        // 标识不是凭据：设置页要显示，「检查」按钮要拿去验签。
        assert_eq!(v["asr"]["aliyun_access_key_id"], "LTAI5tSomeKeyId");
        assert_eq!(v["asr"]["aliyun_app_key"], "app-key-plain");
    }

    #[test]
    fn desktop_snapshot_keeps_secrets_readable() {
        // 桌面端走 IPC：同进程同用户，输入框里本来就该显示真值。
        let mut cfg = Config::default();
        cfg.asr.aliyun_access_key_secret = "verySecretValue123".into();
        let v = ui_config_json(&cfg, plugins_stub(), SecretPolicy::Reveal);
        assert_eq!(v["asr"]["aliyun_access_key_secret"], "verySecretValue123");
    }

    #[test]
    fn masked_secret_written_back_unchanged_keeps_the_stored_value() {
        // 设置页拿到掩码 → 用户改了别的 tab → 保存时把掩码原样提交回来。
        // 这一步一旦按字面写入，用户的 key 就没了。
        let mut cfg = Config::default();
        cfg.llm.providers.insert(
            "deepseek".into(),
            LlmProviderConfig { base_url: None, model: "deepseek-chat".into(), api_key: "sk-1234567890abcdef".into() },
        );
        cfg.asr.aliyun_access_key_secret = "verySecretValue123".into();

        let snapshot = masked(&cfg);
        let updates = serde_json::json!({
            "llm": { "default": "deepseek", "providers": { "deepseek": { "api_key": snapshot["llm"]["providers"]["deepseek"]["api_key"] } } },
            "asr": { "aliyun_access_key_secret": snapshot["asr"]["aliyun_access_key_secret"] },
        });
        apply_updates(&mut cfg, &updates);

        assert_eq!(cfg.llm.providers["deepseek"].api_key, "sk-1234567890abcdef");
        assert_eq!(cfg.asr.aliyun_access_key_secret, "verySecretValue123");
    }

    #[test]
    fn a_real_new_secret_replaces_and_an_empty_one_clears() {
        let mut cfg = Config::default();
        cfg.llm.providers.insert(
            "deepseek".into(),
            LlmProviderConfig { base_url: None, model: "deepseek-chat".into(), api_key: "sk-old".into() },
        );

        apply_updates(&mut cfg, &serde_json::json!({
            "llm": { "providers": { "deepseek": { "api_key": "sk-brand-new-key" } } }
        }));
        assert_eq!(cfg.llm.providers["deepseek"].api_key, "sk-brand-new-key");

        // 清空必须仍然可行：空串是「用户主动删掉」，不是「没读到」。
        apply_updates(&mut cfg, &serde_json::json!({
            "llm": { "providers": { "deepseek": { "api_key": "" } } }
        }));
        assert_eq!(cfg.llm.providers["deepseek"].api_key, "");
    }

    #[test]
    fn short_secrets_are_masked_whole() {
        assert_eq!(mask_secret(""), "");
        assert_eq!(mask_secret("   "), "");
        assert_eq!(mask_secret("short"), "••••••••");
        assert!(mask_secret("sk-1234567890abcdef").starts_with("sk-"));
        assert!(mask_secret("sk-1234567890abcdef").ends_with("cdef"));
    }

    #[test]
    fn secret_input_falls_back_to_stored_for_empty_or_masked() {
        let stored = "sk-1234567890abcdef";
        assert_eq!(resolve_secret_input(None, stored), stored);
        assert_eq!(resolve_secret_input(Some(""), stored), stored);
        assert_eq!(resolve_secret_input(Some(&mask_secret(stored)), stored), stored);
        // 用户真的改了 → 用新值（「检查」按钮要验的是输入框里的那把 key）。
        assert_eq!(resolve_secret_input(Some("sk-typed-by-user"), stored), "sk-typed-by-user");
    }

    #[test]
    fn updates_cover_the_sections_the_settings_page_submits() {
        // recording / quality / network / audio_source 曾经只有桌面端认（或两边都不认），
        // headless 保存后一切照旧 —— 用户改完设置以为生效了。
        let mut cfg = Config::default();
        apply_updates(&mut cfg, &serde_json::json!({
            "audio": { "audio_source": "loopback" },
            "recording": { "enabled": false, "dir": "D:/rec", "clean_silence": true },
            "quality": { "auto_detect": false, "silence_rms": 0.02 },
            "network": { "proxy": "  http://127.0.0.1:7890  " },
            "webhooks": { "enabled": true, "urls": ["https://example.com/hook", "  "] },
        }));
        assert_eq!(cfg.audio.audio_source, "loopback");
        assert!(!cfg.recording.enabled);
        assert_eq!(cfg.recording.dir, "D:/rec");
        assert!(cfg.recording.clean_silence);
        assert!(!cfg.quality.auto_detect);
        assert_eq!(cfg.quality.silence_rms, 0.02);
        assert_eq!(cfg.network.proxy, "http://127.0.0.1:7890");
        assert_eq!(cfg.webhooks.urls, vec!["https://example.com/hook".to_string()]);
    }

    #[test]
    fn quality_null_restores_defaults() {
        let mut cfg = Config::default();
        cfg.quality.silence_rms = 0.42;
        apply_updates(&mut cfg, &serde_json::json!({ "quality": serde_json::Value::Null }));
        assert_eq!(cfg.quality.silence_rms, QualityConfig::default().silence_rms);
    }

    #[test]
    fn snapshot_round_trip_changes_nothing() {
        // 设置页最常见的一次操作：打开、什么都不改、点保存。
        // 快照原样写回后配置必须逐字节相同 —— 这是整个配置面的验收条件。
        let mut cfg = Config::default();
        cfg.llm.providers.insert(
            "deepseek".into(),
            LlmProviderConfig { base_url: Some("https://api.deepseek.com/v1".into()), model: "deepseek-chat".into(), api_key: "sk-1234567890abcdef".into() },
        );
        cfg.asr.aliyun_access_key_secret = "verySecretValue123".into();
        cfg.scene.mode = SceneMode::Meeting;
        cfg.recording.dir = "D:/rec".into();
        cfg.network.proxy = "http://127.0.0.1:7890".into();
        cfg.webhooks.urls = vec!["https://example.com/hook".into()];

        let before = toml::to_string(&cfg).unwrap();
        let snapshot = masked(&cfg);
        apply_updates(&mut cfg, &snapshot);
        assert_eq!(toml::to_string(&cfg).unwrap(), before);
    }
}
