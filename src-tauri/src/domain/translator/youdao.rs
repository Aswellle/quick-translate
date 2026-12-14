// src-tauri/src/domain/translator/youdao.rs
// 有道智云翻译 API（备用，通用翻译）
// API 文档：https://ai.youdao.com/DOCSIRMA/html/trans/api/wbfy/index.html

use async_trait::async_trait;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

use super::{TranslateOptions, TranslationProvider};
use crate::error::AppError;
use crate::infra::http_client::HttpClient;
use crate::types::{ProviderInfo, TranslationResult};

const YOUDAO_API: &str = "https://openapi.youdao.com/api";

pub struct YoudaoProvider {
    http_client: Arc<HttpClient>,
    app_key: String,
    app_secret: String,
}

impl YoudaoProvider {
    pub fn new(http_client: Arc<HttpClient>, app_key: String, app_secret: String) -> Self {
        YoudaoProvider {
            http_client,
            app_key,
            app_secret,
        }
    }

    fn to_youdao_lang(lang: &str) -> &str {
        match lang {
            "zh" => "zh-CHS",
            "zh-tw" => "zh-CHT",
            "en" => "en",
            "ja" => "ja",
            "ko" => "ko",
            "fr" => "fr",
            "de" => "de",
            "es" => "es",
            "ru" => "ru",
            "pt" => "pt",
            "it" => "it",
            "ar" => "ar",
            other => other,
        }
    }

    /// 有道 HMAC-SHA256 签名
    fn sign(&self, input: &str, curtime: &str, salt: &str) -> String {
        // 截断规则：q.len() > 20 时用 q[:10] + len + q[-10:]
        let truncated = if input.chars().count() > 20 {
            let chars: Vec<char> = input.chars().collect();
            let len = chars.len();
            let head: String = chars[..10].iter().collect();
            let tail: String = chars[len - 10..].iter().collect();
            format!("{}{}{}", head, len, tail)
        } else {
            input.to_string()
        };

        let sign_str = format!(
            "{}{}{}{}{}",
            self.app_key, truncated, salt, curtime, self.app_secret
        );

        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(sign_str.as_bytes());
        hex::encode(h.finalize())
    }

    /// 组装请求参数（纯函数，便于测试可选 vocabId 与显式源语言）。
    /// 有道 v3 签名要求这些字段同场出现，参数个数是协议形状而非设计味道。
    #[allow(clippy::too_many_arguments)]
    fn build_params<'a>(
        text: &'a str,
        from: &'a str,
        target: &'a str,
        app_key: &'a str,
        salt: &'a str,
        sign: &'a str,
        curtime: &'a str,
        vocab_id: Option<&'a str>,
    ) -> Vec<(&'a str, &'a str)> {
        let mut params = vec![
            ("q", text),
            ("from", from),
            ("to", target),
            ("appKey", app_key),
            ("salt", salt),
            ("sign", sign),
            ("signType", "v3"),
            ("curtime", curtime),
        ];
        if let Some(vocab_id) = vocab_id {
            // 官方文档：用户指定的术语表 ID（控制台 vocab 的 out_id）
            params.push(("vocabId", vocab_id));
        }
        params
    }
}

#[derive(Deserialize)]
struct YoudaoResponse {
    #[serde(rename = "errorCode")]
    error_code: String,
    translation: Option<Vec<String>>,
    #[serde(rename = "l")]
    lang_pair: Option<String>,
}

/// 有道智云错误码 → 统一错误分类（官方错误码表）。
///
/// 旧实现把 101–104（缺参数/语种不支持/文本过长/服务不支持）当成鉴权失败，
/// 又把 207（应用密钥无效）当成限流 —— 前者会让用户被误导去改 Key，后者
/// 会在密钥错误时反复快速重试。401（欠费）也必须与 411/412（频率）分开。
fn map_youdao_error(code: &str) -> AppError {
    match code {
        // 欠费：长冷却，允许切到其他已配置的源
        "401" => AppError::QuotaExhausted {
            provider: "youdao".into(),
        },
        // 访问频率/长请求频率
        "411" | "412" => AppError::RateLimit {
            provider: "youdao".into(),
            retry_after_secs: None,
        },
        // 账号、密钥、IP 白名单、服务未开通/平台不匹配
        "109" | "110" | "111" | "112" | "202" | "203" | "205" | "206" | "207" => {
            AppError::AuthError {
                provider: "youdao".into(),
            }
        }
        // 缺参数、语种/服务不支持、文本过长、解密失败：请求本身的问题
        "101" | "102" | "103" | "104" | "105" | "106" | "107" | "108" | "113" | "114" | "201" => {
            AppError::ProviderRejected {
                provider: "youdao".into(),
                status: 400,
            }
        }
        // 服务端查询/内部异常：暂态
        "301" | "302" | "303" => {
            AppError::NetworkError(format!("有道翻译服务异常（错误码 {}）", code))
        }
        _ => AppError::NetworkError(format!("有道翻译错误 {}", code)),
    }
}

#[async_trait]
impl TranslationProvider for YoudaoProvider {
    async fn translate(
        &self,
        text: &str,
        target_lang: &str,
    ) -> Result<TranslationResult, AppError> {
        self.translate_with_options(text, target_lang, &TranslateOptions::default())
            .await
    }

    /// 有道智云的术语表是控制台上传的 vocab，API 通过 `vocabId` 引用。
    async fn translate_with_options(
        &self,
        text: &str,
        target_lang: &str,
        options: &TranslateOptions,
    ) -> Result<TranslationResult, AppError> {
        if self.app_key.is_empty() || self.app_secret.is_empty() {
            return Err(AppError::AuthError {
                provider: "youdao".into(),
            });
        }

        let start = Instant::now();
        let target = Self::to_youdao_lang(target_lang);
        // 显式源语言此前被静默丢弃：设置页选了源语言就必须下发（与缓存
        // 作用域键的 src= 维度承诺一致）
        let from = options
            .source_lang
            .as_deref()
            .map(Self::to_youdao_lang)
            .unwrap_or("auto");
        let salt = Uuid::new_v4().to_string();
        let curtime = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string();
        let sign = self.sign(text, &curtime, &salt);

        let vocab_id = options
            .youdao_vocab_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let params = Self::build_params(
            text,
            from,
            target,
            &self.app_key,
            &salt,
            &sign,
            &curtime,
            vocab_id,
        );

        let response = self
            .http_client
            .client()
            .post(YOUDAO_API)
            .form(&params)
            .send()
            .await
            .map_err(AppError::from)?;

        let duration_ms = start.elapsed().as_millis() as u64;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(super::http_status_error("youdao", status, body));
        }

        let resp: YoudaoResponse = response
            .json()
            .await
            .map_err(|e| AppError::NetworkError(format!("有道翻译响应解析失败: {}", e)))?;

        if resp.error_code != "0" {
            return Err(map_youdao_error(&resp.error_code));
        }

        let items = resp
            .translation
            .ok_or_else(|| AppError::NetworkError("有道翻译返回空结果".into()))?;
        let translated = items.join("\n");

        // 从 lang_pair 提取源语言，格式如 "en2zh-CHS"
        let detected = resp
            .lang_pair
            .as_deref()
            .and_then(|s| s.split('2').next())
            .unwrap_or("auto")
            .to_string();

        let detected_norm = match detected.as_str() {
            "zh-CHS" => "zh",
            "zh-CHT" => "zh-tw",
            other => other,
        }
        .to_string();

        let target_lower = target_lang.to_lowercase();
        if detected_norm == target_lower {
            return Err(AppError::SameLanguage {
                lang: detected_norm,
            });
        }

        Ok(TranslationResult {
            source_text: text.to_string(),
            translated_text: translated,
            detected_source_lang: detected_norm,
            target_lang: target_lang.to_string(),
            provider: "youdao".to_string(),
            duration_ms,
            truncated: false,
        })
    }

    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: "youdao".to_string(),
            name: "有道翻译".to_string(),
            requires_api_key: true,
            is_available: !self.app_key.is_empty() && !self.app_secret.is_empty(),
        }
    }

    /// 校验凭证：提交一次极短的测试翻译（QT-005）。
    ///
    /// 有道翻译没有独立的认证/用量查询端点，唯一的校验方式就是一次真实
    /// 翻译请求 —— 它会计入当月字符额度（本例约 5 个字符）。
    /// `validation_uses_translation` 默认返回 true 与此对应，设置页据此
    /// 向用户如实说明。
    async fn validate_credentials(&self) -> Result<bool, AppError> {
        if self.app_key.is_empty() || self.app_secret.is_empty() {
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

    #[test]
    fn vocab_id_is_sent_only_when_configured() {
        let base = YoudaoProvider::build_params(
            "hello", "auto", "zh-CHS", "key", "salt", "sign", "1", None,
        );
        assert!(!base.iter().any(|(k, _)| *k == "vocabId"));
        assert_eq!(base.len(), 8, "默认请求形状保持不变");

        let with_vocab = YoudaoProvider::build_params(
            "hello",
            "auto",
            "zh-CHS",
            "key",
            "salt",
            "sign",
            "1",
            Some("vocab-out-1"),
        );
        assert_eq!(with_vocab.len(), base.len() + 1);
        assert!(with_vocab
            .iter()
            .any(|(k, v)| *k == "vocabId" && *v == "vocab-out-1"));
    }

    /// 显式源语言映射到有道源码并作为 from 下发（此前恒发 auto，被静默
    /// 丢弃）。
    #[test]
    fn explicit_source_lang_is_mapped_and_sent() {
        // 映射层：应用内代码 → 有道源码
        assert_eq!(YoudaoProvider::to_youdao_lang("zh"), "zh-CHS");
        // 下发层：build_params 收到的就是映射后的值
        let params =
            YoudaoProvider::build_params("hello", "zh-CHS", "en", "key", "salt", "sign", "1", None);
        assert!(
            params.iter().any(|(k, v)| *k == "from" && *v == "zh-CHS"),
            "映射后的显式源语言必须作为 from 下发"
        );
        let auto =
            YoudaoProvider::build_params("hello", "auto", "en", "key", "salt", "sign", "1", None);
        assert!(auto.iter().any(|(k, v)| *k == "from" && *v == "auto"));
    }

    #[test]
    fn youdao_error_codes_are_classified_by_business_meaning() {
        use crate::domain::translator::error_class::{classify, ErrorClass};

        assert_eq!(classify(&map_youdao_error("207")), ErrorClass::Auth);
        assert_eq!(classify(&map_youdao_error("401")), ErrorClass::Quota);
        assert_eq!(classify(&map_youdao_error("411")), ErrorClass::RateLimit);
        assert_eq!(classify(&map_youdao_error("412")), ErrorClass::RateLimit);
        assert_eq!(classify(&map_youdao_error("103")), ErrorClass::Permanent);
        assert_eq!(classify(&map_youdao_error("303")), ErrorClass::Transient);
    }
}
