//! 密钥出口策略与打码，以及给前端的配置 JSON。

use super::*;

/// 密钥出口策略：本机 IPC 明文，跨网络打码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretPolicy {
    /// 明文返回。桌面端 IPC：同进程同用户，设置页本来就要把 key 显示在输入框里。
    Reveal,
    /// 打码返回。headless 的 `/api/config` 在未设 token 时匿名可读，
    /// 明文吐 key 等于把凭据挂在端口上。
    Mask,
}

/// 密钥掩码：`sk-••••••••cdef`；空值返回空串（前端据此区分「未配置」）。
///
/// 掩码必须稳定且可原样写回：[`apply_updates`] 把「与当前值掩码相同的提交」
/// 视作未修改，设置页因此不需要知道自己拿到的是掩码还是真值。
pub fn mask_secret(secret: &str) -> String {
    let s = secret.trim();
    if s.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    // 太短的密钥露头露尾就等于露全部。
    if chars.len() <= 8 {
        return "••••••••".to_string();
    }
    let head: String = chars[..3].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}••••••••{tail}")
}

/// 提交值是否就是 `stored` 的掩码 —— 即用户没有修改这个字段。
pub fn is_secret_mask(submitted: &str, stored: &str) -> bool {
    !stored.trim().is_empty() && submitted == mask_secret(stored)
}

/// 密钥写入：掩码原样回传 = 保持原值；其余一律采用提交值（空串 = 主动清空）。
pub(crate) fn apply_secret(stored: &mut String, submitted: &str) {
    if !is_secret_mask(submitted, stored) {
        *stored = submitted.trim().to_string();
    }
}

/// 密钥读入（设置页「检查」按钮）：空或掩码 → 回落到已存的值。
pub fn resolve_secret_input(submitted: Option<&str>, stored: &str) -> String {
    match submitted {
        Some(v) if !v.trim().is_empty() && !is_secret_mask(v, stored) => v.trim().to_string(),
        _ => stored.to_string(),
    }
}

/// 设置页看到的配置快照：整份 `Config` + `plugins` 换成生效配置。
///
/// 整份序列化是刻意的 —— 手挑字段的版本每加一个配置段就会漏一个。`plugins`
/// 单独替换：通用表里只有用户显式写过的插件，默认值归插件所有，宿主在出口处
/// 替前端补齐；`notes` 不是插件配置，保持具名。
pub fn ui_config_json(
    config: &Config,
    plugins: serde_json::Map<String, serde_json::Value>,
    secrets: SecretPolicy,
) -> serde_json::Value {
    let mut value = serde_json::to_value(config).unwrap_or(serde_json::Value::Null);
    let Some(obj) = value.as_object_mut() else {
        return value;
    };
    let mut plugins = plugins;
    plugins.insert(
        "notes".into(),
        serde_json::json!({ "template": config.plugins.notes.template }),
    );
    obj.insert("plugins".into(), serde_json::Value::Object(plugins));
    if secrets == SecretPolicy::Mask {
        mask_config_secrets(obj);
    }
    value
}

/// 打码 LLM `api_key` / 阿里云 AccessKey Secret / server token。
///
/// AccessKey ID 与 AppKey 是标识不是凭据（单独签不出 token），保持明文 ——
/// 设置页要显示它们，「检查」按钮也要拿它们去验签。
pub(crate) fn mask_config_secrets(obj: &mut serde_json::Map<String, serde_json::Value>) {
    fn mask_in_place(field: Option<&mut serde_json::Value>) {
        if let Some(v) = field {
            *v = serde_json::Value::String(mask_secret(v.as_str().unwrap_or_default()));
        }
    }
    if let Some(providers) = obj
        .get_mut("llm")
        .and_then(|llm| llm.get_mut("providers"))
        .and_then(|p| p.as_object_mut())
    {
        for provider in providers.values_mut() {
            mask_in_place(provider.get_mut("api_key"));
        }
    }
    mask_in_place(obj.get_mut("asr").and_then(|a| a.get_mut("aliyun_access_key_secret")));
    mask_in_place(obj.get_mut("server").and_then(|s| s.get_mut("token")));
}
