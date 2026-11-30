//! 实时管道主循环：轮询各流音频、驱动 StreamWorker，并处理采集停滞恢复。

use super::*;

/// 单次 tick 超过这个时长就告警：事件循环是单线程的，这段时间里转写、另一条流、
/// 采集消费全都停着，采集队列在后面堆积（512 帧 ≈ 51s，超了开始丢语音）。
/// 阿里云引擎收尾最多等 1.5s（见 FINISH_GRACE），所以阈值取在它之上，
/// 避免把"已知的最坏情况"刷成噪音；真正的长阻塞（10s 量级）照样会报出来。
pub(crate) const LOOP_BLOCK_WARN_MS: u64 = 2000;
/// 采集侧超过这个时长没有新帧就告警 —— 那是设备断流，不是消费端卡住。
pub(crate) const CAPTURE_STALL_WARN_MS: u64 = 1500;
/// 麦克风超过这个时长没有新帧，就关掉旧流再打开。锁屏会使 WASAPI 设备失效，
/// 回调停了但通道还在，会话不该因此结束。
pub(crate) const CAPTURE_RECOVER_AFTER_MS: u64 = 2_000;
/// 设备还没回来时，不要每一秒都去打开一次麦克风。
pub(crate) const CAPTURE_RECOVER_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) enum CaptureRecover {
    /// 这条流没有要处理的断流。调用方仍可按原逻辑记断流警告。
    Idle,
    /// 已经在重试，还没到下一次。不要再刷断流警告。
    Backoff,
    /// 麦克风重新打开了，会话没换。
    Restored,
    /// 设备还没回来。失败原因已经记过日志。
    Failed,
}

/// 麦克风是否到了该重新打开的时候。
///
/// 流回调报错时立刻可以试（仍受间隔限制）。没报错但已经断流，也试一次：
/// 有的驱动拆掉设备时不调用错误回调。系统回环不走这里，安静时它本来就可能没有数据包。
pub(crate) fn capture_recover_due(idle_ms: Option<u64>, since_attempt: Option<Duration>, stream_error: bool) -> bool {
    if !stream_error {
        let Some(idle) = idle_ms else {
            return false;
        };
        if idle < CAPTURE_RECOVER_AFTER_MS {
            return false;
        }
    }
    match since_attempt {
        Some(elapsed) => elapsed >= CAPTURE_RECOVER_INTERVAL,
        None => true,
    }
}


pub(crate) fn run_loop(
    cfg: Arc<LivePipelineConfig>,
    rx_stop: mpsc::Receiver<()>,
    emit: EventSink,
    cancel: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    fn fire(emit: &EventSink, ev: DomainEvent) {
        emit(ev);
    }

    // 会话指标与会中提示已搬到 conversation_metrics observer（阶段 3）。
    // 它们不再包装事件流，因此事件顺序由「metrics 先于 Segment」变为
    // 「Segment 先于 metrics」—— observer 在 on_final 派发，晚于 emit。

    fire(&emit, DomainEvent::Status {
        stage: StatusStage::AsrLoading,
        message: "ASR 加载中…".into(),
    });

    // 所有流共享一个有界慢任务执行器，避免每个 segment/plugin 创建线程。
    //
    // 4 个 worker：一个会话里可能同时注册 term_explainer（术语）、translator
    // （翻译，每个 final 段一次 LLM、双向时每条流一次）、key_point_llm（要点批次）
    // 三个会走网络的 observer。LLM 调用不可中断，worker 数少于并发插件数时，
    // 一两个慢调用就会让其余插件全部排在队列里，队列满即丢任务。
    let mut plugin_executor = plugin_executor::PluginExecutor::new(4, 64, cancel.clone());
    let plugin_handle = plugin_executor.handle();

    // 双流共享 Token 缓存，避免同一会话重复请求阿里云 Token。
    let aliyun_token_manager = (cfg.asr_route == talksage_asr::AsrRoute::AliyunCloud).then(|| {
        Arc::new(talksage_asr::aliyun::TokenManager::new(
            &cfg.aliyun_access_key_id,
            &cfg.aliyun_access_key_secret,
        ))
    });

    // 构建各流（client 流失败降级为仅 user 流，不影响主链路）
    let mut workers: Vec<StreamWorker> = Vec::new();
    // 说话人识别器（共享；模型缺失/未注册 → None，保持流默认标签）
    let shared_speaker: Option<speaker::SharedSpeaker> = cfg.speaker.as_ref().and_then(|sc| {
        match speaker::SpeakerIdentifier::new(&sc.model, sc.owner_embedding.clone(), sc.threshold) {
            Some(s) => {
                log::info!(
                    "说话人识别已启用: model={} 主人声纹={} 阈值={}",
                    sc.model.display(),
                    if sc.owner_embedding.is_some() { "已注册" } else { "未注册" },
                    sc.threshold,
                );
                Some(Arc::new(s))
            }
            None => {
                log::warn!("说话人识别模型加载失败（降级为默认标签）: {}", sc.model.display());
                None
            }
        }
    });
    // 录音时间戳：整次监听共用一个
    let rec_ts = {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        chrono_like_ts(now)
    };
    let origin_ms = now_ms();
    // 电平指示（麦克风 / 回环），Level 事件节流推送
    let mic_level: Arc<AtomicU32> = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    let loopback_level: Arc<AtomicU32> = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    let build = |sc: &StreamConfig| -> anyhow::Result<StreamWorker> {
        let t0 = std::time::Instant::now();
        // 每条流一个录音文件：{ts}_{speaker_label}.wav
        let rec_path = cfg.recording_dir.as_ref().map(|dir| {
            let safe = sc.speaker_label.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
            dir.join(format!("{rec_ts}_{safe}.wav"))
        });
        let level = if sc.speaker_id == 0 { mic_level.clone() } else { loopback_level.clone() };
        let mut w = StreamWorker::new(
            sc,
            &cfg.vad,
            &cfg.denoise,
            &cfg.endpoint,
            cfg.asr_threads,
            cfg.input_gain_db,
            cfg.auto_gain,
            &cfg.vad_model,
            cfg.chunk_ms,
            rec_path,
            cfg.runtime.clone(),
            if sc.speaker_id == 0 && !cfg.speaker.as_ref().is_some_and(|s| s.classify_user_stream) {
                None
            } else {
                shared_speaker.clone()
            },
            sc.speaker_id == 0,
            level,
            cfg.engine_pool.clone(),
            // clone 共享 Arc<dyn EventFilter>：两条流用同一批 filter 实例
            cfg.hooks.clone(),
            origin_ms,
            cfg.aliyun_app_key.clone(),
            cfg.asr_route,
            aliyun_token_manager.clone(),
            cfg.tokio_handle.clone(),
        )?;
        // 段级引擎（whisper.cpp）设置强制切分阈值
        w.force_segment_ms = cfg.force_segment_ms;
        log::info!(
            "流[{}] ASR 切段策略: route={} engine={} max_segment_ms={}",
            sc.speaker_label,
            cfg.asr_route.display_name(),
            sc.engine_kind.display_name(),
            w.force_segment_ms,
        );
        // 标点恢复独立于 ASR 类型；离线大模型和云端结果也需要统一语义分句。
        if cfg.punct_enabled {
            if let Some(models_root) = sc.model_dir.parent() {
                w.punct_restorer = talksage_asr::PunctuationRestorer::try_load(models_root);
                if w.punct_restorer.is_some() {
                    log::info!("流[{}] 标点恢复已启用", sc.speaker_label);
                }
            }
        }
        // 引擎与标点模型都就位后再开线程：此后主线程不再直接碰它们
        w.spawn_asr();
        w.start_input(cfg.chunk_ms)?;
        log::info!(
            "流[{}] 就绪: engine={} model={} 加载耗时={:?}",
            sc.speaker_label,
            sc.engine_kind.display_name(),
            sc.model_dir.display(),
            t0.elapsed()
        );
        Ok(w)
    };
    match build(&cfg.user) {
        Ok(mut w) => {
            w.on_final = Some(make_on_final(&cfg, &emit, plugin_handle.clone()));
            workers.push(w);
        }
        Err(e) => {
            eprintln!("[talksage] 启动失败: {e}");
            fire(&emit, DomainEvent::Status {
                stage: StatusStage::Idle,
                message: format!("启动失败: {e}"),
            });
            return Err(e);
        }
    }
    if let Some(c) = &cfg.client {
        match build(c) {
            Ok(mut w) => {
                w.on_final = Some(make_on_final(&cfg, &emit, plugin_handle.clone()));
                workers.push(w);
            }
            Err(e) => {
                eprintln!("[talksage] 客户流启动失败（降级为仅用户流）: {e}");
                log::warn!("客户流启动失败（降级为仅用户流）: {e}");
            }
        }
    }

    fire(&emit, DomainEvent::Status {
        stage: StatusStage::AsrReady,
        message: "ASR 就绪".into(),
    });
    fire(&emit, DomainEvent::Status {
        stage: StatusStage::Recording,
        message: "监听中…".into(),
    });
    log::info!("管道进入事件循环: {} 条流", workers.len());

    // 电平推送独立成线程：它只读两个 atomic，不该被事件循环里的 ASR 推理拖住。
    // 之前挂在循环里，一次长推理会让界面电平也冻住，用户以为整个程序死了。
    let level_stop = Arc::new(AtomicBool::new(false));
    let level_thread = {
        let emit = emit.clone();
        let mic_level = mic_level.clone();
        let loopback_level = loopback_level.clone();
        let paused = cfg.runtime.paused.clone();
        let stop = level_stop.clone();
        std::thread::Builder::new()
            .name("talksage-level".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if !paused.load(Ordering::Acquire) {
                        let mic = f32::from_bits(mic_level.load(Ordering::Relaxed));
                        let loopback = f32::from_bits(loopback_level.load(Ordering::Relaxed));
                        fire(&emit, DomainEvent::Level { mic_rms: mic, loopback_rms: loopback });
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
            .ok()
    };

    // 事件循环：轮询各流（出错时先收尾再返回，保证录音完成）
    let mut tick_err: Option<anyhow::Error> = None;
    let mut last_stall_check = std::time::Instant::now();
    let mut last_plugin_idle_poll = std::time::Instant::now();
    let mut was_paused = false;
    let mut poll_cursor = RoundRobin::default();
    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        match rx_stop.try_recv() {
            Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
            Err(mpsc::TryRecvError::Empty) => {}
        }

        // 真正的尾部超时：即使用户说完后一直静音，也会把不足
        // batch_size 的要点任务交给后台执行器，不再依赖下一段转写。
        if last_plugin_idle_poll.elapsed() >= Duration::from_millis(250) {
            for plugin in cfg.hooks.observers() {
                if plugin.idle_trigger_due() {
                    let idle = TranscriptSegment { id: None,
                        speaker_id: 0,
                        speaker_label: "系统".into(),
                        speaker_attribution: None,
                        text: String::new(),
                        is_partial: false,
                        ts_ms: 0,
                        duration_ms: 0,
                        rms: 0.0,
                    };
                    if !plugin_handle.submit(plugin.clone(), cfg.plugin_ctx.clone(), emit.clone(), idle) {
                        plugin.idle_trigger_rejected();
                    }
                }
            }
            last_plugin_idle_poll = std::time::Instant::now();
        }

        let paused = cfg.runtime.paused.load(Ordering::Acquire);
        if paused != was_paused {
            if paused {
                for w in workers.iter_mut() {
                    w.pause(&emit);
                }
                fire(&emit, DomainEvent::Status {
                    stage: StatusStage::Paused,
                    message: "已暂停".into(),
                });
            } else {
                fire(&emit, DomainEvent::Status {
                    stage: StatusStage::Recording,
                    message: "监听中…".into(),
                });
            }
            was_paused = paused;
        }
        if paused {
            for w in workers.iter_mut() {
                w.drain_paused();
            }
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        // 采集断流巡检：每秒看一次。采集停了 → 设备侧问题；采集在推而这里迟迟
        // 没轮到 → 是消费端（ASR 推理）卡住。两者界面表现一样，日志必须分得开。
        if last_stall_check.elapsed() >= Duration::from_secs(1) {
            for worker in workers.iter_mut() {
                let idle_ms = worker.since_last_capture_ms();
                match worker.recover_capture() {
                    CaptureRecover::Restored => {
                        log::info!(
                            "流[{}] 麦克风已重新打开（断流 {}ms），仍是这一场监听",
                            worker.speaker_label,
                            idle_ms.unwrap_or(0)
                        );
                    }
                    CaptureRecover::Failed | CaptureRecover::Backoff => {}
                    CaptureRecover::Idle => {
                        if let Some(idle_ms) = idle_ms {
                            if idle_ms >= CAPTURE_STALL_WARN_MS {
                                log::warn!(
                                    "流[{}] 采集断流 {}ms（设备侧无数据，非 ASR 阻塞）",
                                    worker.speaker_label,
                                    idle_ms
                                );
                            }
                        }
                    }
                }
            }
            last_stall_check = std::time::Instant::now();
        }

        let mut any_alive = false;
        let mut processed_any = false;
        let worker_count = workers.len();
        for offset in 0..worker_count {
            // 每轮换一个起始流，避免固定让 user 流优先于 client 流。
            let index = poll_cursor.index(offset, worker_count);
            let worker = &mut workers[index];
            if worker.done {
                continue;
            }
            any_alive = true;
            let tick_started = std::time::Instant::now();
            let tick_result = worker.tick(&emit);
            let tick_ms = tick_started.elapsed().as_millis() as u64;
            if tick_ms >= LOOP_BLOCK_WARN_MS {
                // 事件循环是单线程的：这段时间里电平之外的一切都停了，
                // 采集队列同时在堆积（512 帧 ≈ 51s，超了就丢帧丢语音）。
                log::warn!(
                    "事件循环被流[{}] 阻塞 {}ms（采集队列在此期间持续堆积）",
                    worker.speaker_label,
                    tick_ms
                );
            }
            match tick_result {
                Ok(processed) => processed_any |= processed,
                Err(e) => {
                    tick_err = Some(e);
                    break;
                }
            }
        }
        poll_cursor.advance(worker_count);
        if tick_err.is_some() || !any_alive {
            break;
        }
        if !processed_any {
            // 所有输入暂时为空时让出 CPU；不再由每个流各阻塞 50ms。
            std::thread::park_timeout(Duration::from_millis(2));
        }
    }

    // 电平线程先停：它还在往 emit 上推事件，收尾期间没必要再推
    level_stop.store(true, Ordering::Relaxed);
    if let Some(t) = level_thread {
        if !join_owned_with_timeout(t, Duration::from_millis(500)) {
            log::warn!("电平推送线程未在 500ms 内退出，放弃等待");
        }
    }

    for w in workers.iter_mut() {
        w.shutdown(&emit);
    }
    plugin_executor.shutdown(!cancel.load(Ordering::Relaxed), PLUGIN_RUN_TIMEOUT + Duration::from_secs(1));
    if !cancel.load(Ordering::Relaxed) {
        // executor 已 drain，没有并发 LLM 任务；此时安全整理不足一批的尾段。
        cfg.hooks.flush_key_points_remaining(&cfg.plugin_ctx, &|ev| emit(ev));
    }
    // 会话统计事件（每条流一条）：质量评估 / 历史回溯的基础数据
    for w in &workers {
        let StreamStatisticsSnapshot {
            total_ms,
            speech_ms,
            final_segments,
            samples,
            avg_rms,
            max_rms,
            non_speech_avg_rms,
            words,
            questions,
        } = w.statistics.snapshot(w.clock.sample_rate());
        let (vad_threshold, ..) = cfg.vad.effective();
        fire(&emit, DomainEvent::SessionStats {
            speaker_label: w.speaker_label.clone(),
            total_ms,
            speech_ms,
            final_segments,
            samples,
            avg_rms,
            max_rms,
            non_speech_avg_rms,
            recording: w.recording_path.as_ref().map(|p| p.display().to_string()),
            vad_preset: format!("{:?}", cfg.vad.preset).to_lowercase(),
            vad_threshold,
            words,
            questions,
        });
        log::info!(
            "会话统计[{}] total={}ms speech={}ms({:.0}%) segs={} avg_rms={:.4} max_rms={:.4} 背景噪音={:.4} words={} questions={} recording={:?}",
            w.speaker_label,
            total_ms,
            speech_ms,
            if total_ms > 0 { speech_ms as f64 / total_ms as f64 * 100.0 } else { 0.0 },
            final_segments,
            avg_rms,
            max_rms,
            non_speech_avg_rms,
            words,
            questions,
            w.recording_path,
        );
    }
    fire(&emit, DomainEvent::Status {
        stage: StatusStage::Idle,
        message: "已停止".into(),
    });
    if let Some(e) = tick_err {
        return Err(e);
    }
    Ok(())
}

/// 构造 final 段回调：骨架同步发，最终（LLM）交给会话级有界执行器。
pub(crate) fn make_on_final(
    cfg: &LivePipelineConfig,
    emit: &EventSink,
    executor: plugin_executor::PluginExecutorHandle,
) -> Arc<dyn Fn(&TranscriptSegment) + Send + Sync> {
    let cfg = cfg.clone();
    let emit = emit.clone();
    Arc::new(move |seg: &TranscriptSegment| {
        // 唯一来源：注册表。阶段 5 之前这里还要 chain 上 cfg.plugins
        // （service.rs 手工装配的 term/translator/brief），那条路已删除。
        for plugin in cfg.hooks.observers() {
            if seg.is_partial && !plugin.accepts_speculative() {
                continue;
            }
            if !plugin.should_trigger(seg) {
                continue;
            }
            log::debug!("插件[{}] 触发: 段=[{}] {}", plugin.name(), seg.speaker_label, seg.text.chars().take(60).collect::<String>());
            // 骨架（本地即时，无 HTTP）
            for skel in plugin.skeleton(seg) {
                emit(skel);
            }
            let submitted = executor.submit(plugin.clone(), cfg.plugin_ctx.clone(), emit.clone(), seg.clone());
            if !submitted {
                // 慢任务被丢弃（队列满/已停止）。`run` 不会被调用，插件得在这里
                // 自己撤销骨架，否则界面永远停在"识别中…"这类中间态。
                for ev in plugin.submit_rejected(seg) {
                    emit(ev);
                }
            }
        }
    })
}
