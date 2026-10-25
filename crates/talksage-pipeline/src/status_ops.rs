//! 设置页和诊断用的探测：GPU 加速后端、ASR 路由、本机评测报告，以及 LLM / 阿里云连通性检查。

use crate::session_ops::OpError;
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

    /// 没有监听时当场讲解一个知识点：直接问 LLM，并把结果作为一条 `Term` 事件交给 `emit`，
    /// 让界面和监听中看到同一种事件。监听中的讲解走会话事件通道（顺带入库），由载体
    /// 在持有会话锁时调用 `RunningListen::explain_term`，不经过这里。
    pub fn explain_term_standalone(
        &self,
        term: &str,
        emit: impl FnOnce(talksage_core::DomainEvent),
    ) -> Result<String, OpError> {
        let llm = Self::build_llm(self.config())
            .ok_or_else(|| OpError::NotConfigured("LLM 未配置（请在设置→LLM 填写 API Key）".into()))?;
        let content = talksage_plugins::term_explainer::lookup_term(llm.as_ref(), term, "")
            .map_err(|e| OpError::Internal(e.to_string()))?;
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        emit(talksage_core::DomainEvent::Term {
            result_id: format!("term-manual-{millis}"),
            status: talksage_core::ResultStatus::Final,
            content: content.clone(),
        });
        Ok(content)
    }

    /// 验证 LLM 连接（设置页「检查」按钮）。
    ///
    /// 各参数是表单里尚未保存的覆盖值；留空或是掩码时回落到配置里已保存的值。
    /// `provider` 缺省用默认 provider。不写配置。会发网络请求，调用方要放在阻塞线程上。
    pub fn test_llm(
        &self,
        provider: Option<&str>,
        base_url: Option<&str>,
        model: Option<&str>,
        api_key: Option<&str>,
    ) -> Result<(), OpError> {
        let snapshot = self.config().snapshot();
        let provider = provider.map(str::to_string).unwrap_or_else(|| snapshot.llm.default.clone());
        let cfg = snapshot
            .llm
            .providers
            .get(&provider)
            .ok_or_else(|| OpError::Invalid(format!("未知 provider: {provider}")))?;
        let llm = talksage_llm::OpenAICompatProvider::new(
            talksage_config::resolve_secret_input(api_key, &cfg.api_key),
            model.map(str::to_string).unwrap_or_else(|| cfg.model.clone()),
            base_url
                .map(str::to_string)
                .unwrap_or_else(|| cfg.base_url.clone().unwrap_or_else(|| "https://api.deepseek.com/v1".to_string())),
        )
        .with_proxy(snapshot.network.proxy_url().map(str::to_string));
        llm.test_connection().map_err(|e| OpError::Invalid(format!("LLM 检查失败: {e}")))
    }

    /// 验证阿里云 ASR 凭据（设置页「检查」按钮）：向 NLS 请求一个 AccessToken。
    /// 覆盖值规则同 [`Self::test_llm`]。成功返回 token 有效期。
    pub async fn test_aliyun_asr(
        &self,
        access_key_id: Option<&str>,
        access_key_secret: Option<&str>,
        app_key: Option<&str>,
    ) -> Result<serde_json::Value, OpError> {
        let cfg = self.config().snapshot();
        let key_id = access_key_id.map(str::to_string).unwrap_or_else(|| cfg.asr.aliyun_access_key_id.clone());
        // 设置页拿到的可能是掩码：原样提交 = 用已保存的密钥去验签。
        let key_secret = talksage_config::resolve_secret_input(access_key_secret, &cfg.asr.aliyun_access_key_secret);
        let app_key = app_key.map(str::to_string).unwrap_or_else(|| cfg.asr.aliyun_app_key.clone());
        if key_id.trim().is_empty() || key_secret.trim().is_empty() {
            return Err(OpError::Invalid("请先填写 AccessKey ID 和 AccessKey Secret".into()));
        }
        let expire = talksage_asr::aliyun::verify_aliyun_credentials(key_id.trim(), key_secret.trim())
            .await
            .map_err(|e| OpError::Invalid(format!("阿里云 ASR 验证失败: {e}")))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let valid_for = expire.saturating_sub(now);
        log::info!("阿里云 ASR 凭据验证通过: token 有效期剩余 {valid_for}s app_key={app_key}");
        Ok(serde_json::json!({
            "ok": true,
            "expire_at": expire,
            "valid_for_secs": valid_for,
            "app_key": app_key,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use talksage_asr::EnginePool;
    use talksage_config::{Config, ConfigManager};

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn service(config: Config) -> TalkSageService {
        let dir = std::env::temp_dir().join(format!(
            "talksage-status-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TalkSageService::new(Arc::new(ConfigManager::from_config(config, dir)), None, EnginePool::new())
    }

    fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(f)
    }

    #[test]
    fn test_llm_rejects_unknown_provider() {
        let err = service(Config::default()).test_llm(Some("no-such-provider"), None, None, None).unwrap_err();
        assert!(matches!(err, OpError::Invalid(_)));
        assert!(err.to_string().contains("no-such-provider"));
    }

    #[test]
    fn test_aliyun_requires_both_access_keys() {
        let svc = service(Config::default());
        let err = block_on(svc.test_aliyun_asr(Some("id-only"), Some(""), None)).unwrap_err();
        assert!(matches!(err, OpError::Invalid(_)));
        assert!(err.to_string().contains("AccessKey"));
    }

    #[test]
    fn standalone_term_explanation_without_llm_is_not_configured_and_emits_nothing() {
        let mut emitted = false;
        let err = service(Config::default())
            .explain_term_standalone("WebRTC", |_| emitted = true)
            .unwrap_err();
        assert!(matches!(err, OpError::NotConfigured(_)));
        assert!(!emitted);
    }
}
