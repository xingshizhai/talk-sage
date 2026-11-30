//! 单条音频流的 worker：VAD 切段、ASR 提交、partial/final 事件与说话人状态。

use super::*;

/// 单条流的运行时状态。
pub(crate) struct StreamWorker {
    vad: VoiceActivityDetector,
    /// 构造期暂存的 ASR 引擎；`spawn_asr` 把它移交给 ASR 线程后为 None。
    engine: Option<Box<dyn talksage_asr::SegmentEngine>>,
    /// 引擎种类（流式与否等判断用）。引擎本体在 ASR 线程上，这里留一份种类。
    engine_kind: talksage_asr::EngineKind,
    /// ASR 线程句柄：accept / finish / 标点恢复都在那边跑。
    asr: Option<AsrChannel>,
    /// 当前段代号：每次收尾自增，用来丢弃切段后才回来的旧 partial。
    asr_generation: u64,
    preprocessor: Preprocessor,
    mic_device: Option<String>,
    input_kind: InputKind,
    input_gain_db: f32,
    auto_gain: bool,
    hub: Option<AudioHub>,
    /// 上次尝试重新打开麦克风的时刻。用来把锁屏期间的重试压到每 2 秒一次。
    last_capture_recover: Option<Instant>,
    /// 连续重新打开失败的次数。第一次记警告，后面改成调试，避免锁屏几分钟刷满日志。
    recover_failures: u32,
    rx_audio: Option<mpsc::Receiver<Vec<f32>>>,
    file_chunks: Option<std::vec::IntoIter<Vec<f32>>>,
    in_speech: bool,
    /// VAD 确认语音前的音频。确认后回放给 ASR，避免截掉中文句首。
    pre_roll: VecDeque<Vec<f32>>,
    pre_roll_samples: usize,
    pre_roll_limit_samples: usize,
    segment: SegmentLifecycle,
    speaker_id: u32,
    pub(crate) speaker_label: String,
    terminology: talksage_config::TerminologyConfig,
    pub(crate) done: bool,
    /// 文件输入实时节拍；None 表示设备输入。
    file_pacer: Option<FilePacer>,
    file_total_samples: u64,
    file_processed_samples: u64,
    #[cfg(windows)]
    loopback: Option<talksage_audio::LoopbackCapture>,
    /// final 段完成后的回调（插件触发）。
    pub(crate) on_final: Option<Arc<dyn Fn(&TranscriptSegment) + Send + Sync>>,
    /// 录音器（Some = 本流录音中，原始 PCM 逐块写入）。
    recorder: Option<talksage_audio::wav::WavRecorder>,
    /// 录音输出路径（收尾时记录日志）。
    pub(crate) recording_path: Option<PathBuf>,
    // ── 统计（质量评估 / 历史回溯） ──
    /// 当前语音段开始采样（该流 AudioClock）。
    seg_start_sample: u64,
    pub(crate) statistics: StreamStatistics,
    /// 运行期可调参数（噪音电平阈值等）。
    runtime: Arc<RuntimeParams>,
    /// 说话人识别器（共享；None = 未启用）。
    speaker: Option<speaker::SharedSpeaker>,
    /// 是否允许把当前流识别为已注册主人；客户/回环流始终为 false。
    speaker_recognize_owner: bool,
    /// 当前语音段音频缓冲（说话人识别用，≤30s）。
    seg_audio: Vec<f32>,
    /// 滑动声纹窗口的段内换人检测；没有声纹模型的流不创建。
    speaker_change: Option<SpeakerChangeWorker>,
    /// 最近一块 RMS（f32 bits；Level 事件用）。
    level: Arc<AtomicU32>,
    /// ASR 引擎池（Some = 引擎常驻复用，shutdown 时归还）。
    engine_pool: Option<Arc<EnginePool>>,
    /// 引擎模型目录（归还引擎池用）。
    engine_dir: Option<PathBuf>,
    engine_options: EngineOptions,
    /// 插件钩子（filter 链）。与其它流共享同一批 filter 实例。
    hooks: talksage_plugins::HookRegistry,
    /// 标点恢复与语义分段（流式引擎 + 模型已安装时为 Some）。
    pub(crate) punct_restorer: Option<talksage_asr::PunctuationRestorer>,
    /// 该流采样时钟。
    pub(crate) clock: AudioClock,
    /// 会话墙钟原点（ms）；`ts_ms = origin_ms + clock.ms()`。
    origin_ms: u64,
    /// 段级引擎的强制切分阈值（ms）；0 = 不限制。
    pub(crate) force_segment_ms: u64,
    /// 本流上一句已定稿文本的尾巴。下一次 whisper.cpp 解码附在热词后面。
    context_tail: String,
}

impl StreamWorker {
    pub(crate) fn new(
        cfg: &StreamConfig,
        vad_cfg: &VadConfig,
        denoise: &DenoiseConfig,
        endpoint: &EndpointConfig,
        asr_threads: usize,
        input_gain_db: f32,
        auto_gain: bool,
        vad_model: &PathBuf,
        chunk_ms: u64,
        recording_path: Option<PathBuf>,
        runtime: Arc<RuntimeParams>,
        speaker: Option<speaker::SharedSpeaker>,
        speaker_recognize_owner: bool,
        level: Arc<AtomicU32>,
        engine_pool: Option<Arc<EnginePool>>,
        hooks: talksage_plugins::HookRegistry,
        origin_ms: u64,
        aliyun_app_key: String,
        asr_route: talksage_asr::AsrRoute,
        aliyun_token_manager: Option<Arc<talksage_asr::aliyun::TokenManager>>,
        tokio_handle: Option<tokio::runtime::Handle>,
    ) -> anyhow::Result<Self> {
        let (threshold, min_speech, min_silence, window, max_speech) = vad_cfg.effective();
        log::info!(
            "流[{}] VAD 参数: preset={:?} threshold={threshold} min_speech={min_speech}s min_silence={min_silence}s window={window} max_speech={max_speech}s",
            cfg.speaker_label,
            vad_cfg.preset,
        );
        let vad = create_vad(vad_model, threshold, min_speech, min_silence, window, max_speech)?;
        // 引擎选择：云端（阿里云）或本地（GPU 自动检测）。
        let threads = asr_threads.max(1) as i32;
        let mut effective_options = cfg.engine_options.clone();
        let (engine, pooled): (Box<dyn talksage_asr::SegmentEngine>, bool) = if asr_route
            == talksage_asr::AsrRoute::AliyunCloud
        {
            log::info!("ASR 引擎：阿里云实时语音识别（云端）");
            use talksage_asr::aliyun::AliyunEngine;
            let handle = tokio_handle.ok_or_else(|| {
                anyhow::anyhow!("云端 ASR 需要 Tokio runtime，当前启动入口未提供")
            })?;
            let token_mgr = aliyun_token_manager.ok_or_else(|| {
                anyhow::anyhow!("云端 ASR 路由缺少共享 TokenManager")
            })?;
            (
                Box::new(AliyunEngine::new(&aliyun_app_key, token_mgr, handle)),
                false,
            )
        } else {
            // whisper.cpp GPU 是独立 adapter，不依赖 sherpa provider。离线 bench
            // 可能构造 CPU route，但实际引擎仍必须如实记录/隔离为对应 GPU 后端。
            let provider = if matches!(cfg.engine_kind, talksage_asr::EngineKind::WhisperMediumMetal | talksage_asr::EngineKind::WhisperLargeV3TurboMetal) {
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                { "metal" }
                #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
                { "vulkan" }
                #[cfg(not(any(all(target_os = "macos", target_arch = "aarch64"), all(target_os = "windows", target_arch = "x86_64"))))]
                { "cpu" }
            } else {
                asr_route.provider().expect("local route has provider")
            };
            effective_options.provider = provider.to_string();
            log::info!("ASR 引擎：本地 {:?} (provider={provider})", cfg.engine_kind);
            let engine = match &engine_pool {
                Some(pool) => pool.acquire_with_options(
                    cfg.engine_kind,
                    &cfg.model_dir,
                    threads,
                    &effective_options,
                )?,
                None => talksage_asr::create_engine_with_options(
                    cfg.engine_kind,
                    &cfg.model_dir,
                    threads,
                    &effective_options,
                )?,
            };
            (engine, engine_pool.is_some())
        };
        let preprocessor = Preprocessor::new(
            denoise.enabled,
            denoise.highpass,
            denoise.highpass_cutoff_hz,
            denoise.gate_threshold,
        );

        // 录音器（记录原始 PCM，预处理前）
        let recorder = match &recording_path {
            Some(p) => {
                let r = talksage_audio::wav::WavRecorder::create(p, talksage_audio::TARGET_SAMPLE_RATE)?;
                log::info!("流[{}] 录音中: {}", cfg.speaker_label, p.display());
                Some(r)
            }
            None => None,
        };

        let mic_device = match &cfg.input {
            AudioInput::Mic(d) => d.clone(),
            AudioInput::File(_) => None,
            AudioInput::Loopback => None,
        };
        let input_kind = match &cfg.input {
            AudioInput::Mic(_) => InputKind::Mic,
            AudioInput::File(_) => InputKind::File,
            AudioInput::Loopback => InputKind::Loopback,
        };

        // 文件模式：统一解码 WAV / MP3 / MP4 音轨，转为 16kHz mono 后分块。
        let mut file_chunks = None;
        let mut file_total_samples = 0u64;
        if let AudioInput::File(path) = &cfg.input {
            let (sample_rate, samples) = talksage_audio::read_audio_file(path)
                .map_err(|error| anyhow::anyhow!("读取导入音频失败 {}: {error:#}", path.display()))?;
            let samples = talksage_audio::resample_linear(
                &samples,
                sample_rate,
                talksage_audio::TARGET_SAMPLE_RATE,
            );
            file_total_samples = samples.len() as u64;
            let chunk_size = talksage_audio::TARGET_SAMPLE_RATE as usize * chunk_ms as usize / 1000;
            let chunks: Vec<Vec<f32>> = samples.chunks(chunk_size).map(|c| c.to_vec()).collect();
            file_chunks = Some(chunks.into_iter());
        }
        let file_pacer = file_chunks
            .as_ref()
            .map(|_| FilePacer::new(Duration::from_millis(chunk_ms)));

        let speaker_change = speaker.clone().and_then(SpeakerChangeWorker::start);
        Ok(Self {
            vad,
            preprocessor,
            mic_device,
            input_kind,
            input_gain_db,
            auto_gain,
            hub: None,
            last_capture_recover: None,
            recover_failures: 0,
            rx_audio: None,
            file_chunks,
            in_speech: false,
            pre_roll: VecDeque::new(),
            pre_roll_samples: 0,
            pre_roll_limit_samples: talksage_audio::TARGET_SAMPLE_RATE as usize / 2,
            segment: SegmentLifecycle::new(endpoint.clone()),
            speaker_id: cfg.speaker_id,
            speaker_label: cfg.speaker_label.clone(),
            terminology: cfg.terminology.clone(),
            done: false,
            file_pacer,
            file_total_samples,
            file_processed_samples: 0,
            #[cfg(windows)]
            loopback: None,
            on_final: None,
            recorder,
            recording_path,
            seg_start_sample: 0,
            statistics: StreamStatistics::default(),
            runtime,
            speaker,
            speaker_recognize_owner,
            seg_audio: Vec::new(),
            speaker_change,
            level,
            engine_pool: pooled.then_some(engine_pool).flatten(),
            engine_dir: pooled.then(|| cfg.model_dir.clone()),
            engine_options: effective_options,
            engine_kind: cfg.engine_kind,
            engine: Some(engine),
            asr: None,
            asr_generation: 0,
            hooks,
            punct_restorer: None,
            clock: AudioClock::new(talksage_audio::TARGET_SAMPLE_RATE),
            origin_ms,
            force_segment_ms: 0,
            context_tail: String::new(),
        })
    }

    /// 把引擎与标点模型移交给本流的 ASR 线程。
    ///
    /// 之前这两样都在采集/VAD 那条线程上同步跑：whisper 段级推理一次 2~3s、
    /// 云端收尾还要等网络，期间转写不出字、另一条流也被拖住。
    pub(crate) fn spawn_asr(&mut self) {
        let Some(engine) = self.engine.take() else { return };
        let punct = self.punct_restorer.take();
        match AsrChannel::spawn(
            &self.speaker_label,
            engine,
            punct,
            self.terminology.clone(),
            self.speaker.clone(),
            self.speaker_id,
            self.input_kind.audio_source(),
            self.speaker_label.clone(),
            self.speaker_recognize_owner,
        ) {
            Some(ch) => self.asr = Some(ch),
            None => log::error!("流[{}] ASR 线程启动失败，本流将不产出文本", self.speaker_label),
        }
    }

    /// 启动音频输入（麦克风/回环）。
    pub(crate) fn start_input(&mut self, chunk_ms: u64) -> anyhow::Result<()> {
        match &self.input_kind {
            // 麦克风模式
            InputKind::Mic => {
                let (mut hub, rx) = AudioHub::new_with_gain(chunk_ms, self.input_gain_db, self.auto_gain);
                // 让采集回调在音频线程直接更新 level，不经过 tick()，避免 ASR 推理阻塞时电平冻结
                hub.set_level(self.level.clone());
                hub.start(self.mic_device.as_deref())?;
                self.hub = Some(hub);
                self.rx_audio = Some(rx);
            }
            // 文件模式：无采集流（迭代分块）
            InputKind::File => {}
            // 回环模式
            InputKind::Loopback => {
                #[cfg(windows)]
                {
                    let (mut cap, rx) = talksage_audio::LoopbackCapture::new(chunk_ms);
                    cap.start()?;
                    self.loopback = Some(cap);
                    self.rx_audio = Some(rx);
                }
                #[cfg(not(windows))]
                {
                    anyhow::bail!("系统回环采集当前仅支持 Windows");
                }
            }
        }
        Ok(())
    }

    /// 处理一步：取一块音频并处理。返回 Ok(false) 表示本步无数据（继续轮询）。
    pub(crate) fn tick(&mut self, emit: &EventSink) -> anyhow::Result<bool> {
        // 先收 ASR 线程的结果：没有新音频时也要收，否则静音期间做完的段
        // 要等下一块音频到了才发出来。
        let drained = self.drain_asr(emit);
        let chunk: Option<Vec<f32>> = if let Some(rx) = &self.rx_audio {
            match poll_audio(rx) {
                AudioPoll::Chunk(chunk) => Some(chunk),
                AudioPoll::Empty => None,
                AudioPoll::Disconnected => {
                    self.done = true;
                    return Ok(false);
                }
            }
        } else if let Some(iter) = &mut self.file_chunks {
            let due = self.file_pacer.as_ref().is_none_or(FilePacer::due);
            if !due {
                None
            } else if let Some(c) = iter.next() {
                if let Some(pacer) = &mut self.file_pacer {
                    pacer.consumed(self.runtime.playback_speed());
                }
                Some(c)
            } else {
                self.done = true;
                None
            }
        } else {
            self.done = true;
            None
        };

        let Some(mut chunk) = chunk else {
            // 无数据（输入结束）：若语音未收尾，强制 flush 当前段
            if self.done && self.in_speech {
                self.finish_speech(emit);
            }
            return Ok(false);
        };

        if self.input_kind == InputKind::File {
            self.file_processed_samples = (self.file_processed_samples + chunk.len() as u64)
                .min(self.file_total_samples);
            let rate = talksage_audio::TARGET_SAMPLE_RATE as u64;
            emit(DomainEvent::MediaProgress {
                position_ms: self.file_processed_samples * 1000 / rate,
                total_ms: self.file_total_samples * 1000 / rate,
                speed: self.runtime.playback_speed(),
            });
        }

        // 统计：原始块能量（预处理前，反映环境噪音真实水平）
        let block_rms = if chunk.is_empty() {
            0.0
        } else {
            (chunk.iter().map(|&x| x * x).sum::<f32>() / chunk.len() as f32).sqrt()
        };
        let chunk_start = self.clock.accept(chunk.len() as u64);
        self.statistics
            .observe_block(block_rms, chunk.len(), self.in_speech);
        // 电平指示（Level 事件用）
        self.level.store(block_rms.to_bits(), Ordering::Relaxed);
        // 录音：原始 PCM（预处理前），方便后续裁剪/降噪对比
        if let Some(rec) = &mut self.recorder {
            let _ = rec.write(&chunk);
        }

        // 运行时噪音电平阈值（监听中可调，无需重启）：块能量低于门槛 → 静音（抑制背景噪音）
        let nl = f32::from_bits(self.runtime.noise_level.load(Ordering::Relaxed));
        if nl > 0.0 && block_rms < nl {
            log::debug!("噪音电平阈值={nl:.5} 静音块 RMS={block_rms:.5}");
            chunk.fill(0.0);
        }

        // 背景噪音预处理（高通/噪声门），再进 VAD/ASR
        self.preprocessor.process(&mut chunk);

        // Silero 需要累计 min_speech 后才确认起音。保留最近 500ms，确认时连同
        // 当前块一起回放给 ASR；否则普通话首字很容易被截断。
        if !self.in_speech {
            self.pre_roll_samples += chunk.len();
            self.pre_roll.push_back(chunk.clone());
            while self.pre_roll_samples > self.pre_roll_limit_samples {
                if let Some(old) = self.pre_roll.pop_front() {
                    self.pre_roll_samples = self.pre_roll_samples.saturating_sub(old.len());
                }
            }
        }

        self.vad.accept_waveform(&chunk);

        let mut just_started = false;
        if self.vad.detected() && !self.in_speech {
            self.in_speech = true;
            just_started = true;
            self.segment.begin();
            if let Some(asr) = &self.asr {
                asr.reset();
            }
            self.seg_start_sample = chunk_start;
            self.statistics.start_segment();
            self.seg_audio.clear();

            let buffered_samples = self.pre_roll_samples as u64;
            self.seg_start_sample = chunk_start.saturating_sub(buffered_samples.saturating_sub(chunk.len() as u64));
            for buffered in self.pre_roll.drain(..) {
                self.statistics.observe_speech(&buffered);
                if self.speaker.is_some() {
                    const MAX_SEG_AUDIO: usize = 480000;
                    let remain = MAX_SEG_AUDIO.saturating_sub(self.seg_audio.len());
                    self.seg_audio.extend_from_slice(&buffered[..buffered.len().min(remain)]);
                }
                if let Some(asr) = &self.asr {
                    asr.accept(buffered.clone(), self.asr_generation);
                }
            }
            self.pre_roll_samples = 0;
        }

        let mut endpoint_ready = false;
        if self.in_speech && !just_started {
            self.segment.advance_pending(chunk.len() as u64);
            self.statistics.observe_speech(&chunk);
            // 说话人音频缓冲（预处理后，限 30s，说话人识别用）
            if self.speaker.is_some() {
                const MAX_SEG_AUDIO: usize = 480000; // 30s @16k
                let remain = MAX_SEG_AUDIO.saturating_sub(self.seg_audio.len());
                if remain > 0 {
                    self.seg_audio.extend_from_slice(&chunk[..chunk.len().min(remain)]);
                }
            }
            if let Some(asr) = &self.asr {
                asr.accept(chunk.clone(), self.asr_generation);
            }
            // 强制切分必须在当前块送入 ASR 之后执行。旧实现先
            // finish + return，会整块丢掉切点附近的音频，表现为句尾字消失。
            if self.force_segment_ms > 0 && !self.engine_kind.is_streaming() {
                let elapsed_ms = AudioClock::samples_to_ms(
                    talksage_audio::TARGET_SAMPLE_RATE,
                    self.statistics.segment_samples(),
                );
                if elapsed_ms >= self.force_segment_ms {
                    log::info!(
                        "流[{}] 段时长 {}ms 超限（max={}ms），当前块已入 ASR，强制切分",
                        self.speaker_label, elapsed_ms, self.force_segment_ms
                    );
                    self.vad.reset();
                    self.pre_roll.clear();
                    self.pre_roll_samples = 0;
                    self.finish_speech(emit);
                    return Ok(true);
                }
            }
            // 送完这块再收一次：刚才那次 accept 可能已经产出 partial
            let partial_update = match self.drain_asr(emit) {
                PartialUpdate::Empty => drained,
                update => update,
            };

            // partial 文字保持低延迟；声纹标签允许稍后确认。连续两个窗口偏离
            // 当前讲话者时，复用 finish_speech 安全收尾；下一块音频开始新段。
            if let Some(worker) = &mut self.speaker_change {
                worker.submit_if_due(&self.seg_audio);
            }
            let speaker_changed = self.speaker_change.as_mut().is_some_and(SpeakerChangeWorker::poll_changed);
            if speaker_changed {
                log::info!("流[{}] 检测到稳定讲话者变化，主动切分当前段", self.speaker_label);
                self.vad.reset();
                self.pre_roll.clear();
                self.pre_roll_samples = 0;
                self.finish_speech(emit);
                return Ok(true);
            }
            endpoint_ready = self.engine_kind.is_streaming()
                && self.segment.observe_endpoint(
                    partial_update,
                    block_rms,
                    chunk.len() as u64,
                    self.statistics.segment_samples(),
                );
        }

        let mut vad_endpoint = false;
        while !self.vad.is_empty() {
            self.vad.pop();
            vad_endpoint = true;
            self.segment.mark_vad_endpoint();
        }

        let is_streaming = self.engine_kind.is_streaming();
        let realtime_input = self.input_kind != InputKind::File;
        let decision =
            self.segment
                .decide(is_streaming, realtime_input, endpoint_ready, vad_endpoint);
        if decision.commit {
            if decision.natural {
                // 主动端点发生时 Silero 仍认为处于同一语音段。清空其内部状态，
                // 防止稍后产生的旧段尾立即切断下一句。
                self.vad.reset();
                self.pre_roll.clear();
                self.pre_roll_samples = 0;
                log::debug!("流[{}] 文本稳定/强停顿主动提交", self.speaker_label);
            } else if is_streaming && self.segment.endpoint_enabled() {
                log::debug!("流[{}] VAD 段尾且文本已稳定，提交", self.speaker_label);
            }
            self.finish_speech(emit);
        }
        Ok(true)
    }

    /// 收取 ASR 线程的结果：partial 直接发事件，final 走完整的发段流程。
    /// 返回本轮最后一次 partial 的更新状态（端点判定用）。
    fn drain_asr(&mut self, emit: &EventSink) -> PartialUpdate {
        let mut update = PartialUpdate::Empty;
        loop {
            let Some(out) = self.asr.as_mut().and_then(AsrChannel::try_recv) else { break };
            match out {
                AsrOut::Partial(text, generation) => {
                    if generation != self.asr_generation {
                        continue; // 这条 partial 属于已经切走的段，丢弃
                    }
                    update = self.segment.accept_partial(&text);
                    if update == PartialUpdate::Changed {
                        emit(DomainEvent::Segment {
                            speaker_id: self.speaker_id,
                            speaker_label: self.speaker_label.clone(),
                            speaker_attribution: Some(talksage_core::SpeakerAttribution::from_legacy(
                                self.input_kind.audio_source(),
                                &self.speaker_label,
                            )),
                            text,
                            is_partial: true,
                            ts_ms: self.origin_ms + self.clock.ms(),
                            duration_ms: 0,
                            rms: 0.0,
                            revision: 0,
                            start_sample: self.seg_start_sample,
                            end_sample: self.clock.accepted(),
                        });
                    }
                }
                AsrOut::Final { subs, text, assignment, meta } => {
                    self.emit_final(emit, text, subs, assignment, *meta)
                }
            }
        }
        update
    }

    /// 等待所有已请求但未回收的 final（暂停 / 停止监听时用）。
    ///
    /// 段级引擎一次推理 2~3s，收尾时必须等它回来，否则最后一句话会丢。
    fn drain_asr_blocking(&mut self, emit: &EventSink, budget: Duration) {
        let deadline = std::time::Instant::now() + budget;
        while self.asr.as_ref().is_some_and(|a| a.pending > 0) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                let pending = self.asr.as_ref().map(|a| a.pending).unwrap_or(0);
                log::warn!("流[{}] 收尾等待 ASR 超时，放弃 {} 段", self.speaker_label, pending);
                break;
            }
            let Some(out) = self.asr.as_mut().and_then(|a| a.recv_timeout(left)) else { break };
            match out {
                AsrOut::Partial(..) => {}
                AsrOut::Final { subs, text, assignment, meta } => {
                    self.emit_final(emit, text, subs, assignment, *meta)
                }
            }
        }
    }

    /// 结束当前语音段并发送 final 事件（VAD 段完成或输入结束时调用）。
    /// 请求收尾当前段：把上下文交给 ASR 线程，本线程立刻返回。
    ///
    /// 结果（含推理与标点恢复）稍后由 [`Self::drain_asr`] 取回并发段——
    /// 这正是"不再卡住"的关键：推理期间采集与 VAD 继续跑。
    fn finish_speech(&mut self, _emit: &EventSink) {
        if !self.in_speech {
            return;
        }
        self.in_speech = false;
        let meta = FinishMeta {
            end_sample: self.clock.accepted(),
            duration_ms: AudioClock::samples_to_ms(
                self.clock.sample_rate(),
                self.statistics.segment_samples(),
            ),
            ts_ms: self.origin_ms
                + AudioClock::samples_to_ms(self.clock.sample_rate(), self.clock.accepted()),
            rms: self.statistics.segment_rms(),
            seg_start_sample: self.seg_start_sample,
            seg_audio: std::mem::take(&mut self.seg_audio),
        };
        if let Some(asr) = &mut self.asr {
            asr.request_finish(meta, self.context_tail.clone());
        }
        self.asr_generation = self.asr_generation.wrapping_add(1);
        self.reset_segment_state();
    }

    /// ASR 线程返回结果后的发段流程（说话人判定 → filter → 事件 → 插件）。
    fn emit_final(
        &mut self,
        emit: &EventSink,
        final_text: String,
        sub_segments: Vec<(String, u64)>,
        assignment: Option<SpeakerAssignment>,
        meta: FinishMeta,
    ) {
        if let (false, Some(assignment)) = (final_text.is_empty(), assignment) {
            let FinishMeta { end_sample, duration_ms, ts_ms, rms, seg_start_sample, seg_audio: _ } = meta;
            log::info!(
                "段完成[{}] 说话人判定=[{}] attribution={:?} 声纹={:?} 时长={}ms rms={rms:.4} 字数={} 文本={}",
                self.speaker_label,
                assignment.label(),
                assignment.attribution(),
                assignment.diagnostic(),
                duration_ms,
                final_text.chars().count(),
                final_text.chars().take(60).collect::<String>(),
            );

            // 预先提取说话人信息，以便在循环中复用（commit 会消耗所有权）。
            let spk_id = assignment.source_id();
            let spk_label = assignment.label().to_string();
            let spk_attribution = Some(assignment.attribution().clone());
            let mut assignment_opt = Some(assignment);

            let seg_start_ms = ts_ms.saturating_sub(duration_ms);
            let mut offset_ms: u64 = 0;
            let mut committed = String::new();
            let sub_count = sub_segments.len();
            for (i, (sub_text, sub_dur)) in sub_segments.into_iter().enumerate() {
                if sub_text.is_empty() {
                    offset_ms += sub_dur;
                    continue;
                }
                let sub_ts = seg_start_ms + offset_ms + sub_dur;
                offset_ms += sub_dur;
                let is_last = i == sub_count - 1;

                let seg = TranscriptSegment { id: None,
                    speaker_id: spk_id,
                    speaker_label: spk_label.clone(),
                    speaker_attribution: spk_attribution.clone(),
                    text: sub_text.clone(),
                    is_partial: false,
                    ts_ms: sub_ts,
                    duration_ms: sub_dur,
                    rms,
                };
                // filter 链在产生点施加：被吞掉的事件既不 emit，也不触发 observer。
                // 这一点必须保持——短段抑制原本就同时拦住两者。
                let ev = DomainEvent::Segment {
                    speaker_id: seg.speaker_id,
                    speaker_label: seg.speaker_label.clone(),
                    speaker_attribution: seg.speaker_attribution.clone(),
                    text: seg.text.clone(),
                    is_partial: false,
                    ts_ms: seg.ts_ms,
                    duration_ms: seg.duration_ms,
                    rms: seg.rms,
                    revision: 0,
                    start_sample: seg_start_sample,
                    end_sample,
                };
                if let Some(ev) = self.hooks.apply_filters(ev) {
                    // filter 放行 → 第一个放行的子段才注册说话人（只提交一次）。
                    if let Some(a) = assignment_opt.take() {
                        a.commit();
                    }
                    // filter 是**变换**而不仅是丢弃：observer 与统计计数器都必须看
                    // filter 之后的数据。否则第一个做改写的 filter（脱敏/标点/规范化）
                    // 一上线，落库与 sink 的文本就会和插件、words/questions 静默错位。
                    let seg = filtered_segment(&ev).unwrap_or(seg);
                    committed.push_str(&seg.text);
                    self.statistics.record_committed_segment(&seg.text);
                    emit(ev);
                    // on_final（插件触发）仅在最后一个子段触发，与单段行为一致。
                    if is_last {
                        if let Some(hook) = &self.on_final {
                            hook(&seg);
                        }
                    }
                }
            }
            if !committed.is_empty() {
                self.context_tail = talksage_asr::bounded_context_tail(&committed);
            }
        }
    }

    /// 所有 final 路径（空文本、filter 吞掉、正常提交）共用同一个收尾出口。
    fn reset_segment_state(&mut self) {
        self.segment.reset();
        if let Some(asr) = &self.asr {
            asr.reset();
        }
        self.seg_audio.clear();
        if let Some(detector) = &mut self.speaker_change {
            detector.reset();
        }
    }

    fn stop(&mut self) {
        if let Some(h) = &mut self.hub {
            h.stop();
        }
        #[cfg(windows)]
        if let Some(l) = &mut self.loopback {
            l.stop();
        }
    }

    fn capture_overruns(&self) -> u64 {
        if let Some(h) = &self.hub {
            return h.overruns();
        }
        #[cfg(windows)]
        if let Some(l) = &self.loopback {
            return l.overruns();
        }
        0
    }

    /// 麦克风断流后重新打开同一条采集通道。成功或失败都不结束这条流。
    pub(crate) fn recover_capture(&mut self) -> CaptureRecover {
        if self.input_kind != InputKind::Mic {
            return CaptureRecover::Idle;
        }
        let stream_error = self.hub.as_ref().is_some_and(|hub| hub.stream_failed());
        let idle = self.since_last_capture_ms();
        let since_attempt = self.last_capture_recover.map(|at| at.elapsed());
        if !capture_recover_due(idle, since_attempt, stream_error) {
            let stalled = stream_error || idle.is_some_and(|ms| ms >= CAPTURE_RECOVER_AFTER_MS);
            return if stalled { CaptureRecover::Backoff } else { CaptureRecover::Idle };
        }
        self.last_capture_recover = Some(Instant::now());
        let Some(hub) = self.hub.as_mut() else {
            return CaptureRecover::Idle;
        };
        hub.stop();
        match hub.start(self.mic_device.as_deref()) {
            Ok(()) => {
                hub.clear_stream_error();
                self.recover_failures = 0;
                CaptureRecover::Restored
            }
            Err(error) => {
                self.recover_failures = self.recover_failures.saturating_add(1);
                if self.recover_failures == 1 {
                    log::warn!("流[{}] 麦克风断流，重新打开失败: {error}", self.speaker_label);
                } else {
                    log::debug!(
                        "流[{}] 麦克风仍不可用（第 {} 次）: {error}",
                        self.speaker_label,
                        self.recover_failures
                    );
                }
                CaptureRecover::Failed
            }
        }
    }

    /// 距上次采集入队的毫秒数。用来区分两种同样表现为"界面冻住"的故障：
    /// 采集还在推数据 → 是消费端（ASR 推理）卡了；采集也停了 → 是设备断流。
    pub(crate) fn since_last_capture_ms(&self) -> Option<u64> {
        if let Some(h) = &self.hub {
            return h.since_last_push_ms();
        }
        #[cfg(windows)]
        if let Some(l) = &self.loopback {
            return l.since_last_push_ms();
        }
        None
    }

    /// 关闭流：收尾未完成的语音段 + 结束录音 + 归还引擎（停止监听/输入结束时调用）。
    /// 收尾：等 ASR 把已请求的段做完（段级推理一次 2~3s），再停线程取回引擎。
    fn finish_and_wait(&mut self, emit: &EventSink) {
        self.finish_speech(emit);
        self.drain_asr(emit);
        self.drain_asr_blocking(emit, Duration::from_secs(10));
    }

    pub(crate) fn shutdown(&mut self, emit: &EventSink) {
        let overruns = self.capture_overruns();
        if overruns > 0 {
            log::warn!(
                "流[{}] 采集 overrun={} 帧（队列容量 {}）",
                self.speaker_label,
                overruns,
                talksage_audio::CAPTURE_QUEUE_CAP
            );
        }
        // 有界 ASR 音频队列的丢弃必须可观测：它是"推理慢于实时"的唯一直接证据，
        // 也解释了为什么这一段转写可能缺字。
        if let Some(asr) = &self.asr {
            let dropped = asr.overruns();
            if dropped > 0 {
                log::warn!(
                    "流[{}] ASR 音频队列丢弃 {} 块（容量 {}，ASR 推理慢于实时，本段转写可能缺字）",
                    self.speaker_label,
                    dropped,
                    ASR_AUDIO_QUEUE_CAP
                );
            }
        }
        // 先把最后一段做完（含等待推理），否则收尾时会丢掉最后一句
        self.finish_and_wait(emit);
        self.stop();
        // 停 ASR 线程并取回引擎，再归还引擎池（常驻复用；下次监听热启动）
        let engine = self.asr.as_mut().and_then(AsrChannel::stop).or_else(|| self.engine.take());
        if let (Some(pool), Some(dir), Some(engine)) = (self.engine_pool.take(), self.engine_dir.take(), engine) {
            pool.release_with_options(engine.kind(), &dir, &self.engine_options, engine);
            log::debug!("流[{}] ASR 引擎已归还引擎池", self.speaker_label);
        }
        if let Some(rec) = self.recorder.take() {
            let samples = rec.samples_written();
            match rec.finish() {
                Ok(()) => {
                    log::info!(
                        "流[{}] 录音完成: {}（{} 采样 ≈ {:.1}s）",
                        self.speaker_label,
                        self.recording_path.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                        samples,
                        samples as f64 / talksage_audio::TARGET_SAMPLE_RATE as f64,
                    );
                }
                Err(e) => log::warn!("流[{}] 录音收尾失败: {e}", self.speaker_label),
            }
        }
    }

    /// 暂停边界：提交已开始的句子并清空 VAD/预滚，恢复后从新句开始。
    pub(crate) fn pause(&mut self, emit: &EventSink) {
        // 暂停也要等最后一段出来，否则暂停前那句话会消失
        self.finish_and_wait(emit);
        self.vad.reset();
        self.pre_roll.clear();
        self.pre_roll_samples = 0;
        self.segment.reset();
        self.level.store(0.0f32.to_bits(), Ordering::Relaxed);
    }

    /// 暂停时丢弃实时设备产生的数据，防止恢复后识别暂停期间的积压音频。
    pub(crate) fn drain_paused(&mut self) {
        if let Some(rx) = &self.rx_audio {
            while rx.try_recv().is_ok() {}
        }
        // 文件输入不会被 drain；持续把逻辑时钟推到恢复之后，避免长时间暂停
        // 后为了“追赶旧 deadline”而瞬间灌入大量音频块。
        if let Some(pacer) = &mut self.file_pacer {
            pacer.postpone();
        }
        self.level.store(0.0f32.to_bits(), Ordering::Relaxed);
    }
}

/// 从 filter 之后的事件还原转写段（observer 与统计都用它，保证与 sink 一致）。
///
/// filter 链的类型是 `DomainEvent -> Option<DomainEvent>`，理论上允许把 Segment
/// 换成别的事件类型；那种情况下没有可交给 observer 的段，返回 None，由调用方
/// 退回产生点的原段。
pub(crate) fn filtered_segment(ev: &DomainEvent) -> Option<TranscriptSegment> {
    let DomainEvent::Segment {
        speaker_id,
        speaker_label,
        speaker_attribution,
        text,
        is_partial,
        ts_ms,
        duration_ms,
        rms,
        ..
    } = ev
    else {
        return None;
    };
    Some(TranscriptSegment { id: None,
        speaker_id: *speaker_id,
        speaker_label: speaker_label.clone(),
        speaker_attribution: speaker_attribution.clone(),
        text: text.clone(),
        is_partial: *is_partial,
        ts_ms: *ts_ms,
        duration_ms: *duration_ms,
        rms: *rms,
    })
}
