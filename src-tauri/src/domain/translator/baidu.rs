// src-tauri/src/domain/translator/baidu.rs
// 百度翻译 API（中文优化，通用版免费 5万字符/月，高级版 100万/月）
// API 文档：https://fanyi-api.baidu.com/doc/21

use async_trait::async_trait;
use md5::{Digest, Md5};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Instant;

use super::{TranslateOptions, TranslationProvider};
use crate::error::AppError;
use crate::infra::http_client::HttpClient;
use crate::types::{ProviderInfo, TranslationResult};

const BAIDU_API: &str = "https://fanyi-api.baidu.com/api/trans/vip/translate";

pub struct BaiduProvider {
    http_client: Arc<HttpClient>,
    app_id: String,
    secret_key: String,
}

impl BaiduProvider {
    pub fn new(http_client: Arc<HttpClient>, app_id: String, secret_key: String) -> Self {
        BaiduProvider {
            http_client,
            app_id,
            secret_key,
        }
    }

    fn to_baidu_lang(lang: &str) -> &str {
        match lang {
            "zh" => "zh",
            "zh-tw" => "cht",
            "en" => "en",
            "ja" => "jp",
            "ko" => "kor",
            "fr" => "fra",
            "de" => "de",
            "es" => "spa",
            "ru" => "ru",
            "pt" => "pt",
            "it" => "it",
            "ar" => "ara",
            other => other,
        }
    }

    fn md5_sign(s: &str) -> String {
        let mut h = Md5::new();
        h.update(s.as_bytes());
        format!("{:x}", h.finalize())
    }

    /// 组装请求参数（纯函数，便于测试可选术语库开关与显式源语言）。
    fn build_params<'a>(
        text: &'a str,
        from: &'a str,
        target: &'a str,
        app_id: &'a str,
        salt: &'a str,
        sign: &'a str,
        use_term_base: bool,
    ) -> Vec<(&'a str, &'a str)> {
        let mut params = vec![
            ("q", text),
            ("from", from),
            ("to", target),
            ("appid", app_id),
            ("salt", salt),
            ("sign", sign),
        ];
        if use_term_base {
            // 官方接入文档：开通「我的术语库」后加 needIntervene=1 生效
            params.push(("needIntervene", "1"));
        }
        params
    }
}

#[derive(Deserialize)]
struct BaiduResponse {
    from: Option<String>,
    trans_result: Option<Vec<BaiduTransItem>>,
    error_code: Option<String>,
    error_msg: Option<String>,
}

#[derive(Deserialize)]
struct BaiduTransItem {
    dst: String,
}

/// 百度通用翻译错误码 → 统一错误分类。
///
/// 关键区分（官方错误码表）：
/// - 54004 = 账户余额不足 → Quota（长冷却，允许切源），不是 RateLimit；
/// - 58001 = 语言方向不支持 → Permanent（换源也未必支持，且不该熔断百度）；
/// - 52003/54001/58000/90107 = 鉴权/IP 白名单问题 → Auth；
/// - 54003/54005 = 频率受限 → RateLimit。
fn map_baidu_error(code: &str, message: &str) -> AppError {
    match code {
        "52001" => AppError::Timeout { timeout_secs: 5 },
        "52002" => AppError::NetworkError("百度翻译系统错误".into()),
        "52003" | "54001" | "58000" | "90107" => AppError::AuthError {
            provider: "baidu".into(),
        },
        "54004" => AppError::QuotaExhausted {
            provider: "baidu".into(),
        },
        "54003" | "54005" => AppError::RateLimit {
            provider: "baidu".into(),
            retry_after_secs: None,
        },
        "54000" | "58001" => AppError::ProviderRejected {
            provider: "baidu".into(),
            status: 400,
        },
        // 服务被关闭/未开通：需要用户在控制台处理，按鉴权失败走长冷却。
        "58002" => AppError::AuthError {
            provider: "baidu".into(),
        },
        _ => AppError::NetworkError(format!("百度翻译错误 {}: {}", code, message)),
    }
}

#[async_trait]
impl TranslationProvider for BaiduProvider {
    async fn translate(
        &self,
        text: &str,
        target_lang: &str,
    ) -> Result<TranslationResult, AppError> {
        self.translate_with_options(text, target_lang, &TranslateOptions::default())
            .await
    }

    /// 百度通用接口的术语库是控制台维护的「我的术语库」，API 只有一个
    /// `needIntervene=1` 开关。开关状态下发前不改变任何其它请求形态。
    async fn translate_with_options(
        &self,
        text: &str,
        target_lang: &str,
        options: &TranslateOptions,
    ) -> Result<TranslationResult, AppError> {
        if self.app_id.is_empty() || self.secret_key.is_empty() {
            return Err(AppError::AuthError {
                provider: "baidu".into(),
            });
        }

        let start = Instant::now();
        let target = Self::to_baidu_lang(target_lang);
        // 显式源语言此前被静默丢弃（校验了、进了缓存作用域键、请求仍发
        // auto）：设置页选了源语言就必须下发，否则译错语言且缓存键与
        // 实际请求行为脱节
        let from = options
            .source_lang
            .as_deref()
            .map(Self::to_baidu_lang)
            .unwrap_or("auto");

        // 百度签名：MD5(appid + q + salt + secret_key)
        let salt = format!(
            "{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        );
        let sign_str = format!("{}{}{}{}", self.app_id, text, salt, self.secret_key);
        let sign = Self::md5_sign(&sign_str);

        let params = Self::build_params(
            text,
            from,
            target,
            &self.app_id,
            &salt,
            &sign,
            options.baidu_use_term_base,
        );

        let response = self
            .http_client
            .client()
            .get(BAIDU_API)
            .query(&params)
            .send()
            .await
            .map_err(AppError::from)?;

        let duration_ms = start.elapsed().as_millis() as u64;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(super::http_status_error("baidu", status, body));
        }

        let resp: BaiduResponse = response
            .json()
            .await
            .map_err(|e| AppError::NetworkError(format!("百度翻译响应解析失败: {}", e)))?;

        if let Some(code) = resp.error_code {
            return Err(map_baidu_error(
                &code,
                resp.error_msg.as_deref().unwrap_or_default(),
            ));
        }

        let items = resp
            .trans_result
            .ok_or_else(|| AppError::NetworkError("百度翻译返回空结果".into()))?;

        let translated: String = items
            .iter()
            .map(|i| i.dst.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let detected = resp.from.unwrap_or_else(|| "auto".to_string());

        // 百度的语言代码和我们的不同，做反向映射
        let detected_norm = match detected.as_str() {
            "zh" => "zh",
            "cht" => "zh-tw",
            "jp" => "ja",
            "kor" => "ko",
            "fra" => "fr",
            "spa" => "es",
            "ara" => "ar",
            other => other,
        }
        .to_string();

        let target_lower = target_lang.to_lowercase();
        if detected_norm == target_lower
            || (detected_norm.starts_with("zh") && target_lower.starts_with("zh"))
        {
            return Err(AppError::SameLanguage {
                lang: detected_norm,
            });
        }

        Ok(TranslationResult {
            source_text: text.to_string(),
            translated_text: translated,
            detected_source_lang: detected_norm,
            target_lang: target_lang.to_string(),
            provider: "baidu".to_string(),
            duration_ms,
            truncated: false,
        })
    }

    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: "baidu".to_string(),
            name: "百度翻译".to_string(),
            requires_api_key: true,
            is_available: !self.app_id.is_empty() && !self.secret_key.is_empty(),
        }
    }

    /// 校验凭证：提交一次极短的测试翻译（QT-005）。
    ///
    /// 百度翻译没有独立的认证/用量查询端点，唯一的校验方式就是一次真实
    /// 翻译请求 —— 它会计入当月字符额度（本例约 5 个字符）。
    /// `validation_uses_translation` 默认返回 true 与此对应，设置页据此
    /// 向用户如实说明。
    async fn validate_credentials(&self) -> Result<bool, AppError> {
        if self.app_id.is_empty() || self.secret_key.is_empty() {
            return Ok(false);
        }
        match self.translate("hello", "zh").await {
            Ok(_) => Ok(true),
            Err(AppError::AuthError { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 术语库开关只增加 needIntervene=1，不改变既有参数集合。
    #[test]
    fn term_base_switch_only_adds_need_intervene() {
        let base = BaiduProvider::build_params("hello", "auto", "ZH", "app", "1", "sign", false);
        assert!(!base.iter().any(|(k, _)| *k == "needIntervene"));
        assert_eq!(base.len(), 6, "默认请求形状保持不变");

        let with_terms =
            BaiduProvider::build_params("hello", "auto", "ZH", "app", "1", "sign", true);
        assert_eq!(with_terms.len(), base.len() + 1);
        assert!(
            with_terms
                .iter()
                .any(|(k, v)| *k == "needIntervene" && *v == "1"),
            "开启后必须下发 needIntervene=1"
        );
        for (key, value) in &base {
            assert!(
                with_terms.iter().any(|(k, v)| k == key && v == value),
                "既有参数 {} 不应被改动",
                key
            );
        }
    }

    /// 显式源语言映射到百度源码并作为 from 下发（此前恒发 auto，被静默
    /// 丢弃）。
    #[test]
    fn explicit_source_lang_is_mapped_and_sent() {
        // 映射层：应用内代码 → 百度源码
        assert_eq!(BaiduProvider::to_baidu_lang("ja"), "jp");
        // 下发层：build_params 收到的就是映射后的值
        let params = BaiduProvider::build_params("hello", "jp", "ZH", "app", "1", "sign", false);
        assert!(
            params.iter().any(|(k, v)| *k == "from" && *v == "jp"),
            "映射后的显式源语言必须作为 from 下发"
        );
        let auto = BaiduProvider::build_params("hello", "auto", "ZH", "app", "1", "sign", false);
        assert!(auto.iter().any(|(k, v)| *k == "from" && *v == "auto"));
    }

    #[test]
    fn baidu_error_codes_are_classified_by_business_meaning() {
        use crate::domain::translator::error_class::{classify, ErrorClass};

        let quota = map_baidu_error("54004", "账户余额不足");
        assert_eq!(quota.error_code(), "QUOTA_EXHAUSTED");
        assert_eq!(classify(&quota), ErrorClass::Quota);

        let auth = map_baidu_error("90107", "auth failed");
        assert_eq!(classify(&auth), ErrorClass::Auth);

        let rate = map_baidu_error("54003", "frequency limit");
        assert_eq!(classify(&rate), ErrorClass::RateLimit);
        let long_rate = map_baidu_error("54005", "long query frequency");
        assert_eq!(classify(&long_rate), ErrorClass::RateLimit);

        let unsupported = map_baidu_error("58001", "language direction not supported");
        assert_eq!(classify(&unsupported), ErrorClass::Permanent);
    }
}
