//! 把设置页提交的更新合并进配置。

use super::*;

/// 把设置页提交的更新应用到配置：逐字段合并，未提交的键保持不变。
///
/// 提交的形状见 `web/src/sections/SettingsSection.tsx` 的 `buildSnapshot()`
/// —— 那里发什么，这里就得收什么，少收一段就是一次静默覆盖。
pub fn apply_updates(c: &mut Config, updates: &serde_json::Value) {
    if let Some(llm) = updates.get("llm") {
        if let Some(default) = llm.get("default").and_then(|v| v.as_str()) {
            c.llm.default = default.to_string();
        }
        if let Some(providers) = llm.get("providers").and_then(|v| v.as_object()) {
            for (name, p) in providers {
                let entry = c.llm.providers.entry(name.clone()).or_default();
                if let Some(k) = p.get("api_key").and_then(|v| v.as_str()) {
                    apply_secret(&mut entry.api_key, k);
                }
                if let Some(m) = p.get("model").and_then(|v| v.as_str()) {
                    entry.model = m.to_string();
                }
                if let Some(b) = p.get("base_url").and_then(|v| v.as_str()) {
                    entry.base_url = Some(b.to_string());
                }
            }
        }
    }
    if let Some(plugins) = updates.get("plugins") {
        // 通用表：逐插件逐键合并，宿主不认识具体插件的配置结构。
        c.plugins.apply_updates(plugins);
    }
    if let Some(kb) = updates.get("knowledge_base") {
        let mut patch = serde_json::Map::new();
        if let Some(e) = kb.get("enabled").and_then(|v| v.as_bool()) {
            c.knowledge_base.enabled = e;
            patch.insert("enabled".into(), serde_json::Value::Bool(e));
        }
        if let Some(f) = kb.get("folder").and_then(|v| v.as_str()) {
            c.knowledge_base.folder = f.to_string();
            patch.insert("folder".into(), serde_json::Value::String(f.to_string()));
        }
        if !patch.is_empty() {
            // 空默认不要凭空写出 [plugins.knowledge_obsidian]，否则「打开设置再保存」
            // 会改写用户 toml。已经有源插件表、或用户真的开了库/填了路径时才写入。
            let write_plugin = c.knowledge_base.enabled
                || !c.knowledge_base.folder.trim().is_empty()
                || c.plugins.has_plugin("knowledge_obsidian");
            if write_plugin {
                c.plugins.merge_entry("knowledge_obsidian", &serde_json::Value::Object(patch));
            }
        }
    }
    if let Some(asr) = updates.get("asr") {
        if let Some(e) = asr.get("engine_en").or_else(|| asr.get("client_engine")).and_then(|v| v.as_str()) {
            c.asr.engine_en = e.to_string();
        }
        if let Some(e) = asr.get("engine_zh").or_else(|| asr.get("user_engine")).and_then(|v| v.as_str()) {
            c.asr.engine_zh = e.to_string();
        }
        if let Some(b) = asr.get("backend").and_then(|v| v.as_str()) {
            c.asr.backend = b.to_string();
        }
        if let Some(v) = asr.get("punct_enabled").and_then(|v| v.as_bool()) {
            c.asr.punct_enabled = v;
        }
        if let Some(v) = asr.get("asr_mode").and_then(|v| v.as_str()) {
            c.asr.asr_mode = v.to_string();
        }
        if let Some(v) = asr.get("language_mode").and_then(|v| v.as_str()) {
            c.asr.language_mode = v.to_string();
        }
        if let Some(v) = asr.get("aliyun_access_key_id").and_then(|v| v.as_str()) {
            c.asr.aliyun_access_key_id = v.trim().to_string();
        }
        if let Some(v) = asr.get("aliyun_access_key_secret").and_then(|v| v.as_str()) {
            apply_secret(&mut c.asr.aliyun_access_key_secret, v);
        }
        if let Some(v) = asr.get("aliyun_app_key").and_then(|v| v.as_str()) {
            c.asr.aliyun_app_key = v.trim().to_string();
        }
        if let Some(t) = asr.get("terminology") {
            if let Some(v) = t.get("enabled").and_then(|v| v.as_bool()) { c.asr.terminology.enabled = v; }
            if let Some(v) = t.get("hotword_score").and_then(|v| v.as_f64()) { c.asr.terminology.hotword_score = (v as f32).clamp(0.0, 10.0); }
            if let Some(v) = t.get("terms").and_then(|v| v.as_array()) {
                c.asr.terminology.terms = v.iter().filter_map(|x| x.as_str()).map(str::to_string).collect();
            }
            if let Some(v) = t.get("corrections").and_then(|v| v.as_object()) {
                c.asr.terminology.corrections = v.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect();
            }
        }
    }
    if let Some(lexicons) = updates.get("lexicons").and_then(|v| v.as_object()) {
        for (id, pack) in lexicons {
            let id = id.trim();
            if id.is_empty() {
                continue;
            }
            if pack.is_null() {
                c.lexicons.remove(id);
                continue;
            }
            match serde_json::from_value::<LexiconPack>(pack.clone()) {
                Ok(parsed) => {
                    c.lexicons.insert(id.to_string(), parsed);
                }
                Err(error) => log::warn!("忽略无法解析的词库 {id}: {error}"),
            }
        }
    }
    if let Some(audio) = updates.get("audio") {
        // 采集来源：麦克风 / 系统音频回环。SideNav 的就地切换也走这里
        // （App.tsx 直接 saveConfig({audio:{audio_source}})），两条路同一个键。
        if let Some(v) = audio.get("audio_source").and_then(|v| v.as_str()) {
            c.audio.audio_source = if v == "loopback" { "loopback".to_string() } else { "mic".to_string() };
        }
        if let Some(v) = audio.get("input_gain_db").and_then(|v| v.as_f64()) {
            c.audio.input_gain_db = (v as f32).clamp(0.0, 24.0);
        }
        if let Some(v) = audio.get("auto_gain").and_then(|v| v.as_bool()) {
            c.audio.auto_gain = v;
        }
        if let Some(vad) = audio.get("vad") {
            if let Some(p) = vad.get("preset").and_then(|v| v.as_str()) {
                c.audio.vad.preset = match p {
                    "sensitive" => VadPreset::Sensitive,
                    "strict" => VadPreset::Strict,
                    _ => VadPreset::Standard,
                };
            }
            if let Some(t) = vad.get("threshold").and_then(|v| v.as_f64()) {
                c.audio.vad.threshold = Some(t as f32);
            }
        }
        if let Some(d) = audio.get("denoise") {
            if let Some(e) = d.get("enabled").and_then(|v| v.as_bool()) {
                c.audio.denoise.enabled = e;
            }
            if let Some(g) = d.get("gate_threshold").and_then(|v| v.as_f64()) {
                c.audio.denoise.gate_threshold = g as f32;
            }
            if let Some(h) = d.get("highpass").and_then(|v| v.as_bool()) {
                c.audio.denoise.highpass = h;
            }
        }
        if let Some(e) = audio.get("endpoint") {
            if let Some(v) = e.get("enabled").and_then(|v| v.as_bool()) { c.audio.endpoint.enabled = v; }
            if let Some(v) = e.get("stable_ms").and_then(|v| v.as_u64()) { c.audio.endpoint.stable_ms = v.max(100); }
            if let Some(v) = e.get("quiet_ms").and_then(|v| v.as_u64()) { c.audio.endpoint.quiet_ms = v.max(100); }
            if let Some(v) = e.get("force_quiet_ms").and_then(|v| v.as_u64()) { c.audio.endpoint.force_quiet_ms = v.max(200); }
            if let Some(v) = e.get("quiet_rms").and_then(|v| v.as_f64()) { c.audio.endpoint.quiet_rms = (v as f32).clamp(0.0, 0.5); }
            if let Some(v) = e.get("min_segment_ms").and_then(|v| v.as_u64()) { c.audio.endpoint.min_segment_ms = v; }
        }
        // 最短提交时长（ms）：0/null = 不限制
        if let Some(m) = audio.get("min_segment_ms") {
            if let Some(v) = m.as_u64() {
                c.audio.min_segment_ms = if v == 0 { None } else { Some(v) };
            } else if m.is_null() {
                c.audio.min_segment_ms = None;
            }
        }
    }
    if let Some(rec) = updates.get("recording") {
        if let Some(e) = rec.get("enabled").and_then(|v| v.as_bool()) {
            c.recording.enabled = e;
        }
        if let Some(d) = rec.get("dir").and_then(|v| v.as_str()) {
            c.recording.dir = d.to_string();
        }
        if let Some(cs) = rec.get("clean_silence").and_then(|v| v.as_bool()) {
            c.recording.clean_silence = cs;
        }
    }
    // quality：null → 恢复默认；否则按字段更新
    match updates.get("quality") {
        Some(serde_json::Value::Null) => {
            c.quality = QualityConfig::default();
        }
        Some(q) => {
            if let Some(a) = q.get("auto_detect").and_then(|v| v.as_bool()) {
                c.quality.auto_detect = a;
            }
            if let Some(t) = q.get("text_noise_threshold").and_then(|v| v.as_f64()) {
                c.quality.text_noise_threshold = t as f32;
            }
            if let Some(v) = q.get("min_speech_ratio").and_then(|v| v.as_f64()) {
                c.quality.min_speech_ratio = v as f32;
            }
            if let Some(v) = q.get("max_speech_ratio").and_then(|v| v.as_f64()) {
                c.quality.max_speech_ratio = v as f32;
            }
            if let Some(v) = q.get("silence_rms").and_then(|v| v.as_f64()) {
                c.quality.silence_rms = v as f32;
            }
            if let Some(v) = q.get("high_rms").and_then(|v| v.as_f64()) {
                c.quality.high_rms = v as f32;
            }
        }
        None => {}
    }
    // 会议结束 Webhook（借鉴 Call.md workflow-webhook）
    if let Some(w) = updates.get("webhooks") {
        if let Some(e) = w.get("enabled").and_then(|v| v.as_bool()) {
            c.webhooks.enabled = e;
        }
        if let Some(urls) = w.get("urls").and_then(|v| v.as_array()) {
            c.webhooks.urls = urls
                .iter()
                .filter_map(|u| u.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    if let Some(net) = updates.get("network") {
        if let Some(p) = net.get("proxy").and_then(|v| v.as_str()) {
            c.network.proxy = p.trim().to_string();
        }
    }
    // 场景模式
    if let Some(scene) = updates.get("scene") {
        if let Some(m) = scene.get("mode").and_then(|v| v.as_str()) {
            c.scene.mode = match m {
                "dictation" => SceneMode::Dictation,
                "conversation" => SceneMode::Conversation,
                "translation" | "bilingual" => SceneMode::Bilingual,
                "live_translation" => SceneMode::LiveTranslation,
                "meeting" => SceneMode::Meeting,
                "lecture" => SceneMode::Lecture,
                "custom" => SceneMode::Custom,
                _ => SceneMode::Conversation,
            };
            // 切回非自定义模式 = 离开模板套用状态
            if c.scene.mode != SceneMode::Custom {
                c.scene.active_preset = None;
            }
        }
        if let Some(cu) = scene.get("custom") {
            apply_scene_params(&mut c.scene.custom, cu);
        }
        // 数据化场景模板：一键套用 = 解析出完整 SceneParams 写入 custom 并切到
        // Custom。未知 id 静默忽略（UI 只发模板列表里存在的 id）。
        if let Some(map) = scene.get("lexicon_ids").and_then(|v| v.as_object()) {
            let mut next = std::collections::BTreeMap::new();
            for (mode, id) in map {
                let Some(id) = id.as_str().map(str::trim).filter(|id| !id.is_empty()) else {
                    continue;
                };
                if parse_scene_mode(mode).is_err() {
                    log::warn!("忽略未知场景的词库绑定: {mode}");
                    continue;
                }
                next.insert(mode.clone(), id.to_string());
            }
            c.scene.lexicon_ids = next;
        }
        if let Some(pid) = scene.get("apply_preset").and_then(|v| v.as_str()) {
            if let Some(preset) = c.scene.presets.iter().find(|p| p.id == pid) {
                c.scene.mode = SceneMode::Custom;
                c.scene.custom = preset.resolve();
                c.scene.active_preset = Some(preset.id.clone());
                // 预设携带默认纪要模板时，联动全局默认模板（plugins.notes.template）。
                if let Some(notes_template) = preset.notes_template.as_deref() {
                    if !notes_template.trim().is_empty() {
                        c.plugins.notes.template = notes_template.trim().to_string();
                    }
                }
            }
        }
    }
    sync_knowledge_source(c);
}

/// 旧 `[knowledge_base]` 迁入源插件；投影始终以 `plugins.knowledge_obsidian` 为准。
pub fn sync_knowledge_source(c: &mut Config) {
    const ID: &str = "knowledge_obsidian";
    let plugin_folder = c.plugins.get_str(ID, "folder", "");
    if plugin_folder.is_empty() && !c.knowledge_base.folder.is_empty() {
        c.plugins.merge_entry(
            ID,
            &serde_json::json!({
                "enabled": c.knowledge_base.enabled,
                "folder": c.knowledge_base.folder,
            }),
        );
    }
    if c.plugins.has_plugin(ID) {
        c.knowledge_base.enabled = c.plugins.get_bool(ID, "enabled", false);
        c.knowledge_base.folder = c.plugins.get_str(ID, "folder", "");
    }
}
