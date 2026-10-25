//! 会议结束 webhook 的 payload 构建与触发。

use super::*;

/// 由会话详情构建会议结束 webhook payload（借鉴 Call.md workflow-webhook）。
pub fn build_webhook_payload(detail: &SessionDetail) -> serde_json::Value {
    let duration_secs = detail
        .ended_at
        .map(|e| (e - detail.started_at).max(0))
        .unwrap_or(0);
    let metrics = talksage_core::compute_conversation_metrics(&detail.segments);
    let quality = detail.meta.as_ref().map(|m| {
        serde_json::json!({
            "quality": m.quality,
            "quality_label": m.quality_label(),
            "speech_ratio": m.speech_ratio,
            "text_noise": m.text_noise,
            "skipped_analysis": m.skipped_analysis,
        })
    });
    serde_json::json!({
        "meeting": {
            "id": detail.id,
            "title": detail.title,
            "started_at": detail.started_at,
            "ended_at": detail.ended_at,
            "duration_seconds": duration_secs,
        },
        "metrics": {
            "talk_ratio_me": metrics.talk_ratio_me,
            "talk_ratio_them": metrics.talk_ratio_them,
            "pace_wpm": metrics.pace_wpm,
            "questions_me": metrics.questions_me,
            "monologue_detected": metrics.monologue_detected,
            "interruption_count": metrics.interruption_count,
            "health_score": metrics.health_score,
        },
        "quality": quality,
        "content": {
            "notes": detail.notes,
            "trio": detail.trio.as_deref().and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()),
            "terms": detail.terms,
            "translations": detail.translations,
            "key_points": detail.key_points,
        },
        "transcript": detail
            .segments
            .iter()
            .map(|s| {
                serde_json::json!({
                    "speaker_label": s.speaker_label,
                    "text": s.text,
                    "ts_ms": s.ts_ms,
                    "duration_ms": s.duration_ms,
                })
            })
            .collect::<Vec<_>>(),
    })
}

/// 触发会议结束 webhook（配置启用时）：构建 payload 并逐条发送（SSRF 防护）。
/// `proxy` 来自 `NetworkConfig::proxy_url()`；`None` 时直连。
pub fn trigger_meeting_webhooks(
    detail: &SessionDetail,
    cfg: &talksage_config::WebhooksConfig,
    proxy: Option<&str>,
) -> Vec<talksage_core::WebhookResult> {
    if !cfg.enabled || cfg.urls.is_empty() {
        return Vec::new();
    }
    let payload = build_webhook_payload(detail);
    talksage_core::trigger_webhooks(&cfg.urls, &payload, proxy)
}
