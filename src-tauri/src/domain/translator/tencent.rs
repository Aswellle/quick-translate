// src-tauri/src/domain/translator/tencent.rs
// 腾讯云机器翻译（TMT）
// API 文档：https://cloud.tencent.com/document/product/551/15619
// 免费额度：每月 500 万字符

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::{TranslateOptions, TranslationProvider};
use crate::error::AppError;
use crate::infra::http_client::HttpClient;
use crate::types::{ProviderInfo, TranslationResult};

const TENCENT_ENDPOINT: &str = "https://tmt.tencentcloudapi.com/";
const SERVICE: &str = "tmt";
const HOST: &str = "tmt.tencentcloudapi.com";
const VERSION: &str = "2018-03-21";
const ACTION: &str = "TextTranslate";

type HmacSha256 = Hmac<Sha256>;

pub struct TencentProvider {
    http_client: Arc<HttpClient>,
    secret_id: String,
    secret_key: String,
}

impl TencentProvider {
    pub fn new(http_client: Arc<HttpClient>, secret_id: String, secret_key: String) -> Self {
        TencentProvider {
            http_client,
            secret_id,
            secret_key,
        }
    }

    /// 腾讯云 TMT 的目标语言代码（QT-006）。
    ///
    /// 官方代码表（cloud.tencent.com/document/product/551）：zh 简体、
    /// **zh-TW 繁体**、jp 日语、**kr 韩语** —— 此前 zh-tw 被折叠进简体
    /// "zh"、韩语误用 "ko"，两者都会让腾讯源对繁体/韩语目标静默出错。
    fn to_tencent_lang(lang: &str) -> &str {
        match lang {
            "zh" => "zh",
            "zh-tw" => "zh-TW",
            "en" => "en",
            "ja" => "jp",
            "ko" => "kr",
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

    /// 显式源语言 → 腾讯源码（None = "auto"）。此前显式源语言被静默丢弃：
    /// 用户选了源语言，请求仍发 auto —— 与缓存作用域键（src= 维度）承诺
    /// 的行为脱节，译错语言。
    fn resolve_source(source: Option<&str>) -> &str {
        source.map(Self::to_tencent_lang).unwrap_or("auto")
    }

    /// 把配置里的逗号分隔术语库 ID 解析为列表（去空白、去空项、去重）。
    /// 非法/超长项直接忽略 —— 术语库 ID 由腾讯云生成，应用不做格式猜测。
    pub(crate) fn parse_term_repo_ids(raw: &str) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        raw.split(',')
            .map(str::trim)
            // 分号与 U+0001 是缓存作用域令牌/键的分隔符，ID 内出现会撞键
            .filter(|id| {
                !id.is_empty() && id.chars().count() <= 128 && !id.contains([';', '\u{1}'])
            })
            .filter(|id| seen.insert((*id).to_string()))
            .take(10)
            .map(str::to_string)
            .collect()
    }

    /// TC3-HMAC-SHA256 签名
    fn sign(&self, payload: &str, timestamp: u64) -> (String, String) {
        let date = {
            let secs = timestamp;
            let d = chrono_from_timestamp(secs);
            format!("{:04}-{:02}-{:02}", d.0, d.1, d.2)
        };

        // Step 1: 构建规范请求串
        let http_method = "POST";
        let canonical_uri = "/";
        let canonical_querystring = "";
        let canonical_headers = format!(
            "content-type:application/json\nhost:{}\nx-tc-action:{}\n",
            HOST,
            ACTION.to_lowercase()
        );
        let signed_headers = "content-type;host;x-tc-action";
        let hashed_payload = hex_sha256(payload.as_bytes());

        let canonical_request = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            http_method,
            canonical_uri,
            canonical_querystring,
            canonical_headers,
            signed_headers,
            hashed_payload
        );

        // Step 2: 构建待签字符串
        let credential_scope = format!("{}/{}/tc3_request", date, SERVICE);
        let hashed_request = hex_sha256(canonical_request.as_bytes());
        let string_to_sign = format!(
            "TC3-HMAC-SHA256\n{}\n{}\n{}",
            timestamp, credential_scope, hashed_request
        );

        // Step 3: 计算签名
        let secret_date = hmac_sha256(
            format!("TC3{}", self.secret_key).as_bytes(),
            date.as_bytes(),
        );
        let secret_service = hmac_sha256(&secret_date, SERVICE.as_bytes());
        let secret_signing = hmac_sha256(&secret_service, b"tc3_request");
        let signature = hex::encode(hmac_sha256(&secret_signing, string_to_sign.as_bytes()));

        let authorization = format!(
            "TC3-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
            self.secret_id, credential_scope, signed_headers, signature
        );

        (authorization, timestamp.to_string())
    }
}

#[derive(Serialize)]
struct TencentRequest {
    #[serde(rename = "SourceText")]
    source_text: String,
    #[serde(rename = "Source")]
    source: String,
    #[serde(rename = "Target")]
    target: String,
    #[serde(rename = "ProjectId")]
    project_id: u32,
    /// 术语库 ID 列表（2024-07 起 TextTranslate 支持）。空列表不序列化，
    /// 保持既有请求形状不变。
    #[serde(rename = "TermRepoIDList", skip_serializing_if = "Vec::is_empty")]
    term_repo_id_list: Vec<String>,
}

#[derive(Deserialize)]
struct TencentResponse {
    #[serde(rename = "Response")]
    response: TencentResponseBody,
}

#[derive(Deserialize)]
struct TencentResponseBody {
    #[serde(rename = "TargetText")]
    target_text: Option<String>,
    #[serde(rename = "Source")]
    source: Option<String>,
    #[serde(rename = "Error")]
    error: Option<TencentError>,
}

#[derive(Deserialize)]
struct TencentError {
    #[serde(rename = "Code")]
    code: String,
}

/// 腾讯云 TMT 错误码 → 统一错误分类。
///
/// 腾讯的错误码是 `类别.原因` 形式，按前缀归类比逐条枚举更稳：
/// `AuthFailure.*` 鉴权、`InvalidParameter.*` 请求输入、`InternalError.*`
/// 暂态；额度/欠费单独映射为 Quota，避免被当成限流或网络故障反复重试。
fn map_tencent_error(code: &str) -> AppError {
    match code {
        "FailedOperation.NoFreeAmount" | "FailedOperation.ServiceIsolate" => {
            AppError::QuotaExhausted {
                provider: "tencent".into(),
            }
        }
        "RequestLimitExceeded" | "LimitExceeded" => AppError::RateLimit {
            provider: "tencent".into(),
            retry_after_secs: None,
        },
        "FailedOperation.UserNotRegistered" => AppError::AuthError {
            provider: "tencent".into(),
        },
        "UnsupportedOperation" => AppError::ProviderRejected {
            provider: "tencent".into(),
            status: 400,
        },
        c if c.starts_with("AuthFailure") => AppError::AuthError {
            provider: "tencent".into(),
        },
        c if c.starts_with("InvalidParameter") => AppError::ProviderRejected {
            provider: "tencent".into(),
            status: 400,
        },
        c if c.starts_with("InternalError") => {
            AppError::NetworkError(format!("腾讯翻译服务内部错误: {}", c))
        }
        _ => AppError::NetworkError(format!("腾讯翻译错误: {}", code)),
    }
}

#[async_trait]
impl TranslationProvider for TencentProvider {
    async fn translate(
        &self,
        text: &str,
        target_lang: &str,
    ) -> Result<TranslationResult, AppError> {
        self.translate_with_options(text, target_lang, &TranslateOptions::default())
            .await
    }

    /// 腾讯云的术语库在控制台维护，API 通过 TermRepoIDList 引用。
    async fn translate_with_options(
        &self,
        text: &str,
        target_lang: &str,
        options: &TranslateOptions,
    ) -> Result<TranslationResult, AppError> {
        if self.secret_id.is_empty() || self.secret_key.is_empty() {
            return Err(AppError::AuthError {
                provider: "tencent".into(),
            });
        }

        let start = Instant::now();
        let target = Self::to_tencent_lang(target_lang);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let body = TencentRequest {
            source_text: text.to_string(),
            source: Self::resolve_source(options.source_lang.as_deref()).to_string(),
            target: target.to_string(),
            project_id: 0,
            term_repo_id_list: options.tencent_term_repo_ids.clone(),
        };
        let payload =
            serde_json::to_string(&body).map_err(|e| AppError::NetworkError(e.to_string()))?;

        let (authorization, ts_str) = self.sign(&payload, timestamp);

        let response = self
            .http_client
            .client()
            .post(TENCENT_ENDPOINT)
            .header("Content-Type", "application/json")
            .header("Host", HOST)
            .header("X-TC-Action", ACTION)
            .header("X-TC-Timestamp", &ts_str)
            .header("X-TC-Version", VERSION)
            .header("Authorization", &authorization)
            .body(payload)
            .send()
            .await
            .map_err(AppError::from)?;

        let duration_ms = start.elapsed().as_millis() as u64;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(super::http_status_error("tencent", status, body));
        }

        let resp: TencentResponse = response
            .json()
            .await
            .map_err(|e| AppError::NetworkError(format!("腾讯翻译响应解析失败: {}", e)))?;

        if let Some(err) = resp.response.error {
            return Err(map_tencent_error(&err.code));
        }

        let translated = resp
            .response
            .target_text
            .ok_or_else(|| AppError::NetworkError("腾讯翻译返回空结果".into()))?;
        let detected = resp.response.source.unwrap_or_else(|| "auto".to_string());

        let detected_lower = detected.to_lowercase();
        let target_lower = target_lang.to_lowercase();
        if detected_lower == target_lower
            || (detected_lower.starts_with("zh") && target_lower.starts_with("zh"))
        {
            return Err(AppError::SameLanguage { lang: detected });
        }

        Ok(TranslationResult {
            source_text: text.to_string(),
            translated_text: translated,
            detected_source_lang: detected,
            target_lang: target_lang.to_string(),
            provider: "tencent".to_string(),
            duration_ms,
            truncated: false,
        })
    }

    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: "tencent".to_string(),
            name: "腾讯翻译".to_string(),
            requires_api_key: true,
            is_available: !self.secret_id.is_empty() && !self.secret_key.is_empty(),
        }
    }

    /// 校验凭证：提交一次极短的测试翻译（QT-005）。
    ///
    /// 腾讯翻译没有独立的认证/用量查询端点，唯一的校验方式就是一次真实
    /// 翻译请求 —— 它会计入当月字符额度（本例约 5 个字符）。
    /// `validation_uses_translation` 默认返回 true 与此对应，设置页据此
    /// 向用户如实说明。
    async fn validate_credentials(&self) -> Result<bool, AppError> {
        if self.secret_id.is_empty() || self.secret_key.is_empty() {
            return Ok(false);
        }
        match self.translate("hello", "zh").await {
            Ok(_) => Ok(true),
            Err(AppError::AuthError { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

// ── 加密工具函数 ──

fn hex_sha256(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC init failed");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// 从 Unix 时间戳提取 (year, month, day)
fn chrono_from_timestamp(ts: u64) -> (u32, u32, u32) {
    // 简单日期计算（无需 chrono crate）
    let days = ts / 86400;
    let mut y = 1970u32;
    let mut d = days as u32;
    loop {
        let dy = if is_leap(y) { 366 } else { 365 };
        if d < dy {
            break;
        }
        d -= dy;
        y += 1;
    }
    let months = [
        31u32,
        if is_leap(y) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut m = 0u32;
    for (i, &dm) in months.iter().enumerate() {
        if d < dm {
            m = i as u32 + 1;
            break;
        }
        d -= dm;
    }
    (y, m, d + 1)
}

fn is_leap(y: u32) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 显式源语言映射到腾讯源码并下发（此前被静默丢弃，请求恒发 auto）。
    #[test]
    fn explicit_source_lang_is_mapped_and_sent() {
        assert_eq!(TencentProvider::resolve_source(Some("ja")), "jp");
        assert_eq!(TencentProvider::resolve_source(Some("zh-tw")), "zh-TW");
        assert_eq!(TencentProvider::resolve_source(None), "auto");
        assert_eq!(TencentProvider::resolve_source(Some("auto")), "auto");
    }

    /// TC3 签名的凭证作用域直接由 chrono_from_timestamp 的 (年, 月, 日)
    /// 拼出 —— 闰年、世纪年、年末等边界错一天都会让全部请求静默 401。
    /// 对已知 UTC 时间戳做表驱动校验。
    #[test]
    fn calendar_conversion_matches_known_utc_dates() {
        let cases: &[(u64, (u32, u32, u32))] = &[
            (0, (1970, 1, 1)),               // 纪元起点
            (31_536_000, (1971, 1, 1)),      // 平年一整年之后
            (1_703_980_800, (2023, 12, 31)), // 年末边界
            (1_709_164_800, (2024, 2, 29)),  // 闰年 2 月 29 日
            (951_782_400, (2000, 2, 29)),    // 世纪闰年（能被 400 整除）
            (1_791_158_400, (2026, 10, 5)),  // 常规日期
        ];
        for &(ts, expected) in cases {
            assert_eq!(
                chrono_from_timestamp(ts),
                expected,
                "ts={} 应转换为 {:?}",
                ts,
                expected
            );
        }
    }

    #[test]
    fn leap_year_rule_follows_gregorian_calendar() {
        assert!(is_leap(2024));
        assert!(is_leap(2000)); // 能被 400 整除：闰
        assert!(!is_leap(2100)); // 能被 100 整除但不能被 400 整除：平
        assert!(!is_leap(2023));
    }

    /// 时间戳走完整个 4 年周期（含闰日）后日期必须连续推进，
    /// 用逐日连续性捕获任何 off-by-one。
    #[test]
    fn consecutive_days_produce_consecutive_dates() {
        let start = 1_704_067_200; // 2024-01-01
        let mut prev = chrono_from_timestamp(start);
        for day in 1..=366u64 {
            let cur = chrono_from_timestamp(start + day * 86_400);
            assert_ne!(cur, prev, "第 {} 天日期应前进", day);
            prev = cur;
        }
        assert_eq!(prev, (2025, 1, 1));
    }

    /// QT-006：目标语言映射必须逐语言对齐腾讯云 TMT 官方代码表
    /// （cloud.tencent.com/document/product/551）。
    #[test]
    fn target_lang_mapping_matches_official_codes() {
        let cases: &[(&str, &str)] = &[
            ("zh", "zh"),
            ("zh-tw", "zh-TW"), // 繁体：官方专用代码，此前被折叠成简体 "zh"
            ("en", "en"),
            ("ja", "jp"), // TMT 用 jp 表示日语
            ("ko", "kr"), // TMT 用 kr 表示韩语，此前误用 "ko"
            ("fr", "fr"),
            ("de", "de"),
            ("es", "es"),
            ("ru", "ru"),
            ("pt", "pt"),
            ("it", "it"),
            ("ar", "ar"),
        ];
        for &(input, expected) in cases {
            assert_eq!(
                TencentProvider::to_tencent_lang(input),
                expected,
                "语言 {} 映射错误",
                input
            );
        }
    }

    /// 未知/未来语言代码按原样透传 —— 新增语言时不至于被映射吞掉。
    #[test]
    fn unknown_lang_codes_pass_through() {
        assert_eq!(TencentProvider::to_tencent_lang("th"), "th");
        assert_eq!(TencentProvider::to_tencent_lang("vi"), "vi");
    }

    #[test]
    fn term_repo_ids_are_trimmed_deduplicated_and_capped() {
        assert_eq!(
            TencentProvider::parse_term_repo_ids(" repo-a, repo-b ,,repo-a, "),
            vec!["repo-a", "repo-b"]
        );
        assert!(TencentProvider::parse_term_repo_ids("   ").is_empty());

        let many = (0..15)
            .map(|i| format!("repo-{}", i))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(TencentProvider::parse_term_repo_ids(&many).len(), 10);
    }

    /// 术语库为空时不得改变既有请求体；配置后按数组下发。
    #[test]
    fn term_repo_list_is_serialized_only_when_configured() {
        let base = TencentRequest {
            source_text: "hello".into(),
            source: "auto".into(),
            target: "zh".into(),
            project_id: 0,
            term_repo_id_list: Vec::new(),
        };
        let json = serde_json::to_string(&base).unwrap();
        assert!(!json.contains("TermRepoIDList"));

        let with_terms = TencentRequest {
            term_repo_id_list: vec!["repo-1".into()],
            ..base
        };
        let json = serde_json::to_string(&with_terms).unwrap();
        assert!(json.contains(r#""TermRepoIDList":["repo-1"]"#));
    }

    #[test]
    fn tencent_error_codes_are_classified_by_prefix() {
        use crate::domain::translator::error_class::{classify, ErrorClass};

        assert_eq!(
            classify(&map_tencent_error("AuthFailure.SignatureFailure")),
            ErrorClass::Auth
        );
        assert_eq!(
            classify(&map_tencent_error("FailedOperation.NoFreeAmount")),
            ErrorClass::Quota
        );
        assert_eq!(
            classify(&map_tencent_error("FailedOperation.ServiceIsolate")),
            ErrorClass::Quota
        );
        assert_eq!(
            classify(&map_tencent_error("RequestLimitExceeded")),
            ErrorClass::RateLimit
        );
        assert_eq!(
            classify(&map_tencent_error("InvalidParameterValue")),
            ErrorClass::Permanent
        );
        assert_eq!(
            classify(&map_tencent_error("InternalError")),
            ErrorClass::Transient
        );
    }
}
