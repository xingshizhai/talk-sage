//! ASR 模型管理：目录、下载、取消、删除。
//!
//! 下载注册表归 [`TalkSageService`]，Tauri 和 HTTP 共用。载体只决定下载任务在哪个
//! 线程跑、`ModelProgress` 事件发往哪里，以及是否等待结果。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use talksage_asr::EngineKind;
use talksage_core::DomainEvent;

use crate::session_ops::OpError;
use crate::TalkSageService;

/// 进行中的下载：模型 id → 取消标志。
pub(crate) type DownloadRegistry = Mutex<HashMap<String, Arc<AtomicBool>>>;

/// 标点恢复模型不在 `EngineKind` 里，用这个 id 单独处理。
const PUNCT_ID: &str = "punct";

/// 进度事件出口。
pub type ProgressSink = Arc<dyn Fn(DomainEvent) + Send + Sync>;

/// [`TalkSageService::start_model_download`] 的结果。
pub enum ModelDownload {
    /// 模型已在本机，无需下载（目前只有标点模型会走到这里）。
    AlreadyInstalled,
    /// 已登记取消标志，调用方在合适的线程上 [`ModelDownloadJob::run`]。
    Started(ModelDownloadJob),
}

/// 一次已登记的下载。必须在阻塞线程上执行；丢弃不执行会让注册表残留该模型，
/// 之后无法重新下载，所以载体拿到后总要调用 `run`。
pub struct ModelDownloadJob {
    engine: String,
    run: Box<dyn FnOnce() -> Result<(), String> + Send>,
}

impl ModelDownloadJob {
    /// 模型 id（`punct` 或引擎显示名）。
    pub fn engine(&self) -> &str {
        &self.engine
    }

    /// 执行下载并发出进度事件。成功和用户取消返回 `Ok`，失败返回错误文案。
    /// 无论结果如何，结束时都会从注册表移除。
    pub fn run(self) -> Result<(), String> {
        (self.run)()
    }
}

fn models_root(message: &str) -> Result<std::path::PathBuf, OpError> {
    TalkSageService::resolve_models_dir().ok_or_else(|| OpError::Invalid(message.into()))
}

impl TalkSageService {
    /// ASR 模型目录：包含未安装模型，前端据此禁用选项并展示速度取舍。
    pub fn list_models(&self) -> Vec<serde_json::Value> {
        let root = Self::resolve_models_dir();
        let mut models: Vec<serde_json::Value> = EngineKind::ALL
            .iter()
            .map(|&kind| {
                let p = kind.profile();
                serde_json::json!({
                    "id": kind.display_name(),
                    "label": p.label,
                    "languages": p.languages,
                    "streaming": p.streaming,
                    "speed": p.speed,
                    "description": p.description,
                    "selectable": p.selectable,
                    "cost": p.cost,
                    "installed": root.as_ref().is_some_and(|r| kind.is_available(r)),
                    "size_mb": root.as_ref().map(|r| talksage_asr::models::installed_size_mb(kind, r)).unwrap_or(0),
                    "download_size_mb": talksage_asr::models::download_size_mb(kind),
                    "downloading": root.as_ref().is_some_and(|r| talksage_asr::models::is_downloading(kind, r)),
                })
            })
            .collect();
        models.push(serde_json::json!({
            "id": PUNCT_ID,
            "label": "标点恢复模型",
            "languages": ["zh", "en"],
            "streaming": true,
            "speed": "fast",
            "description": "CT-Transformer 中英文标点预测，用于流式引擎语义分句",
            "selectable": false,
            "cost": "本地推理（仅电费）",
            "installed": root.as_ref().is_some_and(|r| talksage_asr::is_punct_model_installed(r)),
            "size_mb": 0,
            "download_size_mb": talksage_asr::punct_download_size_mb(),
            "downloading": false,
        }));
        models
    }

    /// 校验并登记一次模型下载。`listening` 为真时拒绝（下载会和正在用的模型抢文件）。
    pub fn start_model_download(
        &self,
        engine: &str,
        listening: bool,
        sink: ProgressSink,
    ) -> Result<ModelDownload, OpError> {
        let proxy = self.config().snapshot().network.proxy_url().map(str::to_string);
        log::info!("start_model_download: engine={engine} proxy={:?}", proxy.as_deref().unwrap_or("(直连)"));
        if engine == PUNCT_ID {
            let root = models_root("未找到 models/ 目录（可设 TALKSAGE_MODELS_DIR）")?;
            if talksage_asr::is_punct_model_installed(&root) {
                return Ok(ModelDownload::AlreadyInstalled);
            }
            let cancel = self.register_download(PUNCT_ID)?;
            let registry = self.downloads.clone();
            log::info!("模型下载任务已提交: engine=punct root={}", root.display());
            let run = move || {
                let emit = |stage: &str, percent: u32, message: &str| {
                    sink(DomainEvent::ModelProgress {
                        engine: PUNCT_ID.into(),
                        stage: stage.into(),
                        percent,
                        message: message.into(),
                    })
                };
                emit("downloading", 0, "开始下载…");
                let result = talksage_asr::download_punct_model(&root, cancel.clone(), None, proxy.as_deref());
                let outcome = finish_download(PUNCT_ID, result, &emit);
                unregister(&registry, PUNCT_ID);
                outcome
            };
            return Ok(ModelDownload::Started(ModelDownloadJob { engine: PUNCT_ID.into(), run: Box::new(run) }));
        }

        let kind = EngineKind::from_name(engine).ok_or_else(|| OpError::Invalid(format!("未知引擎: {engine}")))?;
        if !kind.is_product_model() {
            return Err(OpError::Invalid(format!("旧模型 `{engine}` 已从产品模型管理移除")));
        }
        if listening {
            return Err(OpError::Conflict("请先停止监听再安装模型".into()));
        }
        let root = models_root("未找到 models/ 目录（可设 TALKSAGE_MODELS_DIR）")?;
        let engine_id = kind.display_name().to_string();
        let cancel = self.register_download(&engine_id)?;
        let registry = self.downloads.clone();
        log::info!("模型下载任务已提交: engine={engine_id} root={}", root.display());
        let id = engine_id.clone();
        let run = move || {
            let emit = |stage: &str, percent: u32, message: &str| {
                sink(DomainEvent::ModelProgress {
                    engine: id.clone(),
                    stage: stage.into(),
                    percent,
                    message: message.into(),
                })
            };
            emit("downloading", 0, "开始下载…");
            // CDN 不一定返回 Content-Length；用已知预估大小兜底，避免进度条永远停在 0%
            let fallback_bytes = talksage_asr::models::download_size_mb(kind) * 1024 * 1024;
            let progress_sink = sink.clone();
            let progress_id = id.clone();
            let progress = move |received: u64, total: u64| {
                let effective_total = if total > 0 { total } else { fallback_bytes };
                let percent = if effective_total > 0 {
                    ((received as f64 / effective_total as f64) * 100.0).min(99.0) as u32
                } else {
                    0
                };
                progress_sink(DomainEvent::ModelProgress {
                    engine: progress_id.clone(),
                    stage: "downloading".into(),
                    percent,
                    message: String::new(),
                });
            };
            let result = talksage_asr::models::download_engine(
                kind,
                &root,
                Some(&progress),
                Some(cancel.as_ref()),
                proxy.as_deref(),
            );
            let outcome = finish_download(&id, result, &emit);
            unregister(&registry, &id);
            outcome
        };
        Ok(ModelDownload::Started(ModelDownloadJob { engine: engine_id, run: Box::new(run) }))
    }

    /// 同一模型已在下载则拒绝；否则登记并返回取消标志。
    fn register_download(&self, id: &str) -> Result<Arc<AtomicBool>, OpError> {
        let mut registry = self.downloads.lock().unwrap_or_else(|e| e.into_inner());
        if registry.contains_key(id) {
            return Err(OpError::Conflict("该模型已在下载中".into()));
        }
        let flag = Arc::new(AtomicBool::new(false));
        registry.insert(id.to_string(), flag.clone());
        Ok(flag)
    }

    /// 取消正在进行的模型下载（置位取消标志；下载线程会尽快停止并清理临时文件）。
    pub fn cancel_model_download(&self, engine: &str) -> Result<(), OpError> {
        let registry = self.downloads.lock().unwrap_or_else(|e| e.into_inner());
        match registry.get(engine) {
            Some(flag) => {
                flag.store(true, Ordering::Relaxed);
                log::info!("模型下载收到取消请求: engine={engine}");
                Ok(())
            }
            None => Err(OpError::NotFound("该模型没有正在进行的下载".into())),
        }
    }

    /// 删除 ASR 引擎模型目录。`listening` 为真时拒绝。
    pub fn remove_model(&self, engine: &str, listening: bool) -> Result<(), OpError> {
        if engine == PUNCT_ID {
            let root = models_root("未找到 models/ 目录")?;
            return talksage_asr::remove_punct_model(&root).map_err(|e| OpError::Internal(format!("删除失败: {e}")));
        }
        let kind = EngineKind::from_name(engine).ok_or_else(|| OpError::Invalid(format!("未知引擎: {engine}")))?;
        if !kind.is_product_model() {
            return Err(OpError::Invalid(format!("旧模型 `{engine}` 已从产品模型管理移除")));
        }
        if listening {
            return Err(OpError::Conflict("请先停止监听再删除模型".into()));
        }
        let root = models_root("未找到 models/ 目录")?;
        talksage_asr::models::remove_engine(kind, &root).map_err(|e| OpError::Internal(format!("删除失败: {e}")))
    }
}

fn unregister(registry: &DownloadRegistry, id: &str) {
    if let Ok(mut registry) = registry.lock() {
        registry.remove(id);
    }
}

/// 把下载结果翻译成最终事件。用户主动取消发「已取消」而不是「失败」。
fn finish_download(
    id: &str,
    result: anyhow::Result<()>,
    emit: &dyn Fn(&str, u32, &str),
) -> Result<(), String> {
    match result {
        Ok(()) => {
            log::info!("模型下载任务完成: engine={id}");
            emit("done", 100, "安装完成");
            Ok(())
        }
        Err(e) if e.downcast_ref::<talksage_asr::models::DownloadCancelled>().is_some() => {
            log::info!("模型下载任务取消: engine={id}");
            emit("cancelled", 0, "已取消");
            Ok(())
        }
        Err(e) => {
            log::error!("模型下载任务失败: engine={id} error={e}");
            emit("error", 0, &e.to_string());
            Err(e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use talksage_asr::EnginePool;
    use talksage_config::{Config, ConfigManager};

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn service() -> TalkSageService {
        let dir = std::env::temp_dir().join(format!(
            "talksage-models-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TalkSageService::new(Arc::new(ConfigManager::from_config(Config::default(), dir)), None, EnginePool::new())
    }

    fn sink() -> ProgressSink {
        Arc::new(|_| {})
    }

    #[test]
    fn download_rejects_unknown_engine_and_listening() {
        let svc = service();
        assert!(matches!(
            svc.start_model_download("no-such-engine", false, sink()),
            Err(OpError::Invalid(_))
        ));
        let product = EngineKind::ALL.iter().find(|k| k.is_product_model()).unwrap();
        assert!(matches!(
            svc.start_model_download(product.display_name(), true, sink()),
            Err(OpError::Conflict(_))
        ));
        // 监听中也不能登记：注册表保持为空。
        assert!(svc.downloads.lock().unwrap().is_empty());
    }

    #[test]
    fn second_registration_of_the_same_model_conflicts_until_cancelled_and_released() {
        let svc = service();
        let flag = svc.register_download("m").unwrap();
        assert!(matches!(svc.register_download("m"), Err(OpError::Conflict(_))));
        svc.cancel_model_download("m").unwrap();
        assert!(flag.load(Ordering::Relaxed));
        unregister(&svc.downloads, "m");
        assert!(svc.register_download("m").is_ok());
    }

    #[test]
    fn cancel_without_a_download_is_not_found() {
        assert!(matches!(service().cancel_model_download("m"), Err(OpError::NotFound(_))));
    }

    #[test]
    fn remove_rejects_unknown_engine_and_listening() {
        let svc = service();
        assert!(matches!(svc.remove_model("no-such-engine", false), Err(OpError::Invalid(_))));
        let product = EngineKind::ALL.iter().find(|k| k.is_product_model()).unwrap();
        assert!(matches!(svc.remove_model(product.display_name(), true), Err(OpError::Conflict(_))));
    }

    #[test]
    fn model_list_ends_with_the_punct_model() {
        let models = service().list_models();
        assert_eq!(models.len(), EngineKind::ALL.len() + 1);
        assert_eq!(models.last().unwrap()["id"], "punct");
    }
}
