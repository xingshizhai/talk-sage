//! 每条流的 ASR 线程通道：有界音频队列、命令与输出。

use super::*;

/// 输入模式（内部用）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputKind {
    Mic,
    File,
    Loopback,
}

impl InputKind {
    pub(crate) fn audio_source(self) -> talksage_core::AudioSource {
        match self {
            Self::Mic => talksage_core::AudioSource::Microphone,
            Self::File => talksage_core::AudioSource::ImportedFile,
            Self::Loopback => talksage_core::AudioSource::SystemLoopback,
        }
    }
}

/// 段结束时随请求送去 ASR 线程的上下文；结果回来时原样带回，
/// 这样发段所需的时间戳/时长/音频都不必在两条线程间共享可变状态。
pub(crate) struct FinishMeta {
    pub(crate) end_sample: u64,
    pub(crate) duration_ms: u64,
    pub(crate) ts_ms: u64,
    pub(crate) rms: f32,
    pub(crate) seg_start_sample: u64,
    /// 说话人识别用的段内音频（未启用声纹时为空）。
    pub(crate) seg_audio: Vec<f32>,
}

pub(crate) enum AsrCmd {
    /// 音频块 + 所属段代号（结果回来时带回，用于丢弃已切段的旧 partial）。
    Accept(Vec<f32>, u64),
    /// 收尾当前段。`hint` 是本流上一句已定稿文本的尾巴，whisper.cpp 会放进提示；其他引擎忽略。
    Finish(Box<FinishMeta>, String),
    Reset,
    Stop,
}

pub(crate) enum AsrOut {
    /// 流式引擎的增量文本 + 它所属的段代号。
    Partial(String, u64),
    /// 段最终结果：已做术语纠正、标点分段与说话人判定。
    Final {
        subs: Vec<(String, u64)>,
        text: String,
        /// 声纹判定也是一次模型推理，同样不该占主线程；commit 留到主线程做。
        assignment: Option<SpeakerAssignment>,
        meta: Box<FinishMeta>,
    },
}

/// 一条流的 ASR 线程句柄。
///
/// 引擎与标点模型都住在那条线程上：段级推理（whisper 一次 2~3s）和标点恢复
/// 因此不再占用采集/VAD 那条线程，界面不会再"卡一下、再一批吐出来"。
pub(crate) struct AsrChannel {
    tx: mpsc::SyncSender<AsrCmd>,
    rx: mpsc::Receiver<AsrOut>,
    handle: Option<std::thread::JoinHandle<Option<Box<dyn talksage_asr::SegmentEngine>>>>,
    /// 已请求但结果尚未回收的段数（收尾时要等它们回来）。
    pub(crate) pending: usize,
    /// 有界音频队列的丢弃计数（推理慢于实时时会增长；收尾时告警）。
    overruns: Arc<AtomicU64>,
}

impl AsrChannel {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn(
        label: &str,
        mut engine: Box<dyn talksage_asr::SegmentEngine>,
        punct: Option<talksage_asr::PunctuationRestorer>,
        terminology: talksage_config::TerminologyConfig,
        speaker: Option<speaker::SharedSpeaker>,
        speaker_id: u32,
        audio_source: talksage_core::AudioSource,
        speaker_label: String,
        recognize_owner: bool,
    ) -> Option<Self> {
        let (tx_cmd, rx_cmd) = mpsc::sync_channel::<AsrCmd>(ASR_AUDIO_QUEUE_CAP);
        let (tx_out, rx_out) = mpsc::channel::<AsrOut>();
        let handle = std::thread::Builder::new()
            .name(format!("talksage-asr-{label}"))
            .spawn(move || {
                while let Ok(cmd) = rx_cmd.recv() {
                    match cmd {
                        AsrCmd::Accept(chunk, gen) => {
                            if let Some(text) = engine.accept(&chunk) {
                                let text = terminology.correct(text.trim());
                                if tx_out.send(AsrOut::Partial(text, gen)).is_err() {
                                    break;
                                }
                            }
                        }
                        AsrCmd::Reset => engine.reset(),
                        AsrCmd::Finish(meta, hint) => {
                            engine.set_segment_hint(&hint);
                            let text = terminology.correct(engine.finish().trim());
                            let subs = match &punct {
                                // 标点恢复同样是一次模型推理，一并留在这条线程上
                                Some(r) => r.restore_and_split(&text, meta.duration_ms, 3),
                                None => vec![(text.clone(), meta.duration_ms)],
                            };
                            // 空文本不会发段，也就不必跑声纹
                            let assignment = (!text.is_empty()).then(|| {
                                SpeakerAssignment::resolve(
                                    speaker.clone(),
                                    &meta.seg_audio,
                                    speaker_id,
                                    audio_source,
                                    &speaker_label,
                                    recognize_owner,
                                )
                            });
                            if tx_out.send(AsrOut::Final { subs, text, assignment, meta }).is_err() {
                                break;
                            }
                        }
                        AsrCmd::Stop => break,
                    }
                }
                Some(engine)
            })
            .map_err(|e| log::error!("ASR 线程创建失败: {e}"))
            .ok()?;
        Some(Self { tx: tx_cmd, rx: rx_out, handle: Some(handle), pending: 0, overruns: Arc::new(AtomicU64::new(0)) })
    }

    /// 送入一块音频；队列满则丢弃并计数（不阻塞事件循环）。
    pub(crate) fn accept(&self, chunk: Vec<f32>, generation: u64) {
        push_audio_bounded(&self.tx, AsrCmd::Accept(chunk, generation), &self.overruns);
    }

    /// 控制命令必须送达：ASR 线程持续消费，阻塞 send 只造成短暂背压。
    pub(crate) fn reset(&self) {
        let _ = self.tx.send(AsrCmd::Reset);
    }

    /// 请求收尾当前段；结果稍后从 [`Self::try_recv`] 取回。
    ///
    /// 用阻塞 send：`Finish` 必须排在它之前的音频块之后被处理，否则段尾会
    /// 落到下一段里。队列满时这里会等 ASR 线程腾出槽位（它是保序消费的）。
    pub(crate) fn request_finish(&mut self, meta: FinishMeta, hint: String) {
        if self.tx.send(AsrCmd::Finish(Box::new(meta), hint)).is_ok() {
            self.pending += 1;
        }
    }

    /// 本流被丢弃的音频块数（有界队列溢出）。
    pub(crate) fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }

    pub(crate) fn try_recv(&mut self) -> Option<AsrOut> {
        match self.rx.try_recv() {
            Ok(out) => {
                if matches!(out, AsrOut::Final { .. }) {
                    self.pending = self.pending.saturating_sub(1);
                }
                Some(out)
            }
            Err(_) => None,
        }
    }

    /// 阻塞等一个结果（收尾时用，带超时兜底）。
    pub(crate) fn recv_timeout(&mut self, timeout: Duration) -> Option<AsrOut> {
        match self.rx.recv_timeout(timeout) {
            Ok(out) => {
                if matches!(out, AsrOut::Final { .. }) {
                    self.pending = self.pending.saturating_sub(1);
                }
                Some(out)
            }
            Err(_) => None,
        }
    }

    /// 停线程并取回引擎（归还引擎池用）。
    pub(crate) fn stop(&mut self) -> Option<Box<dyn talksage_asr::SegmentEngine>> {
        let _ = self.tx.send(AsrCmd::Stop);
        self.handle.take().and_then(|h| h.join().ok()).flatten()
    }
}
