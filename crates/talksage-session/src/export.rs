//! 会话导出：Markdown 与纯文本转写。

use super::*;

/// 场景模式中文名（导出/展示用；与前端标签一致）。
pub(crate) fn scene_label(mode: &str) -> &'static str {
    match mode {
        "dictation" => "单人听写",
        "conversation" => "一对一会话",
        "translation" => "双语对话",
        "meeting" => "多人会议",
        "lecture" => "演讲/课堂",
        "custom" => "自定义",
        _ => "未知",
    }
}

/// 会话详情导出为 Markdown 单文件（转写 + 纪要 + 指标 + 质量；借鉴 Call.md markdown-export）。
pub fn export_markdown(detail: &SessionDetail) -> String {
    let mut md = String::new();
    // 有会话名就用会话名当标题，#id 与时间退到引用行——导出的文件才认得出是哪场会
    match detail.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        Some(title) => md.push_str(&format!(
            "# {}\n\n> 会议记录 #{}（{}）\n\n",
            title,
            detail.id,
            fmt_unix(detail.started_at)
        )),
        None => md.push_str(&format!(
            "# 会议记录 #{}（{}）\n\n",
            detail.id,
            fmt_unix(detail.started_at)
        )),
    }

    // 概览与指标
    let metrics = talksage_core::compute_conversation_metrics(&detail.segments);
    md.push_str("## 概览\n\n");
    if let Some(meta) = &detail.meta {
        md.push_str(&format!(
            "- 时长 {}s · 语音占比 {:.0}% · 质量 **{}**{}\n",
            meta.duration_ms / 1000,
            meta.speech_ratio * 100.0,
            meta.quality_label(),
            if meta.skipped_analysis { "（跳过下游分析）" } else { "" },
        ));
        // 运行环境：模型/场景/参数快照（对比不同 ASR 配置时用）
        if let Some(ri) = &meta.runtime_info {
            md.push_str(&format!(
                "- 场景 {} · 引擎 {}（{}）· 应用 v{}\n",
                scene_label(&ri.scene_mode),
                ri.user_engine,
                if ri.client_enabled { "双流" } else { "单流" },
                ri.app_version,
            ));
            md.push_str(&format!(
                "- VAD {} · 降噪 {} · 最短提交 {}ms · 增益 {}dB · 自动增益 {} · 说话人 {}\n",
                ri.vad_preset,
                if ri.denoise_enabled { "开" } else { "关" },
                ri.min_segment_ms,
                ri.input_gain_db,
                if ri.auto_gain { "开" } else { "关" },
                ri.speaker_mode,
            ));
        }
    }
    if metrics.has_data() {
        md.push_str(&format!(
            "- 发言占比 我 {:.0}% / 客户 {:.0}% · 语速 {:.0} WPM · 提问 {} · 独白 {} · 打断 {} · 健康分 **{}**\n",
            metrics.talk_ratio_me * 100.0,
            metrics.talk_ratio_them * 100.0,
            metrics.pace_wpm,
            metrics.questions_me,
            if metrics.monologue_detected { "是" } else { "否" },
            metrics.interruption_count,
            metrics.health_score,
        ));
    }

    // 纪要
    md.push_str("\n## 会议纪要\n\n");
    match &detail.notes {
        Some(n) => md.push_str(&format!("{}\n", n)),
        None => md.push_str("（未生成）\n"),
    }

    // 智能纪要
    md.push_str("\n## 智能纪要\n\n");
    let trio = detail.trio.as_deref().and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
    match trio {
        Some(t) => {
            if let Some(o) = t.get("short_overview").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                md.push_str(&format!("**概述**：{o}\n\n"));
            }
            if let Some(kps) = t.get("key_points").and_then(|v| v.as_array()) {
                md.push_str("**关键要点**\n\n");
                for kp in kps {
                    let topic = kp.get("topic").and_then(|v| v.as_str()).unwrap_or("");
                    md.push_str(&format!("### {topic}\n"));
                    if let Some(pts) = kp.get("points").and_then(|v| v.as_array()) {
                        for p in pts {
                            if let Some(s) = p.as_str() {
                                md.push_str(&format!("- {s}\n"));
                            }
                        }
                    }
                    md.push('\n');
                }
            }
            if let Some(items) = t.get("action_items").and_then(|v| v.as_array()) {
                md.push_str("**行动项**\n\n");
                for it in items {
                    if let Some(s) = it.as_str() {
                        md.push_str(&format!("- [ ] {s}\n"));
                    }
                }
                md.push('\n');
            }
        }
        None => md.push_str("（未生成）\n"),
    }

    md.push_str("\n## 会中要点\n\n");
    if detail.key_points.is_empty() {
        md.push_str("（无）\n");
    } else {
        for kp in &detail.key_points {
            md.push_str(&format!("- **{}** {}\n", kp.category.label_zh(), kp.content));
        }
    }

    // 专业知识：会中整理或当场讲解过的内容，导出后别人也能看懂这场会在说什么
    if !detail.terms.is_empty() {
        md.push_str("\n## 专业知识\n\n");
        for term in &detail.terms {
            md.push_str(&format!("- {term}\n"));
        }
        md.push('\n');
    }

    // 转写
    md.push_str("## 转写\n\n");
    for s in &detail.segments {
        md.push_str(&format!("**[{}]** {}\n", s.speaker_label, s.text));
    }
    md.push('\n');
    md
}

/// 纯文本转写导出（无 Markdown 标记）：`[说话人] 文本` 逐行，附带开始时间。
/// 用于粘贴进邮件/文档/笔记，或作为语音标注素材。
pub fn export_transcript_text(detail: &SessionDetail) -> String {
    let mut out = String::new();
    out.push_str(&format!("会话 #{}{}\n", detail.id, fmt_unix_line(detail.started_at)));
    out.push_str(&format!("（{} 段）\n\n", detail.segments.len()));
    let origin_ms = detail.started_at.max(0) as u64 * 1000;
    for s in &detail.segments {
        let offset_secs = s.ts_ms.saturating_sub(origin_ms) / 1000;
        let mm = offset_secs / 60;
        let ss = offset_secs % 60;
        out.push_str(&format!("[{:02}:{:02}] [{}] {}\n", mm, ss, s.speaker_label, s.text));
    }
    out
}

/// Unix 秒 → "YYYY-MM-DD HH:MM"（与 [`fmt_unix`] 相同的 civil date 算法，前缀不同）。
pub(crate) fn fmt_unix_line(secs: i64) -> String {
    format!("（开始于 {}）", fmt_unix(secs))
}

/// Unix 秒 → "YYYY-MM-DD HH:MM"（UTC；无 chrono 依赖，Hinnant civil date 算法）。
pub(crate) fn fmt_unix(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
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
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", sod / 3600, (sod % 3600) / 60)
}
