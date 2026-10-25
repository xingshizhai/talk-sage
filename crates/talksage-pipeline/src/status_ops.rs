//! 设置页和诊断用的只读状态：GPU 加速后端、ASR 路由、本机评测报告。

use crate::TalkSageService;

impl TalkSageService {
    /// GPU 加速后端探测，以及当前配置下 ASR 实际会走的路由。
    ///
    /// 路由不可用时 `route_error` 带原因，同时记一条 warn 日志，便于排查
    /// 「设置页显示可用但监听失败」。
    pub fn gpu_status(&self) -> serde_json::Value {
        let gpu = talksage_asr::GpuBackend::detect();
        let cfg = self.config().snapshot();
        let route = talksage_asr::resolve_asr_route(
            &cfg.asr.asr_mode,
            &cfg.asr.backend,
            gpu,
            talksage_asr::CloudCredentials {
                access_key_id: &cfg.asr.aliyun_access_key_id,
                access_key_secret: &cfg.asr.aliyun_access_key_secret,
                app_key: &cfg.asr.aliyun_app_key,
            },
        );
        let route_error = route.as_ref().err().map(ToString::to_string);
        if let Some(error) = &route_error {
            log::warn!(
                "ASR 运行状态不可用: physical_gpu={} runtime_backend={} mode={} configured_backend={} error={} note={}",
                talksage_asr::GpuBackend::hardware_candidate(),
                gpu.display_name(),
                cfg.asr.asr_mode,
                cfg.asr.backend,
                error,
                talksage_asr::GpuBackend::availability_note(),
            );
        } else {
            log::info!(
                "ASR 运行状态: physical_gpu={} runtime_backend={} accelerated={} route={} note={}",
                talksage_asr::GpuBackend::hardware_candidate(),
                gpu.display_name(),
                gpu.is_accelerated(),
                route.as_ref().map(|r| r.display_name()).unwrap_or("unknown"),
                talksage_asr::GpuBackend::availability_note(),
            );
        }
        serde_json::json!({
            "backend": gpu.provider_str(),
            "display_name": gpu.display_name(),
            "hardware_candidate": talksage_asr::GpuBackend::hardware_candidate(),
            "availability_note": talksage_asr::GpuBackend::availability_note(),
            "is_accelerated": gpu.is_accelerated(),
            "effective_route": route.as_ref().ok().map(|r| r.display_name()),
            "route_error": route_error,
        })
    }

    /// 最新一次 `talksage bench --save-report` 的报告（按引擎索引）；没有或损坏时返回 `{}`。
    pub fn asr_bench_report(&self) -> serde_json::Value {
        let path = self.config().data_dir().join("bench").join("latest.json");
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .unwrap_or_else(|| serde_json::json!({}))
    }
}
