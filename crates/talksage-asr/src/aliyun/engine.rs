//! 阿里云实时语音识别 WebSocket 引擎。

use std::sync::Arc;

use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use futures_util::{SinkExt, StreamExt};

use super::TokenManager;
use crate::EngineKind;

#[derive(Debug)]
enum AliyunEvent {
    Ready,
    Partial(String),
    Final(String),
    Error(String),
}

pub struct AliyunEngine {
    app_key: String,
    token_manager: Arc<TokenManager>,
    http_client: reqwest::Client,
    runtime: Handle,
    session: Option<AliyunSession>,
    current_partial: String,
    /// 账号或网关拒绝后不再重连。重连也只会得到同一个错误。
    fatal_error: Option<String>,
}

struct AliyunSession {
    tx: mpsc::Sender<SessionCmd>,
    rx: mpsc::Receiver<AliyunEvent>,
}

enum SessionCmd {
    Audio(Vec<u8>),
    Stop,
}

/// 段结束后等待云端 final 结果的宽限期。
///
/// 原来是 15s，且实际会一直等到 WebSocket 的 10s 读超时——而这段等待发生在
/// 单线程事件循环里，界面表现就是"转写停十几秒再一批吐出来"。final 正常几百毫秒
/// 就回来，超时用 partial 兜底即可。
const FINISH_GRACE: std::time::Duration = std::time::Duration::from_millis(1500);

impl AliyunEngine {
    pub fn new(
        app_key: impl Into<String>,
        token_manager: Arc<TokenManager>,
        runtime: Handle,
    ) -> Self {
        Self {
            app_key: app_key.into(),
            token_manager,
            http_client: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .expect("valid Aliyun HTTP client configuration"),
            runtime,
            session: None,
            current_partial: String::new(),
            fatal_error: None,
        }
    }

    fn ensure_session(&mut self) -> anyhow::Result<()> {
        if let Some(error) = &self.fatal_error {
            anyhow::bail!("阿里云 ASR 已停止: {error}");
        }
        if self.session.is_some() {
            return Ok(());
        }
        let token = self.runtime.block_on(
            self.token_manager.get(&self.http_client)
        )?;
        let task_id = uuid::Uuid::new_v4().to_string().replace('-', "");
        let url = format!(
            "wss://nls-gateway-cn-shanghai.aliyuncs.com/ws/v1?token={}",
            token
        );
        let app_key = self.app_key.clone();
        let start_msg = build_start_message(&app_key, &task_id);

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCmd>(128);
        let (evt_tx, evt_rx) = mpsc::channel::<AliyunEvent>(64);

        let task_id_clone = task_id.clone();
        self.runtime.spawn(async move {
            let ws_result = connect_async(&url).await;
            let (mut ws, _) = match ws_result {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = evt_tx.send(AliyunEvent::Error(e.to_string())).await;
                    return;
                }
            };
            if let Err(e) = ws.send(Message::Text(start_msg.into())).await {
                let _ = evt_tx.send(AliyunEvent::Error(e.to_string())).await;
                return;
            }
            let mut ready = false;
            let mut pending_audio = std::collections::VecDeque::<Vec<u8>>::new();
            let mut stop_pending = false;
            loop {
                tokio::select! {
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(SessionCmd::Audio(pcm)) => {
                                if ready {
                                    if ws.send(Message::Binary(pcm.into())).await.is_err() { break; }
                                } else {
                                    pending_audio.push_back(pcm);
                                }
                            }
                            Some(SessionCmd::Stop) => {
                                if ready {
                                    let stop = build_stop_message(&app_key, &task_id_clone);
                                    let _ = ws.send(Message::Text(stop.into())).await;
                                } else {
                                    stop_pending = true;
                                }
                            }
                            None => break,
                        }
                    }
                    msg = ws.next() => {
                        match msg {
                            Some(Ok(Message::Text(text))) => {
                                if let Some(evt) = parse_event(&text) {
                                    if matches!(evt, AliyunEvent::Ready) {
                                        ready = true;
                                        while let Some(pcm) = pending_audio.pop_front() {
                                            if ws.send(Message::Binary(pcm.into())).await.is_err() {
                                                return;
                                            }
                                        }
                                        if stop_pending {
                                            let stop = build_stop_message(&app_key, &task_id_clone);
                                            let _ = ws.send(Message::Text(stop.into())).await;
                                        }
                                    }
                                    let done = matches!(evt, AliyunEvent::Final(_) | AliyunEvent::Error(_));
                                    let _ = evt_tx.send(evt).await;
                                    if done { break; }
                                }
                            }
                            None | Some(Err(_)) => break,
                            _ => {}
                        }
                    }
                }
            }
        });

        self.session = Some(AliyunSession { tx: cmd_tx, rx: evt_rx });
        Ok(())
    }

    fn drain_events(&mut self) {
        let mut failed = false;
        let mut errors = Vec::new();
        if let Some(ref mut sess) = self.session {
            while let Ok(evt) = sess.rx.try_recv() {
                match evt {
                    AliyunEvent::Ready => {}
                    AliyunEvent::Partial(t) => self.current_partial = t,
                    AliyunEvent::Final(t) => self.current_partial = t,
                    AliyunEvent::Error(e) => {
                        failed = true;
                        errors.push(e);
                    }
                }
            }
        }
        if failed {
            self.session = None;
        }
        for error in errors {
            self.note_error(error);
        }
    }

    fn note_error(&mut self, error: String) {
        if cloud_error_is_fatal(&error) {
            if self.fatal_error.is_none() {
                log::error!(
                    "阿里云 ASR 已停止，不再重连: {error}。本机有可用 GPU 时，将 asr_mode 设为 auto 或 local 后重新开始监听"
                );
                self.fatal_error = Some(error);
            }
            return;
        }
        if !error.contains("IDLE_TIMEOUT") {
            log::warn!("阿里云 ASR 事件错误，将在下一音频块重连: {error}");
        }
    }
}

/// 账号、鉴权、试用额度这类错误重连不会恢复。
fn cloud_error_is_fatal(error: &str) -> bool {
    const MARKERS: &[&str] = &[
        "FREE_TRIAL_EXPIRED",
        "INVALID_APPKEY",
        "APPKEY_NOT_EXIST",
        "FORBIDDEN",
        "UNAUTHORIZED",
        "InvalidAccessKeyId",
        "SignatureDoesNotMatch",
    ];
    MARKERS.iter().any(|marker| error.contains(marker))
}

impl crate::SegmentEngine for AliyunEngine {
    fn accept(&mut self, samples: &[f32]) -> Option<String> {
        if self.fatal_error.is_some() {
            return None;
        }
        if let Err(e) = self.ensure_session() {
            log::error!("阿里云 ASR 建连失败: {e}");
            return None;
        }
        let pcm = f32_to_i16_pcm(samples);
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        if let Some(ref sess) = self.session {
            if let Err(e) = sess.tx.try_send(SessionCmd::Audio(bytes)) {
                log::warn!("阿里云 ASR 音频发送队列已满或关闭，本块音频未发送: {e}");
            }
        }
        self.drain_events();
        if self.current_partial.is_empty() { None } else { Some(self.current_partial.clone()) }
    }

    fn finish(&mut self) -> String {
        if self.fatal_error.is_some() {
            return String::new();
        }
        if let Some(ref sess) = self.session {
            let _ = sess.tx.try_send(SessionCmd::Stop);
        }
        // 这里跑在**单线程事件循环**上：等多久，转写、另一条流、采集消费就停多久
        // （实测卡 10s 是等到了 WebSocket 的读超时）。云端 final 正常都在几百毫秒内
        // 回来，等不到就用已有的 partial —— 那通常已经是完整句子，比让界面停十秒强。
        let started = std::time::Instant::now();
        let deadline = started + FINISH_GRACE;
        let mut final_text = self.current_partial.clone();
        let mut got_final = false;
        let mut failed: Option<String> = None;
        if let Some(ref mut sess) = self.session {
            while std::time::Instant::now() < deadline {
                match sess.rx.try_recv() {
                    Ok(AliyunEvent::Final(t)) => { final_text = t; got_final = true; break; }
                    Ok(AliyunEvent::Partial(t)) => { final_text = t; }
                    Ok(AliyunEvent::Error(e)) => {
                        failed = Some(e);
                        break;
                    }
                    Ok(AliyunEvent::Ready) => {}
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
                }
            }
        }
        if let Some(error) = failed {
            self.note_error(error);
        }
        // 只在真的等满宽限期时才告警：收到 Error（如 IDLE_TIMEOUT）提前退出属正常
        if !got_final && started.elapsed() >= FINISH_GRACE {
            log::warn!(
                "阿里云 final 未在 {}ms 内返回（等待 {}ms），改用 partial：{} 字",
                FINISH_GRACE.as_millis(),
                started.elapsed().as_millis(),
                final_text.chars().count()
            );
        }
        // 段结束后总是重置 session，下段建立新连接，避免复用已关闭的后台 task
        self.session = None;
        self.current_partial.clear();
        final_text
    }

    fn reset(&mut self) {
        self.session = None;
        self.current_partial.clear();
    }

    fn kind(&self) -> EngineKind {
        EngineKind::AliyunCloud
    }
}

pub(crate) fn build_start_message(app_key: &str, task_id: &str) -> String {
    serde_json::json!({
        "header": {
            "message_id": uuid::Uuid::new_v4().to_string().replace('-', ""),
            "task_id": task_id,
            "namespace": "SpeechTranscriber",
            "name": "StartTranscription",
            "appkey": app_key
        },
        "payload": {
            "format": "pcm",
            "sample_rate": 16000,
            "enable_intermediate_result": true,
            "enable_punctuation_prediction": true,
            "enable_inverse_text_normalization": true,
            "enable_semantic_sentence_detection": true
        }
    }).to_string()
}

pub(crate) fn build_stop_message(app_key: &str, task_id: &str) -> String {
    serde_json::json!({
        "header": {
            "message_id": uuid::Uuid::new_v4().to_string().replace('-', ""),
            "task_id": task_id,
            "namespace": "SpeechTranscriber",
            "name": "StopTranscription",
            "appkey": app_key
        },
        "payload": {}
    }).to_string()
}

fn parse_event(text: &str) -> Option<AliyunEvent> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let name = v["header"]["name"].as_str()?;
    match name {
        "TranscriptionStarted" => Some(AliyunEvent::Ready),
        "TranscriptionResultChanged" => {
            Some(AliyunEvent::Partial(v["payload"]["result"].as_str().unwrap_or("").to_string()))
        }
        "SentenceEnd" => {
            Some(AliyunEvent::Final(v["payload"]["result"].as_str().unwrap_or("").to_string()))
        }
        "TaskFailed" => {
            Some(AliyunEvent::Error(v["header"]["status_text"].as_str().unwrap_or("unknown").to_string()))
        }
        _ => None,
    }
}

pub(crate) fn f32_to_i16_pcm(samples: &[f32]) -> Vec<i16> {
    samples.iter().map(|&s| {
        let clamped = s.clamp(-1.0, 1.0);
        (clamped * 32768.0).clamp(i16::MIN as f32, i16::MAX as f32) as i16
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_message_has_required_fields() {
        let msg = build_start_message("my-appkey", "task-uuid-001");
        let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["header"]["name"], "StartTranscription");
        assert_eq!(v["header"]["appkey"], "my-appkey");
        assert_eq!(v["payload"]["format"], "pcm");
        assert_eq!(v["payload"]["sample_rate"], 16000);
        assert_eq!(v["payload"]["enable_intermediate_result"], true);
        assert_eq!(v["payload"]["enable_punctuation_prediction"], true);
        assert_eq!(v["payload"]["enable_semantic_sentence_detection"], true);
    }

    #[test]
    fn stop_message_has_required_fields() {
        let msg = build_stop_message("my-appkey", "task-uuid-001");
        let v: serde_json::Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["header"]["name"], "StopTranscription");
    }

    #[test]
    fn trial_expiry_is_fatal_and_idle_timeout_is_not() {
        assert!(cloud_error_is_fatal("Gateway:FREE_TRIAL_EXPIRED:The free trial has expired!"));
        assert!(cloud_error_is_fatal("INVALID_APPKEY"));
        assert!(!cloud_error_is_fatal("IDLE_TIMEOUT"));
        assert!(!cloud_error_is_fatal(""));
    }

    #[test]
    fn f32_to_i16_pcm_clamps_correctly() {
        let samples = vec![0.0f32, 1.0, -1.0, 0.5, -0.5, 2.0, -2.0];
        let out = f32_to_i16_pcm(&samples);
        assert_eq!(out[0], 0);
        assert_eq!(out[1], i16::MAX);
        assert_eq!(out[2], i16::MIN);
        assert_eq!(out[5], i16::MAX);
        assert_eq!(out[6], i16::MIN);
    }
}
