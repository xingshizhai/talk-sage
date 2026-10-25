//! 疑似重复段检测。

use super::*;

/// 疑似重复段：同一说话人相邻 final 段文本高度相似（≥0.9）且时间间隔 ≤5s——
/// 通常是 VAD 把同一句话切成两段重复识别（或回环双录同源）。
#[derive(Debug, Clone)]
pub struct DuplicatePair {
    pub idx_a: usize,
    pub idx_b: usize,
    pub speaker: String,
    pub similarity: f32,
    pub gap_ms: u64,
}

/// 在 final 段中检测疑似重复（供会话转储/自动测试/前端标注）。
/// `segments` 的 ts_ms 为段结束时刻（epoch ms）。
pub fn find_duplicate_segments(segments: &[TranscriptSegment]) -> Vec<DuplicatePair> {
    let finals: Vec<&TranscriptSegment> = segments
        .iter()
        .filter(|s| !s.is_partial && !s.text.trim().is_empty())
        .collect();
    let mut out = Vec::new();
    for i in 0..finals.len() {
        for j in (i + 1)..finals.len() {
            let a = finals[i];
            let b = finals[j];
            if a.speaker_id != b.speaker_id {
                continue; // 只查同一说话人（跨流回显由 pipeline 去重处理）
            }
            let gap = b.ts_ms.saturating_sub(a.ts_ms);
            if gap > 5_000 {
                break; // 已超出时间窗（finals 按时间有序），后续更大
            }
            let sim = talksage_core::text_similarity(&a.text, &b.text);
            if sim >= 0.9 {
                out.push(DuplicatePair {
                    idx_a: i,
                    idx_b: j,
                    speaker: a.speaker_label.clone(),
                    similarity: sim,
                    gap_ms: gap,
                });
            }
        }
    }
    out
}
