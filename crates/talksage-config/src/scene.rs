//! 场景模式、场景参数与场景预设。

use super::*;

/// 场景模式：不同场景使用不同的参数组合（VAD 灵敏度/降噪/最短提交/引擎/插件/说话人）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneMode {
    /// 单人听写：低资源、灵敏 VAD、单流。
    Dictation,
    /// 一对一会话：按输入通道区分双方，两流使用相同语言。
    Conversation,
    /// 双语对话：双方通道使用不同语言，可选双向翻译。
    #[serde(alias = "translation")]   // 兼容旧配置文件
    Bilingual,
    /// 实时翻译：单一语言输入，自动翻译到目标语言输出。
    LiveTranslation,
    /// 多人会议：启用在线声纹聚类和段内换人检测。
    Meeting,
    /// 演讲/课堂：长段单流，开启术语与简报，不运行声纹模型。
    Lecture,
    /// 自定义：使用 `SceneConfig.custom` 全部参数。
    Custom,
}

impl Default for SceneMode {
    fn default() -> Self {
        Self::Conversation
    }
}

/// 解析开始监听时前端传来的场景名（snake_case，与配置文件一致）。
pub fn parse_scene_mode(name: &str) -> Result<SceneMode, String> {
    serde_json::from_value(serde_json::Value::String(name.trim().to_string()))
        .map_err(|_| format!("未知场景: {name}"))
}

/// 场景名，与配置文件和 `scene.lexicon_ids` 的键一致。
pub fn scene_mode_key(mode: SceneMode) -> &'static str {
    match mode {
        SceneMode::Dictation => "dictation",
        SceneMode::Conversation => "conversation",
        SceneMode::Bilingual => "bilingual",
        SceneMode::LiveTranslation => "live_translation",
        SceneMode::Meeting => "meeting",
        SceneMode::Lecture => "lecture",
        SceneMode::Custom => "custom",
    }
}

/// 角色归属策略。Channel 只使用输入通道，Voiceprint 才加载 WeSpeaker。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerMode {
    Off,
    Channel,
    Voiceprint,
}

impl Default for SpeakerMode {
    fn default() -> Self { Self::Channel }
}

/// 实时翻译策略。一对一单向翻译固定为“对方语言 → 我的语言”。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranslationMode {
    Off,
    ClientToUser,
    Bidirectional,
}

impl Default for TranslationMode {
    fn default() -> Self { Self::Off }
}

/// 场景参数集（一个场景的完整有效参数）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SceneParams {
    /// VAD 灵敏度预设。
    pub vad_preset: VadPreset,
    /// VAD 覆盖：检测阈值。
    pub vad_threshold: Option<f32>,
    /// VAD 覆盖：最小语音（ms）。
    pub vad_min_speech_ms: Option<u64>,
    /// VAD 覆盖：段结束静音（ms）。
    pub vad_min_silence_ms: Option<u64>,
    /// VAD 覆盖：最长语音（ms）。
    pub vad_max_speech_ms: Option<u64>,
    /// 降噪开关（噪声门 + 高通）。
    pub denoise_enabled: bool,
    /// 降噪噪声门阈值（RMS）。
    pub denoise_gate: f32,
    /// 最短提交时长（ms；0 = 不限制，噪音短段抑制）。
    pub min_segment_ms: u64,
    /// 段级 ASR 最长上下文（ms；0 = 不主动切分）。
    /// 该值只影响 Whisper/Qwen 等整段推理引擎，流式引擎忽略。
    pub asr_segment_ms: u64,
    /// 用户流引擎（默认 Qwen3-ASR；仍可显式选择旧流式或 Whisper）。
    pub user_engine: String,
    /// 是否启用客户流（双流；系统回环 + 英文引擎）。
    pub client_enabled: bool,
    /// 客户流引擎。
    pub client_engine: String,
    /// 本场景主语言（所有单语言场景两流均使用此语言）。
    /// 双语场景中为「我的语言」；实时翻译场景中为「输入语言」。
    #[serde(alias = "user_language")]
    pub language: String,
    /// 对方语言：双语场景为「对方讲的语言」；实时翻译场景为「翻译目标语言」。
    pub client_language: String,
    pub translation_mode: TranslationMode,
    /// 该场景允许启用的分析类插件 id。不在列表里的一律关闭。
    ///
    /// 用 allowlist 而非 denylist —— 新增插件不会因为某个场景忘了更新而意外开启。
    /// 只约束**分析类**插件（术语/翻译/简报这类「会议辅助功能」）；短段抑制、
    /// 跨流去重、质量评估是基础设施，不受此列表影响（见
    /// `talksage_plugins` 的 analysis descriptor）。
    pub plugin_allowlist: Vec<String>,
    /// 多人说话人区分（wespeaker 在线聚类）。主人声纹是可选增强：存在时把
    /// 匹配身份标为“我”，不存在时仍可区分“讲话者/客户 1/客户 2”。
    pub speaker_mode: SpeakerMode,
    /// 质量评估自动检测背景噪音（auto_detect）。
    pub noise_auto_detect: bool,
}

impl Default for SceneParams {
    fn default() -> Self {
        scene_params(SceneMode::Conversation)
    }
}

/// 分析类插件全开的 allowlist（双语 / 会议 / 自定义共用）。
///
/// 这里的 id 必须与 `talksage_plugins` 的 analysis descriptor 对齐 —— 配置层
/// 刻意不依赖插件层（依赖方向是「pipeline 实现、plugins 定义」），所以两处
/// 各存一份；一致性由 talksage-pipeline 的 `scene_allowlist` 测试锁住。
pub(crate) fn all_analysis_plugins() -> Vec<String> {
    ["term_explainer", "translator", "brief_retriever", "key_point_llm"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// 内置场景参数模板。
pub fn scene_params(mode: SceneMode) -> SceneParams {
    match mode {
        SceneMode::Dictation => SceneParams {
            vad_preset: VadPreset::Sensitive,
            vad_threshold: None,
            vad_min_speech_ms: None,
            vad_min_silence_ms: Some(600),
            vad_max_speech_ms: None,
            denoise_enabled: false,
            denoise_gate: 0.008,
            min_segment_ms: 0,
            asr_segment_ms: 5_000,
            user_engine: "qwen3-asr".into(),
            client_enabled: false,
            client_engine: "qwen3-asr".into(),
            language: "zh".into(),
            client_language: "en".into(),
            translation_mode: TranslationMode::Off,
            plugin_allowlist: ["key_point_llm"].iter().map(|s| s.to_string()).collect(),
            speaker_mode: SpeakerMode::Off,
            noise_auto_detect: true,
        },
        SceneMode::Conversation => SceneParams {
            vad_preset: VadPreset::Standard,
            vad_threshold: None,
            vad_min_speech_ms: None,
            vad_min_silence_ms: None,
            vad_max_speech_ms: None,
            denoise_enabled: false,
            denoise_gate: 0.008,
            min_segment_ms: 300,
            asr_segment_ms: 4_000,
            user_engine: "qwen3-asr".into(),
            client_enabled: true,
            client_engine: "qwen3-asr".into(),
            language: "zh".into(),
            client_language: "zh".into(),
            translation_mode: TranslationMode::Off,
            plugin_allowlist: ["term_explainer", "brief_retriever", "key_point_llm"].iter().map(|s| s.to_string()).collect(),
            speaker_mode: SpeakerMode::Channel,
            noise_auto_detect: true,
        },
        SceneMode::Bilingual => SceneParams {
            vad_preset: VadPreset::Standard,
            vad_threshold: None,
            vad_min_speech_ms: None,
            vad_min_silence_ms: None,
            vad_max_speech_ms: None,
            denoise_enabled: false,
            denoise_gate: 0.008,
            min_segment_ms: 300,
            asr_segment_ms: 4_000,
            user_engine: "qwen3-asr".into(),
            client_enabled: true,
            client_engine: "qwen3-asr".into(),
            language: "zh".into(),
            client_language: "en".into(),
            translation_mode: TranslationMode::Bidirectional,
            plugin_allowlist: all_analysis_plugins(),
            speaker_mode: SpeakerMode::Channel,
            noise_auto_detect: true,
        },
        SceneMode::LiveTranslation => SceneParams {
            vad_preset: VadPreset::Standard,
            vad_threshold: None,
            vad_min_speech_ms: None,
            vad_min_silence_ms: None,
            vad_max_speech_ms: None,
            denoise_enabled: false,
            denoise_gate: 0.008,
            min_segment_ms: 300,
            asr_segment_ms: 3_000,
            user_engine: "qwen3-asr".into(),
            client_enabled: false,
            client_engine: "qwen3-asr".into(),
            language: "zh".into(),
            client_language: "en".into(),
            translation_mode: TranslationMode::Bidirectional,
            plugin_allowlist: ["translator"].iter().map(|s| s.to_string()).collect(),
            speaker_mode: SpeakerMode::Off,
            noise_auto_detect: true,
        },
        SceneMode::Meeting => SceneParams {
            vad_preset: VadPreset::Standard,
            vad_threshold: None,
            vad_min_speech_ms: None,
            vad_min_silence_ms: None,
            vad_max_speech_ms: None,
            denoise_enabled: false,
            denoise_gate: 0.008,
            min_segment_ms: 0,
            asr_segment_ms: 6_000,
            user_engine: "qwen3-asr".into(),
            client_enabled: true,
            client_engine: "qwen3-asr".into(),
            language: "zh".into(),
            client_language: "zh".into(),
            translation_mode: TranslationMode::Off,
            plugin_allowlist: all_analysis_plugins(),
            speaker_mode: SpeakerMode::Voiceprint,
            noise_auto_detect: true,
        },
        SceneMode::Lecture => SceneParams {
            vad_preset: VadPreset::Strict,
            vad_threshold: None,
            vad_min_speech_ms: None,
            vad_min_silence_ms: Some(700),
            vad_max_speech_ms: Some(60_000),
            denoise_enabled: false,
            denoise_gate: 0.008,
            min_segment_ms: 300,
            asr_segment_ms: 6_000,
            user_engine: "qwen3-asr".into(),
            client_enabled: false,
            client_engine: "qwen3-asr".into(),
            language: "zh".into(),
            client_language: "en".into(),
            translation_mode: TranslationMode::Off,
            plugin_allowlist: ["term_explainer", "brief_retriever", "key_point_llm"].iter().map(|s| s.to_string()).collect(),
            speaker_mode: SpeakerMode::Off,
            noise_auto_detect: true,
        },
        SceneMode::Custom => SceneParams {
            vad_preset: VadPreset::Standard,
            vad_threshold: None,
            vad_min_speech_ms: None,
            vad_min_silence_ms: None,
            vad_max_speech_ms: None,
            denoise_enabled: false,
            denoise_gate: 0.008,
            min_segment_ms: 0,
            asr_segment_ms: 4_000,
            user_engine: "qwen3-asr".into(),
            client_enabled: true,
            client_engine: "qwen3-asr".into(),
            language: "zh".into(),
            client_language: "en".into(),
            translation_mode: TranslationMode::Off,
            plugin_allowlist: all_analysis_plugins(),
            speaker_mode: SpeakerMode::Channel,
            noise_auto_detect: true,
        },
    }
}

/// 场景配置：模式 + 自定义参数（非自定义模式忽略 custom）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SceneConfig {
    /// 当前场景模式。
    pub mode: SceneMode,
    /// 自定义模式的完整参数（其他模式忽略；初始为会议模板副本）。
    pub custom: SceneParams,
    /// 数据化场景模板库：内置 + 用户在 talksage.toml 自定义，套用后写入 custom。
    #[serde(default)]
    pub presets: Vec<ScenePreset>,
    /// 当前 custom 由哪个模板套用而来（仅展示用；改了模式即清除）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_preset: Option<String>,
    /// 每个场景要加载的词库 id。键是场景名。没有条目表示该场景不加载词库。
    #[serde(default)]
    pub lexicon_ids: std::collections::BTreeMap<String, String>,
}

impl Default for SceneConfig {
    fn default() -> Self {
        Self {
            mode: SceneMode::Conversation,
            custom: scene_params(SceneMode::Custom),
            presets: default_scene_presets(),
            active_preset: None,
            lexicon_ids: Default::default(),
        }
    }
}

impl SceneConfig {
    /// 当前生效参数：自定义模式用 custom，否则用内置模板。
    pub fn effective(&self) -> SceneParams {
        match self.mode {
            SceneMode::Custom => self.custom.clone(),
            m => scene_params(m),
        }
    }

    /// 当前模式的名称（中文，前端展示）。
    pub fn mode_label(&self) -> &'static str {
        match self.mode {
            SceneMode::Dictation => "单人听写",
            SceneMode::Conversation => "一对一会话",
            SceneMode::Bilingual => "双语对话",
            SceneMode::LiveTranslation => "实时翻译",
            SceneMode::Meeting => "多人会议",
            SceneMode::Lecture => "演讲/课堂",
            SceneMode::Custom => "自定义",
        }
    }

    /// 自定义模式当前由哪个数据化模板套用而来（用于 UI 高亮；非自定义返回 None）。
    pub fn active_preset_label(&self) -> Option<&str> {
        if self.mode != SceneMode::Custom {
            return None;
        }
        let id = self.active_preset.as_deref()?;
        self.presets.iter().find(|p| p.id == id).map(|p| p.label.as_str())
    }
}

/// 数据化场景预设：一类「开箱即用」场景的定义。
///
/// 关键设计：**预设是数据，不是代码**。内置三个示例（面试复盘/客服质检/客户陪访），
/// 用户也可在 `talksage.toml` 的 `[scene] presets` 里追加自己的模板（基底 +
/// 覆盖参数），新增场景不再需要改 Rust。套用动作 = 以 `base` 模板为基底、
/// 叠加 `overrides` 解析出完整 SceneParams 写入 `scene.custom` 并把模式切到
/// `Custom`（之后可继续微调，微调不影响模板本身）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScenePreset {
    /// 唯一 id（套用/去重键）。
    pub id: String,
    /// 展示名（如「面试复盘」）。
    pub label: String,
    /// 一句话用途说明（UI tooltip / 描述）。
    #[serde(default)]
    pub description: String,
    /// 基底模板（必须是内置非 Custom 模式）。
    pub base: SceneMode,
    /// 覆盖参数（键名与 [`SceneParams`] 一致，见 [`apply_scene_params`]）。
    #[serde(default)]
    pub overrides: serde_json::Map<String, serde_json::Value>,
    /// 该预设建议的默认纪要模板 id（见 talksage-notes；套用时写入默认纪要模板）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_template: Option<String>,
}

impl Default for ScenePreset {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            description: String::new(),
            base: SceneMode::Conversation,
            overrides: serde_json::Map::new(),
            notes_template: None,
        }
    }
}

impl ScenePreset {
    /// 解析出该预设的完整有效参数：基底模板 + 覆盖。
    pub fn resolve(&self) -> SceneParams {
        let base = if self.base == SceneMode::Custom {
            // 不允许以 Custom 为基底（会退化成它自己的 custom，产生循环）
            SceneMode::Meeting
        } else {
            self.base
        };
        let mut params = scene_params(base);
        if !self.overrides.is_empty() {
            apply_scene_params(&mut params, &serde_json::Value::Object(self.overrides.clone()));
        }
        params
    }
}

/// 内置数据化场景模板（示例三件套：面试复盘 / 客服质检 / 客户陪访）。
pub fn default_scene_presets() -> Vec<ScenePreset> {
    let preset = |id: &str,
                  label: &str,
                  description: &str,
                  base: SceneMode,
                  overrides: serde_json::Map<String, serde_json::Value>,
                  notes_template: Option<&str>| ScenePreset {
        id: id.to_string(),
        label: label.to_string(),
        description: description.to_string(),
        base,
        overrides,
        notes_template: notes_template.map(str::to_string),
    };
    vec![
        preset(
            "interview_debrief",
            "面试复盘",
            "多人会议基底的录音复盘：声纹区分候选人/面试官，术语与要点全开（主用于面试录音回听与复盘）",
            SceneMode::Meeting,
            serde_json::json!({ "asr_segment_ms": 8000 }).as_object().unwrap().clone(),
            Some("standard_meeting"),
        ),
        preset(
            "quality_assurance",
            "客服质检",
            "一对一通话基线，短段及时提交、打开角色区分，便于逐段质检与话术复盘",
            SceneMode::Conversation,
            serde_json::json!({ "min_segment_ms": 0, "noise_auto_detect": false }).as_object().unwrap().clone(),
            Some("daily_standup"),
        ),
        preset(
            "sales_visit",
            "客户陪访",
            "一对一会话基线：我方+客户双流，术语/要点/简报全开，适合销售陪访录音复盘",
            SceneMode::Conversation,
            serde_json::json!({ "asr_segment_ms": 5000 }).as_object().unwrap().clone(),
            Some("negotiation"),
        ),
    ]
}

impl SceneParams {
    /// 转成 VadConfig（场景的 VAD 参数）。
    pub fn to_vad_config(&self) -> VadConfig {
        VadConfig {
            preset: self.vad_preset,
            threshold: self.vad_threshold,
            min_speech_ms: self.vad_min_speech_ms,
            min_silence_ms: self.vad_min_silence_ms,
            max_speech_ms: self.vad_max_speech_ms,
        }
    }

    /// 转成 DenoiseConfig。
    pub fn to_denoise_config(&self) -> DenoiseConfig {
        DenoiseConfig {
            enabled: self.denoise_enabled,
            gate_threshold: self.denoise_gate,
            highpass: true,
            highpass_cutoff_hz: 100.0,
        }
    }
}

/// 把前端提交的场景自定义参数（JSON 对象）应用到 SceneParams（逐字段，未提交字段保留）。
pub fn apply_scene_params(p: &mut SceneParams, u: &serde_json::Value) {
    if let Some(v) = u.get("vad_preset").and_then(|v| v.as_str()) {
        p.vad_preset = match v {
            "sensitive" => VadPreset::Sensitive,
            "strict" => VadPreset::Strict,
            _ => VadPreset::Standard,
        };
    }
    if let Some(v) = u.get("vad_threshold") {
        p.vad_threshold = v.as_f64().map(|f| f as f32);
    }
    if let Some(v) = u.get("vad_min_speech_ms") {
        p.vad_min_speech_ms = v.as_u64();
    }
    if let Some(v) = u.get("vad_min_silence_ms") {
        p.vad_min_silence_ms = v.as_u64();
    }
    if let Some(v) = u.get("vad_max_speech_ms") {
        p.vad_max_speech_ms = v.as_u64();
    }
    if let Some(v) = u.get("denoise_enabled").and_then(|v| v.as_bool()) {
        p.denoise_enabled = v;
    }
    if let Some(v) = u.get("denoise_gate").and_then(|v| v.as_f64()) {
        p.denoise_gate = v as f32;
    }
    if let Some(v) = u.get("min_segment_ms") {
        p.min_segment_ms = v.as_u64().unwrap_or(0);
    }
    if let Some(v) = u.get("asr_segment_ms") {
        p.asr_segment_ms = v.as_u64().unwrap_or(0).min(60_000);
    }
    if let Some(v) = u.get("user_engine").and_then(|v| v.as_str()) {
        p.user_engine = v.to_string();
    }
    if let Some(v) = u.get("client_enabled").and_then(|v| v.as_bool()) {
        p.client_enabled = v;
    }
    if let Some(v) = u.get("client_engine").and_then(|v| v.as_str()) {
        p.client_engine = v.to_string();
    }
    // allowlist 整体替换而非逐项增删：前端提交的就是「这个场景允许哪些插件」的
    // 完整答案，半个列表没有意义。非字符串项直接丢弃。
    if let Some(v) = u.get("plugin_allowlist").and_then(|v| v.as_array()) {
        p.plugin_allowlist = v
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .collect();
    }
    if let Some(v) = u.get("language").or_else(|| u.get("user_language")).and_then(|v| v.as_str()) {
        p.language = v.to_string();
    }
    if let Some(v) = u.get("client_language").and_then(|v| v.as_str()) {
        p.client_language = v.to_string();
    }
    if let Some(v) = u.get("translation_mode").and_then(|v| v.as_str()) {
        p.translation_mode = match v {
            "client_to_user" => TranslationMode::ClientToUser,
            "bidirectional" => TranslationMode::Bidirectional,
            _ => TranslationMode::Off,
        };
    }
    if let Some(v) = u.get("speaker_mode").and_then(|v| v.as_str()) {
        p.speaker_mode = match v {
            "off" => SpeakerMode::Off,
            "voiceprint" => SpeakerMode::Voiceprint,
            _ => SpeakerMode::Channel,
        };
    }
    if let Some(v) = u.get("noise_auto_detect").and_then(|v| v.as_bool()) {
        p.noise_auto_detect = v;
    }
}
