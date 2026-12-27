// src-tauri/src/domain/config.rs
// 配置服务：内存缓存 + SQLite 持久化
//
// 所有 key → 字段的映射统一由 KEY_DESCRIPTORS 描述符表派生：
// 加密判定、明文读取、缓存写入、数据库加载四个方向都从同一张表走。
// 此前同一映射手写四遍（该模块先后产出过 bool JSON 编码与掩码覆盖
// 两个线上回归），新增配置键漏改任何一处都是静默的 —— 现在漏改
// 只会是编译错误或 test_descriptors_cover_app_config_fields 失败。

use rusqlite::Connection;

use crate::error::AppError;
use crate::infra::crypto;
use crate::infra::database::Db;
use crate::types::{now_unix_ms, AppConfig};

/// 单个配置键的访问描述符：key → AppConfig 字段的唯一映射来源。
struct KeyDescriptor {
    key: &'static str,
    encrypted: bool,
    /// 读缓存字段为明文字符串（凭证键用）。None = 非凭证键。
    get_credential: Option<fn(&AppConfig) -> &str>,
    /// 把字符串值写入缓存字段。None = 缓存有专门解析逻辑（布尔/整数）。
    set_string: Option<fn(&mut AppConfig, String)>,
}

/// 凭证与字符串类键的描述符表。
///
/// 布尔/整数键（auto_start / history_limit / fallback_enabled /
/// onboarding_completed / clipboard_monitor_enabled /
/// sensitive_filter_enabled / reduce_transparency / cache_enabled /
/// glossary_enabled / baidu_use_term_base）
/// 的解析各自带类型转换与钳制逻辑，留在 match 里，表只收字符串直存类键。
const KEY_DESCRIPTORS: &[KeyDescriptor] = &[
    KeyDescriptor {
        key: "target_lang",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.target_lang = v),
    },
    KeyDescriptor {
        key: "provider",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.provider = v),
    },
    KeyDescriptor {
        key: "theme",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.theme = v),
    },
    KeyDescriptor {
        key: "export_dir",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.export_dir = v),
    },
    KeyDescriptor {
        key: "hotkey_translate_clipboard",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.hotkey_translate_clipboard = v),
    },
    KeyDescriptor {
        key: "hotkey_open_manual",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.hotkey_open_manual = v),
    },
    KeyDescriptor {
        key: "hotkey_toggle_monitor",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.hotkey_toggle_monitor = v),
    },
    KeyDescriptor {
        key: "hotkey_toggle_popup",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.hotkey_toggle_popup = v),
    },
    KeyDescriptor {
        key: "hotkey_retranslate_last",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.hotkey_retranslate_last = v),
    },
    KeyDescriptor {
        key: "youdao_vocab_id",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.youdao_vocab_id = v),
    },
    KeyDescriptor {
        key: "tencent_term_repo_ids",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.tencent_term_repo_ids = v),
    },
    KeyDescriptor {
        key: "translation_style",
        encrypted: false,
        get_credential: None,
        set_string: Some(|c, v| c.translation_style = v),
    },
    KeyDescriptor {
        key: "deepl_api_key",
        encrypted: true,
        get_credential: Some(|c| &c.deepl_api_key),
        set_string: Some(|c, v| c.deepl_api_key = v),
    },
    KeyDescriptor {
        key: "tencent_secret_id",
        encrypted: true,
        get_credential: Some(|c| &c.tencent_secret_id),
        set_string: Some(|c, v| c.tencent_secret_id = v),
    },
    KeyDescriptor {
        key: "tencent_secret_key",
        encrypted: true,
        get_credential: Some(|c| &c.tencent_secret_key),
        set_string: Some(|c, v| c.tencent_secret_key = v),
    },
    KeyDescriptor {
        key: "baidu_app_id",
        encrypted: true,
        get_credential: Some(|c| &c.baidu_app_id),
        set_string: Some(|c, v| c.baidu_app_id = v),
    },
    KeyDescriptor {
        key: "baidu_secret_key",
        encrypted: true,
        get_credential: Some(|c| &c.baidu_secret_key),
        set_string: Some(|c, v| c.baidu_secret_key = v),
    },
    KeyDescriptor {
        key: "youdao_app_key",
        encrypted: true,
        get_credential: Some(|c| &c.youdao_app_key),
        set_string: Some(|c, v| c.youdao_app_key = v),
    },
    KeyDescriptor {
        key: "youdao_app_secret",
        encrypted: true,
        get_credential: Some(|c| &c.youdao_app_secret),
        set_string: Some(|c, v| c.youdao_app_secret = v),
    },
];

fn descriptor(key: &str) -> Option<&'static KeyDescriptor> {
    KEY_DESCRIPTORS.iter().find(|d| d.key == key)
}

fn is_encrypted(key: &str) -> bool {
    descriptor(key).map(|d| d.encrypted).unwrap_or(false)
}

/// 识别掩码形态的凭证值（mask_api_key 生成，如 `********efgh`）：
/// 以 4 个以上连续掩码字符开头即视为掩码 —— 真实 API Key 不会以
/// 星号/圆点开头。此类值回写按 no-op 处理。
fn looks_like_masked_value(value: &str) -> bool {
    value.chars().take_while(|c| *c == '*' || *c == '•').count() >= 4
}

/// 该键值对是否为「掩码凭证回写」。公开给 commands 层：副作用处理
/// （重建活体 provider）与缓存应用同样必须拦截掩码值，只挡持久化
/// 路径不够 —— 掩码串会绕过数据库直接污染内存里的凭证与引擎实例。
pub fn is_masked_credential(key: &str, value: &str) -> bool {
    is_encrypted(key) && looks_like_masked_value(value)
}

/// history_limit 的有效范围（含端点）。
/// 低于下限会导致 enforce_limit 删除全部非收藏记录；
/// 过大的值会削弱 FIFO 清理意义并占用内存。
pub const HISTORY_LIMIT_MIN: i64 = 1;
pub const HISTORY_LIMIT_MAX: i64 = 100_000;

pub struct ConfigService {
    db: Db,
    cache: AppConfig,
    /// 启动时无法解密的凭证键。UI 据此提示用户重新输入；对应键被重新
    /// 写入非空值后，该键即从列表语义上失效（仍保留原始键名用于诊断）。
    credential_recovery_keys: Vec<String>,
}

impl ConfigService {
    /// 加载配置。**从不失败**（计划第 26 节：启动韧性分级）——
    /// 数据库不可用或读取失败时回退内存默认值并记录事件，
    /// 进程照常启动；翻译主链路不依赖本函数的成功。
    pub fn load(db: Db) -> Self {
        let (cache, credential_recovery_keys) = match db.try_conn() {
            Some(conn) => {
                let conn = conn.blocking_lock();
                match load_config_from_db_with_status(&conn) {
                    Ok((cache, failed_keys)) => (cache, failed_keys),
                    Err(e) => {
                        tracing::error!(
                            event = "config_load_failed",
                            "配置读取失败，回退内存默认值: {}",
                            e
                        );
                        (AppConfig::default(), Vec::new())
                    }
                }
            }
            None => {
                // 存储不可用：用默认配置继续启动，翻译仍可用
                // （只剩 Google 兜底），历史/设置持久化降级。
                tracing::warn!(
                    event = "config_loaded_without_storage",
                    "数据库不可用，配置回退到内存默认值（凭证为空）"
                );
                (AppConfig::default(), Vec::new())
            }
        };
        ConfigService {
            db,
            cache,
            credential_recovery_keys,
        }
    }

    /// 是否需要提示用户重新输入凭证。
    ///
    /// 只在「启动时有密文、但新旧密钥都无法解密」且该键当前仍为空时
    /// 返回 true；用户重新输入后缓存非空，提示自然消失。
    pub fn credential_recovery_needed(&self) -> bool {
        self.credential_recovery_keys
            .iter()
            .any(|key| self.get_credential(key).is_empty())
    }

    /// 用户主动清除某凭证时移除其恢复标记：清除是用户的明确选择，
    /// 此后该键为空属于「未配置」，不应继续显示「凭证无法解密，请重新输入」。
    pub fn clear_credential_recovery_key(&mut self, key: &str) {
        self.credential_recovery_keys.retain(|k| k != key);
    }

    #[cfg(test)]
    pub(crate) fn db_for_test(&self) -> Db {
        self.db.clone()
    }

    pub fn get_all(&self) -> AppConfig {
        let mut c = self.cache.clone();
        // 脱敏所有凭证
        c.deepl_api_key = crypto::mask_api_key(&c.deepl_api_key);
        c.tencent_secret_id = crypto::mask_api_key(&c.tencent_secret_id);
        c.tencent_secret_key = crypto::mask_api_key(&c.tencent_secret_key);
        c.baidu_app_id = crypto::mask_api_key(&c.baidu_app_id);
        c.baidu_secret_key = crypto::mask_api_key(&c.baidu_secret_key);
        c.youdao_app_key = crypto::mask_api_key(&c.youdao_app_key);
        c.youdao_app_secret = crypto::mask_api_key(&c.youdao_app_secret);
        c
    }

    /// 获取明文凭证（供 Rust 内部使用，不暴露给前端）
    pub fn get_credential(&self, key: &str) -> String {
        match descriptor(key).and_then(|d| d.get_credential) {
            Some(getter) => getter(&self.cache).to_string(),
            None => String::new(),
        }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        // 字符串类键（含凭证）从描述符表走；布尔/整数键带类型转换，单独处理
        if let Some(getter) = descriptor(key).and_then(|d| d.get_credential) {
            return Some(getter(&self.cache).to_string());
        }
        match key {
            "target_lang" => Some(self.cache.target_lang.clone()),
            "provider" => Some(self.cache.provider.clone()),
            "theme" => Some(self.cache.theme.clone()),
            "export_dir" => Some(self.cache.export_dir.clone()),
            "hotkey_translate_clipboard" => Some(self.cache.hotkey_translate_clipboard.clone()),
            "hotkey_open_manual" => Some(self.cache.hotkey_open_manual.clone()),
            "hotkey_toggle_monitor" => Some(self.cache.hotkey_toggle_monitor.clone()),
            "hotkey_toggle_popup" => Some(self.cache.hotkey_toggle_popup.clone()),
            "hotkey_retranslate_last" => Some(self.cache.hotkey_retranslate_last.clone()),
            "youdao_vocab_id" => Some(self.cache.youdao_vocab_id.clone()),
            "tencent_term_repo_ids" => Some(self.cache.tencent_term_repo_ids.clone()),
            "translation_style" => Some(self.cache.translation_style.clone()),
            "auto_start" => Some(self.cache.auto_start.to_string()),
            "history_limit" => Some(self.cache.history_limit.to_string()),
            "fallback_enabled" => Some(self.cache.fallback_enabled.to_string()),
            "onboarding_completed" => Some(self.cache.onboarding_completed.to_string()),
            "clipboard_monitor_enabled" => Some(self.cache.clipboard_monitor_enabled.to_string()),
            "sensitive_filter_enabled" => Some(self.cache.sensitive_filter_enabled.to_string()),
            "reduce_transparency" => Some(self.cache.reduce_transparency.to_string()),
            "cache_enabled" => Some(self.cache.cache_enabled.to_string()),
            "glossary_enabled" => Some(self.cache.glossary_enabled.to_string()),
            "baidu_use_term_base" => Some(self.cache.baidu_use_term_base.to_string()),
            _ => None,
        }
    }

    pub async fn set(&mut self, key: &str, value: &str) -> Result<(), AppError> {
        if is_encrypted(key) && looks_like_masked_value(value) {
            // 前端持有的凭证是掩码形态，原样回传会用掩码覆盖真实凭证
            tracing::debug!("set({}) 传入掩码值，按 no-op 处理", key);
            return Ok(());
        }
        let db_value = if is_encrypted(key) {
            crypto::encrypt(value)?
        } else {
            serde_json::to_string(value)
                .map_err(|e| AppError::ConfigError(format!("序列化失败: {}", e)))?
        };
        let now = now_unix_ms();
        {
            let shared = self.db.try_conn().ok_or(AppError::StorageUnavailable)?;
            let conn = shared.lock().await;
            conn.execute(
                "INSERT OR REPLACE INTO app_config (key, value, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![key, db_value, now],
            )
            .map_err(|e| AppError::DatabaseError(e.to_string()))?;
        }
        self.apply_to_cache(key, value);
        Ok(())
    }

    pub async fn set_batch(&mut self, updates: Vec<(String, String)>) -> Result<(), AppError> {
        let now = now_unix_ms();
        {
            let shared = self.db.try_conn().ok_or(AppError::StorageUnavailable)?;
            let conn = shared.lock().await;
            // unchecked_transaction 在提前返回（?）时按 Drop 语义自动回滚，
            // 不会像手写 BEGIN/COMMIT 那样在中途失败后把事务遗留在共享
            // 连接上 —— 那会让后续所有写库操作都跑在未提交事务里。
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| AppError::DatabaseError(e.to_string()))?;
            for (key, value) in &updates {
                if is_encrypted(key) && looks_like_masked_value(value) {
                    continue;
                }
                let db_value = if is_encrypted(key) {
                    crypto::encrypt(value)?
                } else {
                    serde_json::to_string(value)
                        .map_err(|e| AppError::ConfigError(format!("序列化失败: {}", e)))?
                };
                tx.execute(
                    "INSERT OR REPLACE INTO app_config (key, value, updated_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![key, db_value, now],
                ).map_err(|e| AppError::DatabaseError(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| AppError::DatabaseError(e.to_string()))?;
        }
        for (key, value) in &updates {
            // 与持久化循环同一道守卫：掩码值只许跳过写库，也绝不允许
            // 覆盖内存缓存 —— 否则数据库里是真凭证、缓存里是掩码串，
            // 不重启就修不回来。
            if is_masked_credential(key, value) {
                continue;
            }
            self.apply_to_cache(key, value);
        }
        Ok(())
    }

    fn apply_to_cache(&mut self, key: &str, value: &str) {
        if is_masked_credential(key, value) {
            return;
        }
        // 字符串类键走描述符表；布尔/整数键带类型转换与钳制，单独处理
        if let Some(setter) = descriptor(key).and_then(|d| d.set_string) {
            setter(&mut self.cache, value.to_string());
            return;
        }
        match key {
            "auto_start" => self.cache.auto_start = value == "true",
            "history_limit" => {
                if let Ok(n) = value.parse::<i64>() {
                    self.cache.history_limit = n.clamp(HISTORY_LIMIT_MIN, HISTORY_LIMIT_MAX);
                }
            }
            "fallback_enabled" => self.cache.fallback_enabled = value == "true",
            "onboarding_completed" => self.cache.onboarding_completed = value == "true",
            "clipboard_monitor_enabled" => self.cache.clipboard_monitor_enabled = value == "true",
            "sensitive_filter_enabled" => self.cache.sensitive_filter_enabled = value == "true",
            "reduce_transparency" => self.cache.reduce_transparency = value == "true",
            "cache_enabled" => self.cache.cache_enabled = value == "true",
            "glossary_enabled" => self.cache.glossary_enabled = value == "true",
            "baidu_use_term_base" => self.cache.baidu_use_term_base = value == "true",
            _ => {}
        }
    }
}

/// 测试使用的兼容包装；启动路径使用带状态的版本。
#[cfg(test)]
fn load_config_from_db(conn: &Connection) -> Result<AppConfig, AppError> {
    load_config_from_db_with_status(conn).map(|(config, _)| config)
}

fn load_config_from_db_with_status(
    conn: &Connection,
) -> Result<(AppConfig, Vec<String>), AppError> {
    let mut config = AppConfig::default();
    let mut failed_credential_keys: Vec<String> = Vec::new();
    let mut stmt = conn
        .prepare("SELECT key, value FROM app_config")
        .map_err(|e| AppError::DatabaseError(e.to_string()))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| AppError::DatabaseError(e.to_string()))?;

    // 先读取全部行，避免在 query_map 迭代中借用冲突
    let rows: Vec<(String, String)> = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| AppError::DatabaseError(e.to_string()))?;

    // 记录需要从旧密钥迁移到的新密钥的条目 (key, plaintext)
    let mut to_migrate: Vec<(String, String)> = Vec::new();

    for (key, raw) in rows {
        // 字符串类键（含凭证）从描述符表走，映射与写路径同源；
        // 凭证键先解密（新版失败回退旧版），布尔/整数键单独处理
        if let Some(d) = descriptor(&key) {
            if d.encrypted {
                // 优先尝试新版密钥解密；失败再试旧版密钥（迁移兼容）。
                // 同一密文只解密一次。
                let fresh = crypto::decrypt(&raw);
                let from_legacy_key = fresh.is_err();
                let plain = match fresh {
                    Ok(pt) => pt,
                    Err(_) => {
                        let mut found = String::new();
                        for old_key in crypto::old_key_candidates() {
                            if let Ok(pt) = crypto::decrypt_with_key(&raw, &old_key) {
                                found = pt;
                                break;
                            }
                        }
                        found
                    }
                };
                if plain.is_empty() && !is_unset_credential_raw(&raw) {
                    // 新旧密钥均无法解密：可能是损坏数据。缓存置空但
                    // 不删除密文；记录键名供 UI 提示重新输入。
                    tracing::warn!("凭证 {} 无法解密，已重置为空", key);
                    failed_credential_keys.push(key.clone());
                } else if from_legacy_key && !plain.is_empty() {
                    // 旧密钥解密成功 → 需要迁移到新版密钥
                    to_migrate.push((key.clone(), plain.clone()));
                }
                if let Some(setter) = d.set_string {
                    setter(&mut config, plain);
                }
            } else if let Some(setter) = d.set_string {
                if let Some(v) = ps(&raw) {
                    setter(&mut config, v);
                }
            }
            continue;
        }
        match key.as_str() {
            "auto_start" => {
                config.auto_start = decode(&raw) == "true";
            }
            "history_limit" => {
                let parsed = decode(&raw).parse::<i64>();
                config.history_limit = match parsed {
                    Ok(n) if (HISTORY_LIMIT_MIN..=HISTORY_LIMIT_MAX).contains(&n) => n,
                    Ok(n) => {
                        // 越界值（含 0/负数）钳制到安全范围，避免全部删除
                        tracing::warn!(
                            "history_limit {} 越界，钳制到 [{}, {}]",
                            n,
                            HISTORY_LIMIT_MIN,
                            HISTORY_LIMIT_MAX
                        );
                        n.clamp(HISTORY_LIMIT_MIN, HISTORY_LIMIT_MAX)
                    }
                    Err(_) => config.history_limit,
                };
            }
            "fallback_enabled" => {
                config.fallback_enabled = decode(&raw) == "true";
            }
            "onboarding_completed" => {
                config.onboarding_completed = decode(&raw) == "true";
            }
            "clipboard_monitor_enabled" => {
                config.clipboard_monitor_enabled = decode(&raw) == "true";
            }
            "sensitive_filter_enabled" => {
                config.sensitive_filter_enabled = decode(&raw) == "true";
            }
            "reduce_transparency" => {
                config.reduce_transparency = decode(&raw) == "true";
            }
            "cache_enabled" => {
                config.cache_enabled = decode(&raw) == "true";
            }
            "glossary_enabled" => {
                config.glossary_enabled = decode(&raw) == "true";
            }
            "baidu_use_term_base" => {
                config.baidu_use_term_base = decode(&raw) == "true";
            }
            _ => {}
        }
    }

    // 迁移：将旧密钥加密的凭证用新版密钥重新加密并持久化
    if !to_migrate.is_empty() {
        let now = now_unix_ms();
        for (key, plain) in &to_migrate {
            match crypto::encrypt(plain) {
                Ok(new_value) => {
                    if let Err(e) = conn.execute(
                        "UPDATE app_config SET value = ?1, updated_at = ?2 WHERE key = ?3",
                        rusqlite::params![new_value, now, key],
                    ) {
                        tracing::warn!("迁移凭证 {} 写入失败: {}", key, e);
                    }
                }
                Err(e) => tracing::warn!("迁移凭证 {} 加密失败: {}", key, e),
            }
        }
        tracing::info!("已迁移 {} 条凭证到新版加密密钥", to_migrate.len());
    }
    Ok((config, failed_credential_keys))
}

fn ps(raw: &str) -> Option<String> {
    serde_json::from_str::<String>(raw).ok()
}

/// 凭证列的空值判定：真正的密文是 base64 串，空值可能是空串，也可能是
/// 旧种子/迁移遗留的 JSON 空串 `""`。它们都不是密文，不能拿来解密，更
/// 不能触发「凭证无法解密」的恢复提示。
fn is_unset_credential_raw(raw: &str) -> bool {
    raw.is_empty() || ps(raw).is_some_and(|s| s.is_empty())
}

/// 容错解码存储值。
///
/// `set()` / `set_batch()` 用 `serde_json::to_string()` 写入，所以布尔与整数在库中
/// 是带引号的 JSON 字符串（如 `"true"`、`"200"`）。此前布尔/整数读取路径用裸比较
/// （`raw.trim() == "true"`），带引号的值永远不匹配 → 所有布尔配置重启后读成 false，
/// 导致划词翻译被 suspend + onboarding 未完成双重拦截。
///
/// 优先按 JSON 字符串解码，失败则回退裸字符串（兼容手工写入的历史数据）。
fn decode(raw: &str) -> String {
    // 复用 ps() 的 JSON 解码，仅补裸值回退（C2：消除双解码器）
    ps(raw).unwrap_or_else(|| raw.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    /// 用与线上完全相同的迁移建内存库，测试表结构不可能与真实漂移。
    /// 注意 load() 含 blocking_lock，只能在 runtime 之外调用 —— 测试里
    /// 直接以默认缓存构造（空库上两者等价）。
    fn test_db() -> Db {
        let conn = Connection::open_in_memory().unwrap();
        crate::infra::database::run_migrations(&conn).unwrap();
        Db::available(std::sync::Arc::new(tokio::sync::Mutex::new(conn)))
    }

    fn fresh_service(db: Db) -> ConfigService {
        ConfigService {
            db,
            cache: AppConfig::default(),
            credential_recovery_keys: Vec::new(),
        }
    }

    /// 模拟 set() 的写入编码，确保 write → read 往返一致
    fn encode(value: &str) -> String {
        serde_json::to_string(value).unwrap()
    }

    #[test]
    fn bool_roundtrip_through_json_encoding() {
        // 回归：此前读取用裸比较，encode("true") == "\"true\"" 永远不等于 "true"，
        // 导致 clipboard_monitor_enabled / onboarding_completed 重启后全变 false
        assert_eq!(decode(&encode("true")), "true");
        assert_eq!(decode(&encode("false")), "false");
        assert!(decode(&encode("true")) == "true");
        assert!(decode(&encode("false")) != "true");
    }

    #[test]
    fn int_roundtrip_through_json_encoding() {
        assert_eq!(decode(&encode("200")).parse::<i64>().unwrap(), 200);
    }

    #[test]
    fn string_roundtrip_through_json_encoding() {
        assert_eq!(decode(&encode("zh")), "zh");
        assert_eq!(decode(&encode("system")), "system");
    }

    #[test]
    fn falls_back_to_bare_value_for_legacy_rows() {
        // 手工写入或旧版本遗留的裸值仍需可读
        assert_eq!(decode("true"), "true");
        assert_eq!(decode(" true "), "true");
        assert_eq!(decode("200"), "200");
    }

    /// reduce_transparency 走与其它布尔键相同的三条路径（get / 缓存 / 载入）。
    ///
    /// 这三处是手写的 match 分支，不在 KEY_DESCRIPTORS 表里 —— 新增一个
    /// 布尔键时漏掉任何一处都是静默的：漏 get 则前端读不到，漏缓存则
    /// 设置页改完不生效，漏载入则重启后回退默认值。本测试锁住三者一致。
    #[test]
    fn reduce_transparency_roundtrips_through_all_three_paths() {
        // 用独立 runtime 跑 set（它是 async 且要锁共享连接），再用
        // blocking_lock 从库重读 —— blocking_lock 不能在 runtime 内调用，
        // 所以 block_on 必须作用域受限、在重读之前结束。
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let db = test_db();
        let mut svc = fresh_service(db);

        assert_eq!(svc.get("reduce_transparency").as_deref(), Some("false"));

        rt.block_on(async {
            svc.set("reduce_transparency", "true").await.unwrap();
        });
        assert_eq!(
            svc.get("reduce_transparency").as_deref(),
            Some("true"),
            "写入后缓存必须立即反映新值"
        );

        // 从库重新解析，模拟重启：走的是与启动时同一条 load_config_from_db
        let shared = svc.db.try_conn().unwrap();
        let conn = shared.blocking_lock();
        let reloaded = load_config_from_db(&conn).unwrap();
        drop(conn);
        assert!(
            reloaded.reduce_transparency,
            "重启后必须仍为 true —— 漏掉 load 分支会静默回退成 false"
        );
    }

    /// sensitive_filter_enabled 走与其它布尔键相同的三条路径（get / 缓存 /
    /// 载入），且默认开启 —— 过滤是安全默认值，静默回退成关闭不可接受。
    #[test]
    fn sensitive_filter_roundtrips_through_all_three_paths() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let db = test_db();
        let mut svc = fresh_service(db);

        assert_eq!(
            svc.get("sensitive_filter_enabled").as_deref(),
            Some("true"),
            "默认必须开启"
        );

        rt.block_on(async {
            svc.set("sensitive_filter_enabled", "false").await.unwrap();
        });
        assert_eq!(
            svc.get("sensitive_filter_enabled").as_deref(),
            Some("false"),
            "写入后缓存必须立即反映新值"
        );

        let shared = svc.db.try_conn().unwrap();
        let conn = shared.blocking_lock();
        let reloaded = load_config_from_db(&conn).unwrap();
        drop(conn);
        assert!(
            !reloaded.sensitive_filter_enabled,
            "重启后必须仍为 false —— 漏掉 load 分支会静默回到 true"
        );
    }

    /// cache_enabled 走与其它布尔键相同的三条路径（get / 缓存 / 载入），
    /// 默认开启 —— 离线复用是既有行为，新增开关不得改变默认。
    #[test]
    fn cache_enabled_roundtrips_through_all_three_paths() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let db = test_db();
        let mut svc = fresh_service(db);

        assert_eq!(
            svc.get("cache_enabled").as_deref(),
            Some("true"),
            "默认必须开启（不改变既有离线回退行为）"
        );

        rt.block_on(async {
            svc.set("cache_enabled", "false").await.unwrap();
        });
        assert_eq!(
            svc.get("cache_enabled").as_deref(),
            Some("false"),
            "写入后缓存必须立即反映新值"
        );

        let shared = svc.db.try_conn().unwrap();
        let conn = shared.blocking_lock();
        let reloaded = load_config_from_db(&conn).unwrap();
        drop(conn);
        assert!(
            !reloaded.cache_enabled,
            "重启后必须仍为 false —— 漏掉 load 分支会静默回到 true"
        );
    }

    /// glossary_enabled 同样走三条路径，默认开启（无条目时开启等于空操作）。
    #[test]
    fn glossary_enabled_roundtrips_through_all_three_paths() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let db = test_db();
        let mut svc = fresh_service(db);

        assert_eq!(svc.get("glossary_enabled").as_deref(), Some("true"));

        rt.block_on(async {
            svc.set("glossary_enabled", "false").await.unwrap();
        });
        assert_eq!(svc.get("glossary_enabled").as_deref(), Some("false"));

        let shared = svc.db.try_conn().unwrap();
        let conn = shared.blocking_lock();
        let reloaded = load_config_from_db(&conn).unwrap();
        drop(conn);
        assert!(!reloaded.glossary_enabled);
    }

    /// 控制台术语库引用键：布尔开关与字符串 ID 都走三条路径。
    #[test]
    fn console_term_base_keys_roundtrip() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let db = test_db();
        let mut svc = fresh_service(db);

        assert_eq!(svc.get("baidu_use_term_base").as_deref(), Some("false"));
        assert_eq!(svc.get("youdao_vocab_id").as_deref(), Some(""));
        assert_eq!(svc.get("tencent_term_repo_ids").as_deref(), Some(""));

        rt.block_on(async {
            svc.set("baidu_use_term_base", "true").await.unwrap();
            svc.set("youdao_vocab_id", "vocab-1").await.unwrap();
            svc.set("tencent_term_repo_ids", "repo-1,repo-2")
                .await
                .unwrap();
        });

        let shared = svc.db.try_conn().unwrap();
        let conn = shared.blocking_lock();
        let reloaded = load_config_from_db(&conn).unwrap();
        drop(conn);
        assert!(reloaded.baidu_use_term_base);
        assert_eq!(reloaded.youdao_vocab_id, "vocab-1");
        assert_eq!(reloaded.tencent_term_repo_ids, "repo-1,repo-2");
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use rusqlite::Connection;

    #[tokio::test]
    async fn set_batch_persists_every_value_for_a_fresh_read() {
        let conn = Connection::open_in_memory().unwrap();
        crate::infra::database::run_migrations(&conn).unwrap();
        let db = Db::available(std::sync::Arc::new(tokio::sync::Mutex::new(conn)));
        let mut svc = ConfigService {
            db: db.clone(),
            cache: AppConfig::default(),
            credential_recovery_keys: Vec::new(),
        };

        svc.set_batch(vec![
            ("target_lang".to_string(), "en".to_string()),
            ("theme".to_string(), "dark".to_string()),
        ])
        .await
        .unwrap();

        // 直接从库回读并解码，证明落盘而非只写缓存
        let shared = db.try_conn().unwrap();
        let conn = shared.lock().await;
        let mut stmt = conn
            .prepare("SELECT value FROM app_config WHERE key = ?1")
            .unwrap();
        let mut read = |key: &str| -> String {
            let raw: String = stmt.query_row([key], |r| r.get(0)).unwrap();
            decode(&raw)
        };
        assert_eq!(read("target_lang"), "en");
        assert_eq!(read("theme"), "dark");
    }

    #[tokio::test]
    async fn set_batch_leaves_connection_reusable_for_followup_writes() {
        // 回归：手写 BEGIN/COMMIT 的版本在中途失败后会把未提交事务遗留在
        // 共享连接上，此后所有写库静默失效。现在改用 unchecked_transaction
        // （提前返回按 Drop 语义自动回滚），本测试钉住「写完还能继续写」。
        let conn = Connection::open_in_memory().unwrap();
        crate::infra::database::run_migrations(&conn).unwrap();
        let db = Db::available(std::sync::Arc::new(tokio::sync::Mutex::new(conn)));
        let mut svc = ConfigService {
            db,
            cache: AppConfig::default(),
            credential_recovery_keys: Vec::new(),
        };

        svc.set_batch(vec![("theme".to_string(), "light".to_string())])
            .await
            .unwrap();
        svc.set("target_lang", "ja").await.unwrap();
        assert_eq!(svc.get("target_lang").as_deref(), Some("ja"));
    }

    /// 存储写满（真实 `SQLITE_FULL`，错误码 13）：用 SQLite 官方页数上限
    /// `PRAGMA max_page_count` 在内存库上触发原生写满错误，不依赖真实磁盘。
    ///
    /// 契约：单值凭据写入与批量事务失败都必须返回错误并保持「内存缓存与
    /// 磁盘一致、既有凭据不丢失、错误信息不泄漏提交内容」，释放空间后可恢复。
    #[tokio::test]
    async fn storage_full_rolls_back_credential_and_batch_without_losing_data() {
        let dir = std::env::temp_dir().join(format!("qt_cfg_full_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::infra::crypto::init_per_install_secret(&dir).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        crate::infra::database::run_migrations(&conn).unwrap();
        let shared = std::sync::Arc::new(tokio::sync::Mutex::new(conn));
        let db = Db::available(shared.clone());
        let mut svc = ConfigService {
            db: db.clone(),
            cache: AppConfig::default(),
            credential_recovery_keys: Vec::new(),
        };
        svc.set("deepl_api_key", "KEEP-ME-SECRET-KEY-9876")
            .await
            .unwrap();
        svc.set("target_lang", "zh").await.unwrap();

        // 把页数上限压到当前页数：任何需要新页的写入都会得到 SQLITE_FULL。
        {
            let conn = shared.lock().await;
            let pages: i64 = conn
                .query_row("PRAGMA page_count", [], |r| r.get(0))
                .unwrap();
            conn.execute_batch(&format!("PRAGMA max_page_count = {}", pages))
                .unwrap();
        }

        // 1) 单值凭据写入：512KB 明文加密后远超当前库剩余页 → 必然失败。
        let huge_key = format!("NEW-KEY-SHOULD-ROLLBACK-{}", "Q".repeat(512 * 1024));
        let err = svc.set("deepl_api_key", &huge_key).await.unwrap_err();
        assert_eq!(err.error_code(), "DATABASE_ERROR");
        assert!(!err.to_string().contains("NEW-KEY-SHOULD-ROLLBACK"));
        assert!(!err.to_string().contains("QQQQ"));
        assert_eq!(
            svc.get_credential("deepl_api_key"),
            "KEEP-ME-SECRET-KEY-9876"
        );
        {
            let conn = shared.lock().await;
            let raw: String = conn
                .query_row(
                    "SELECT value FROM app_config WHERE key = 'deepl_api_key'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                crate::infra::crypto::decrypt(&raw).unwrap(),
                "KEEP-ME-SECRET-KEY-9876"
            );
        }

        // 2) 批量事务：小项先写、超大项触发 SQLITE_FULL → 整批回滚，
        //    内存缓存与数据库都不得出现半提交状态。
        let err = svc
            .set_batch(vec![
                ("target_lang".to_string(), "fr".to_string()),
                ("youdao_vocab_id".to_string(), "V".repeat(512 * 1024)),
            ])
            .await
            .unwrap_err();
        assert_eq!(err.error_code(), "DATABASE_ERROR");
        assert_eq!(svc.get("target_lang").as_deref(), Some("zh"));
        {
            let conn = shared.lock().await;
            let raw: String = conn
                .query_row(
                    "SELECT value FROM app_config WHERE key = 'target_lang'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(decode(&raw), "zh");
        }

        // 3) 写满期间库仍保持完整；释放空间后恢复常写入。
        {
            let conn = shared.lock().await;
            let integrity: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(integrity, "ok");
            conn.execute_batch("PRAGMA max_page_count = 100000;")
                .unwrap();
        }
        svc.set("deepl_api_key", "NEW-KEY-AFTER-RECOVERY")
            .await
            .unwrap();
        assert_eq!(
            svc.get_credential("deepl_api_key"),
            "NEW-KEY-AFTER-RECOVERY"
        );
        {
            let conn = shared.lock().await;
            let raw: String = conn
                .query_row(
                    "SELECT value FROM app_config WHERE key = 'deepl_api_key'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                crate::infra::crypto::decrypt(&raw).unwrap(),
                "NEW-KEY-AFTER-RECOVERY"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod masked_value_tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn detects_mask_patterns() {
        assert!(looks_like_masked_value("********efgh"));
        assert!(looks_like_masked_value("••••abcd"));
        assert!(looks_like_masked_value("****"));
        assert!(!looks_like_masked_value("sk-abc123def"));
        assert!(!looks_like_masked_value(""));
        assert!(!looks_like_masked_value("a**b")); // 掩码字符不足 4 个
    }

    #[tokio::test]
    async fn set_ignores_masked_credential_write_back() {
        // 回归：前端持有掩码值，若原样回传会用掩码覆盖真实凭证，
        // 重启后所有请求认证失败。掩码值必须在存储层按 no-op 处理。
        let dir = std::env::temp_dir().join(format!("qt_mask_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::infra::crypto::init_per_install_secret(&dir).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        crate::infra::database::run_migrations(&conn).unwrap();
        let db = Db::available(std::sync::Arc::new(tokio::sync::Mutex::new(conn)));
        let mut svc = ConfigService {
            db: db.clone(),
            cache: AppConfig::default(),
            credential_recovery_keys: Vec::new(),
        };

        svc.set("deepl_api_key", "real-key-123").await.unwrap();
        // 原样回传掩码值：应为 no-op
        svc.set("deepl_api_key", "********-123").await.unwrap();

        // 直接从库回读并解密，真实凭证未被掩码覆盖
        let shared = db.try_conn().unwrap();
        let conn = shared.lock().await;
        let raw: String = conn
            .query_row(
                "SELECT value FROM app_config WHERE key = 'deepl_api_key'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(crate::infra::crypto::decrypt(&raw).unwrap(), "real-key-123");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn credential_recovery_flag_clears_after_rewrite() {
        let conn = Connection::open_in_memory().unwrap();
        crate::infra::database::run_migrations(&conn).unwrap();
        let db = Db::available(std::sync::Arc::new(tokio::sync::Mutex::new(conn)));
        let mut svc = ConfigService {
            db,
            cache: AppConfig::default(),
            credential_recovery_keys: vec!["deepl_api_key".into()],
        };
        assert!(svc.credential_recovery_needed(), "解密失败的凭证应提示恢复");

        svc.set("deepl_api_key", "test-key-recovery").await.unwrap();
        assert!(
            !svc.credential_recovery_needed(),
            "用户重新输入后提示必须消失"
        );
    }

    #[test]
    fn clear_credential_recovery_key_removes_only_target_key() {
        let conn = Connection::open_in_memory().unwrap();
        crate::infra::database::run_migrations(&conn).unwrap();
        let db = Db::available(std::sync::Arc::new(tokio::sync::Mutex::new(conn)));
        let mut svc = ConfigService {
            db,
            cache: AppConfig::default(),
            credential_recovery_keys: vec!["deepl_api_key".into(), "tencent_secret_id".into()],
        };
        assert!(svc.credential_recovery_needed());

        svc.clear_credential_recovery_key("deepl_api_key");
        assert_eq!(
            svc.credential_recovery_keys,
            vec!["tencent_secret_id".to_string()]
        );
        assert!(
            svc.credential_recovery_needed(),
            "另一把未恢复凭证仍在时提示必须保留"
        );

        svc.clear_credential_recovery_key("tencent_secret_id");
        assert!(svc.credential_recovery_keys.is_empty());
        assert!(!svc.credential_recovery_needed());
    }

    /// 真实启动路径：库里有无密钥无法解密的密文时，状态列表必须包含该键。
    #[test]
    fn load_reports_undecryptable_credential_keys() {
        let conn = Connection::open_in_memory().unwrap();
        crate::infra::database::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO app_config (key, value, updated_at) VALUES ('deepl_api_key', ?1, 0)",
            rusqlite::params!["AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"],
        )
        .unwrap();

        let (_config, failed) = load_config_from_db_with_status(&conn).unwrap();
        assert_eq!(failed, vec!["deepl_api_key".to_string()]);
    }

    /// 全新库（仅迁移 + 默认种子）没有任何凭证密文，不得误报恢复提示。
    #[test]
    fn fresh_database_reports_no_credential_recovery() {
        let conn = Connection::open_in_memory().unwrap();
        crate::infra::database::run_migrations(&conn).unwrap();
        crate::infra::database::seed_defaults(&conn).unwrap();

        let (_config, failed) = load_config_from_db_with_status(&conn).unwrap();
        assert!(failed.is_empty(), "全新库不应触发凭证恢复提示: {failed:?}");
    }

    /// 旧版本种子留下的 JSON 空串 `""` 不是密文，不得记为解密失败。
    #[test]
    fn legacy_empty_string_credential_is_not_flagged() {
        let conn = Connection::open_in_memory().unwrap();
        crate::infra::database::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO app_config (key, value, updated_at) VALUES ('youdao_app_key', '\"\"', 0)",
            [],
        )
        .unwrap();

        let (_config, failed) = load_config_from_db_with_status(&conn).unwrap();
        assert!(failed.is_empty(), "空串凭证不应触发恢复提示: {failed:?}");
    }

    #[tokio::test]
    async fn set_batch_skips_masked_values_in_db_and_cache() {
        // 回归：set_batch 此前只在写库循环里跳过掩码值，第二个循环仍把
        // 掩码串 apply_to_cache 进内存 —— 数据库是真凭证、缓存是掩码串，
        // 引擎按缓存重建后全部请求认证失败，不重启修不回来。
        let dir = std::env::temp_dir().join(format!("qt_mask_batch_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::infra::crypto::init_per_install_secret(&dir).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        crate::infra::database::run_migrations(&conn).unwrap();
        let db = Db::available(std::sync::Arc::new(tokio::sync::Mutex::new(conn)));
        let mut svc = ConfigService {
            db: db.clone(),
            cache: AppConfig::default(),
            credential_recovery_keys: Vec::new(),
        };

        svc.set("deepl_api_key", "real-key-123").await.unwrap();
        // 混合批次：掩码回传 + 一个普通键。普通键照常生效，掩码键全路径 no-op
        svc.set_batch(vec![
            ("deepl_api_key".to_string(), "********-123".to_string()),
            ("target_lang".to_string(), "en".to_string()),
        ])
        .await
        .unwrap();

        assert_eq!(svc.get("target_lang").as_deref(), Some("en"));
        // 内存缓存未被掩码覆盖
        assert_eq!(svc.get_credential("deepl_api_key"), "real-key-123");
        // 数据库同样未被掩码覆盖
        let shared = db.try_conn().unwrap();
        let conn = shared.lock().await;
        let raw: String = conn
            .query_row(
                "SELECT value FROM app_config WHERE key = 'deepl_api_key'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(crate::infra::crypto::decrypt(&raw).unwrap(), "real-key-123");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn is_masked_credential_only_applies_to_encrypted_keys() {
        // 普通键即使值长得像掩码也不是凭证（例如主题字符串），不该被拦截
        assert!(!is_masked_credential("theme", "********"));
        assert!(is_masked_credential("deepl_api_key", "********-123"));
        assert!(!is_masked_credential("deepl_api_key", "real-key"));
    }
}

/// 测试辅助：按键名读回缓存字段值（描述符测试用，编译进 test 配置）。
#[cfg(test)]
fn read_field_for_test(config: &AppConfig, key: &str) -> String {
    if let Some(getter) = descriptor(key).and_then(|d| d.get_credential) {
        return getter(config).to_string();
    }
    match key {
        "target_lang" => config.target_lang.clone(),
        "provider" => config.provider.clone(),
        "theme" => config.theme.clone(),
        "export_dir" => config.export_dir.clone(),
        "hotkey_translate_clipboard" => config.hotkey_translate_clipboard.clone(),
        "hotkey_open_manual" => config.hotkey_open_manual.clone(),
        "hotkey_toggle_monitor" => config.hotkey_toggle_monitor.clone(),
        "hotkey_toggle_popup" => config.hotkey_toggle_popup.clone(),
        "hotkey_retranslate_last" => config.hotkey_retranslate_last.clone(),
        "youdao_vocab_id" => config.youdao_vocab_id.clone(),
        "tencent_term_repo_ids" => config.tencent_term_repo_ids.clone(),
        "translation_style" => config.translation_style.clone(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod descriptor_tests {
    use super::*;

    /// 表里每个带 set_string 的键都必须真的写进对应字段：
    /// 建一个全空 AppConfig，逐键写入哨兵值后用 get() 回读。
    /// 字段错绑（复制描述符时漏改 setter）在这里直接暴露。
    #[test]
    fn descriptor_setters_write_their_own_field() {
        let keys: Vec<&str> = KEY_DESCRIPTORS.iter().map(|d| d.key).collect();
        let mut config = AppConfig::default();

        for key in keys {
            let sentinel = format!("sentinel-{}", key);
            let d = descriptor(key).expect("descriptor 存在");
            let setter = d.set_string.expect("表内键都有 set_string");
            setter(&mut config, sentinel.clone());
            assert_eq!(
                crate::domain::config::read_field_for_test(&config, key),
                sentinel,
                "键 {} 的 setter 没有写入自己的字段",
                key
            );
        }
    }

    /// is_encrypted 判定与表内声明一致（防呆：两者曾经是两份数据）。
    #[test]
    fn encrypted_flag_matches_table() {
        for d in KEY_DESCRIPTORS {
            assert_eq!(is_encrypted(d.key), d.encrypted, "键 {}", d.key);
        }
    }
}
