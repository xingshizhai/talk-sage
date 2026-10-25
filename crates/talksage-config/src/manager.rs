//! `ConfigManager`：分层加载（默认 → 用户文件 → 环境变量）、运行时更新与持久化。

use super::*;

/// 配置管理器：负责分层加载、运行时更新与持久化。
///
/// 目录分离：`data_dir`（数据：会话库/录音/导出/声纹）与 `config_file`
/// （配置：`talksage.toml`）彼此独立，见 [`default_config_file`]。
pub struct ConfigManager {
    data_dir: PathBuf,
    config_file: PathBuf,
    config: std::sync::RwLock<Config>,
}

impl ConfigManager {
    /// 从默认配置 + 用户文件加载。
    ///
    /// `file` 为 None 时使用 [`default_config_file`]（`TALKSAGE_CONFIG_DIR`
    /// 优先，否则 `<data_dir>/talksage.toml`；不存在则仅默认值）。
    pub fn load(data_dir: Option<PathBuf>, file: Option<&Path>) -> Result<Self, ConfigError> {
        let data_dir = data_dir.unwrap_or_else(default_data_dir);
        let mut config = Config::default();
        let config_file = file
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| default_config_file(&data_dir));
        let path = &config_file;
        if path.exists() {
            let raw = std::fs::read_to_string(path)?;
            let user: Config = toml::from_str(&raw)?;
            config = merge_config(config, user);
            // 双通道：log 进日志文件（server/cli 在 load 前已初始化日志）；
            // eprintln 兜底（tauri 先 load 配置才知道日志目录，此前的 log 会丢）。
            log::info!("配置文件: {}", path.display());
            eprintln!("[talksage] 配置文件: {}", path.display());
        } else {
            log::warn!(
                "未找到配置文件: {}；使用内置默认值运行（LLM 功能不可用）。\
                 提示: 复制 config/talksage.example.toml 到该路径并填写 API Key 等配置，\
                 或设置环境变量 TALKSAGE_CONFIG_DIR / TALKSAGE_DATA_DIR 指向配置目录。",
                path.display()
            );
            eprintln!(
                "[talksage] 未找到配置文件: {}\n\
                 提示: 复制 config/talksage.example.toml 到该路径并填写 API Key 等配置，\
                 或设置环境变量 TALKSAGE_CONFIG_DIR / TALKSAGE_DATA_DIR 指向配置目录。\
                 当前使用内置默认值运行（LLM 功能不可用）。",
                path.display()
            );
        }
        apply_env_overrides(&mut config);
        Ok(Self {
            data_dir,
            config_file,
            config: std::sync::RwLock::new(config),
        })
    }

    /// 直接以自定义目录构建（测试用；配置与数据同目录，自包含，不读环境变量）。
    pub fn from_config(config: Config, data_dir: PathBuf) -> Self {
        let config_file = data_dir.join("talksage.toml");
        Self {
            data_dir,
            config_file,
            config: std::sync::RwLock::new(config),
        }
    }

    /// 完整配置快照（克隆，线程安全）。
    pub fn snapshot(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    /// 数据目录（会话库、录音、导出、声纹、窗口状态所在）。
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 配置文件路径（`talksage.toml`；可能与数据目录不同）。
    pub fn config_file(&self) -> &Path {
        &self.config_file
    }

    /// 配置文件所在目录。
    pub fn config_dir(&self) -> &Path {
        self.config_file.parent().unwrap_or(&self.data_dir)
    }

    /// 运行时更新配置（回调内修改），并立即持久化到配置文件（`talksage.toml`）。
    pub fn update<R>(&self, f: impl FnOnce(&mut Config) -> R) -> Result<R, ConfigError> {
        let mut config = self.config.write().unwrap();
        let result = f(&mut config);
        let raw = toml::to_string(&*config)?;
        if let Some(parent) = self.config_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&self.config_file, raw)?;
        Ok(result)
    }
}

/// 用户配置字段覆盖默认配置（非 None/非默认值时生效）。
pub(crate) fn merge_config(default: Config, user: Config) -> Config {
    let mut config = Config {
        asr: AsrConfig {
            engine_zh: take_or(user.asr.engine_zh, default.asr.engine_zh),
            engine_en: take_or(user.asr.engine_en, default.asr.engine_en),
            backend: take_or(user.asr.backend, default.asr.backend),
            terminology: user.asr.terminology,
            punct_enabled: user.asr.punct_enabled,
            aliyun_access_key_id: user.asr.aliyun_access_key_id,
            aliyun_access_key_secret: user.asr.aliyun_access_key_secret,
            aliyun_app_key: user.asr.aliyun_app_key,
            asr_mode: user.asr.asr_mode,
            language_mode: user.asr.language_mode,
        },
        audio: AudioConfig {
            mic_device: user.audio.mic_device.or(default.audio.mic_device),
            loopback_device: user.audio.loopback_device.or(default.audio.loopback_device),
            audio_source: take_or(user.audio.audio_source, default.audio.audio_source),
            input_gain_db: user.audio.input_gain_db.clamp(0.0, 24.0),
            auto_gain: user.audio.auto_gain,
            ducking: DuckingConfig {
                enabled: user.audio.ducking.enabled,
                threshold: user.audio.ducking.threshold,
                factor: user.audio.ducking.factor,
            },
            vad: VadConfig {
                preset: user.audio.vad.preset,
                threshold: user.audio.vad.threshold.or(default.audio.vad.threshold),
                min_speech_ms: user.audio.vad.min_speech_ms.or(default.audio.vad.min_speech_ms),
                min_silence_ms: user.audio.vad.min_silence_ms.or(default.audio.vad.min_silence_ms),
                max_speech_ms: user.audio.vad.max_speech_ms.or(default.audio.vad.max_speech_ms),
            },
            denoise: DenoiseConfig {
                enabled: user.audio.denoise.enabled,
                gate_threshold: user.audio.denoise.gate_threshold,
                highpass: user.audio.denoise.highpass,
                highpass_cutoff_hz: user.audio.denoise.highpass_cutoff_hz,
            },
            endpoint: user.audio.endpoint,
            min_segment_ms: user.audio.min_segment_ms.or(default.audio.min_segment_ms),
        },
        llm: LlmConfig {
            default: take_or(user.llm.default, default.llm.default),
            providers: {
                let mut merged = default.llm.providers;
                for (k, v) in user.llm.providers {
                    merged.insert(k, v);
                }
                merged
            },
        },
        // 通用表：用户写了什么就是什么，宿主不认识键也不该替插件填默认值
        // —— 默认值归 plugin.default_config()，合并在 build_registry 里发生。
        plugins: user.plugins,
        recording: RecordingConfig {
            enabled: user.recording.enabled,
            dir: take_or(user.recording.dir, default.recording.dir),
            clean_silence: user.recording.clean_silence,
        },
        quality: QualityConfig {
            auto_detect: user.quality.auto_detect,
            text_noise_threshold: user.quality.text_noise_threshold,
            min_speech_ratio: user.quality.min_speech_ratio,
            max_speech_ratio: user.quality.max_speech_ratio,
            silence_rms: user.quality.silence_rms,
            high_rms: user.quality.high_rms,
        },
        privacy: user.privacy,
        server: user.server,
        knowledge_base: user.knowledge_base,
        webhooks: WebhooksConfig {
            enabled: user.webhooks.enabled,
            urls: user.webhooks.urls,
        },
        network: user.network,
        scene: SceneConfig {
            mode: user.scene.mode,
            // 自定义参数跟随用户文件（未写时用默认模板）
            custom: SceneParams {
                vad_preset: user.scene.custom.vad_preset,
                vad_threshold: user.scene.custom.vad_threshold.or(default.scene.custom.vad_threshold),
                vad_min_speech_ms: user.scene.custom.vad_min_speech_ms.or(default.scene.custom.vad_min_speech_ms),
                vad_min_silence_ms: user.scene.custom.vad_min_silence_ms.or(default.scene.custom.vad_min_silence_ms),
                vad_max_speech_ms: user.scene.custom.vad_max_speech_ms.or(default.scene.custom.vad_max_speech_ms),
                denoise_enabled: user.scene.custom.denoise_enabled,
                denoise_gate: user.scene.custom.denoise_gate,
                min_segment_ms: user.scene.custom.min_segment_ms,
                asr_segment_ms: user.scene.custom.asr_segment_ms.min(60_000),
                user_engine: user.scene.custom.user_engine,
                client_enabled: user.scene.custom.client_enabled,
                client_engine: user.scene.custom.client_engine,
                language: user.scene.custom.language,
                client_language: user.scene.custom.client_language,
                translation_mode: user.scene.custom.translation_mode,
                plugin_allowlist: user.scene.custom.plugin_allowlist,
                speaker_mode: user.scene.custom.speaker_mode,
                noise_auto_detect: user.scene.custom.noise_auto_detect,
            },
            // 模板库：用户写了就用用户的（含自定义模板），否则回退内置模板
            presets: if user.scene.presets.is_empty() {
                default.scene.presets
            } else {
                user.scene.presets
            },
            active_preset: user.scene.active_preset,
            lexicon_ids: user.scene.lexicon_ids,
        },
        lexicons: user.lexicons,
    };
    sync_knowledge_source(&mut config);
    config
}

pub(crate) fn default_asr_mode() -> String { "auto".into() }

pub(crate) fn take_or(user: String, default: String) -> String {
    if user.trim().is_empty() {
        default
    } else {
        user
    }
}

/// 环境变量覆盖：`TALKSAGE_<KEY>`，支持 asr.backend / server.port / server.host / llm.default 等。
pub(crate) fn apply_env_overrides(cfg: &mut Config) {
    if let Ok(v) = env::var("TALKSAGE_ASR_BACKEND") {
        if !v.trim().is_empty() {
            cfg.asr.backend = v.trim().to_string();
        }
    }
    if let Ok(v) = env::var("TALKSAGE_SERVER_HOST") {
        if !v.trim().is_empty() {
            cfg.server.host = v.trim().to_string();
        }
    }
    if let Ok(v) = env::var("TALKSAGE_SERVER_PORT") {
        if let Ok(p) = v.trim().parse() {
            cfg.server.port = p;
        }
    }
    if let Ok(v) = env::var("TALKSAGE_SERVER_TOKEN") {
        cfg.server.token = v;
    }
    if let Ok(v) = env::var("TALKSAGE_SERVER_ENABLED") {
        if let Ok(b) = v.trim().parse() {
            cfg.server.enabled = b;
        }
    }
    if let Ok(v) = env::var("TALKSAGE_LLM_DEFAULT") {
        if !v.trim().is_empty() {
            cfg.llm.default = v.trim().to_string();
        }
    }
    // 敏感字段：模板建议用环境变量覆盖（不写入 talksage.toml）
    if let Ok(v) = env::var("TALKSAGE_LLM_API_KEY") {
        if !v.trim().is_empty() {
            if let Some(p) = cfg.llm.providers.get_mut(&cfg.llm.default) {
                p.api_key = v.trim().to_string();
            }
        }
    }
    if let Ok(v) = env::var("ALIYUN_ACCESS_ID") {
        if !v.trim().is_empty() {
            cfg.asr.aliyun_access_key_id = v.trim().to_string();
        }
    }
    if let Ok(v) = env::var("ALIYUN_ACCESS_SECRET") {
        if !v.trim().is_empty() {
            cfg.asr.aliyun_access_key_secret = v.trim().to_string();
        }
    }
    if let Ok(v) = env::var("ALIYUN_APP_ID") {
        if !v.trim().is_empty() {
            cfg.asr.aliyun_app_key = v.trim().to_string();
        }
    }
}

// ── 设置页配置面：读快照 / 写更新（桌面端与 headless 共用）──────────────
//
// 这两件事以前在 `talksage-server` 与 `web/src-tauri` 里各抄了一份。抄本会
// drift，而 drift 的代价用户看不见：headless 少返回一段配置 → 设置页把默认值
// 当成真值显示 → 保存时原样写回去 → 静默覆盖用户配置（scene / recording /
// quality / network 都这么丢过）。放在这里，两个宿主只能调同一份实现。
