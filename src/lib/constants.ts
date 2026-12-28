// src/lib/constants.ts

export const EVENTS = {
  TRANSLATION_LOADING: "translation-loading",
  TRANSLATION_RESULT: "translation-result",
  TRANSLATION_ERROR: "translation-error",
  /** 落盘 worker 成功写入一条历史记录后广播；历史窗口与设置仪表盘据此刷新 */
  HISTORY_CHANGED: "history-changed",
  /** 文稿任务进度/终态；payload 携带 job_id 与 revision，前端丢弃过时事件 */
  DOCUMENT_PROGRESS: "document-progress",
  /** 跨窗口同步收起共享业务 Toast；payload 为 { key: string } */
  TOAST_DISMISS: "toast-dismiss",
} as const;

export const SUPPORTED_LANGUAGES = [
  { code: "zh",    name: "简体中文",   flag: "🇨🇳" },
  { code: "zh-tw", name: "繁體中文",   flag: "🇹🇼" },
  { code: "en",    name: "English",   flag: "🇺🇸" },
  { code: "ja",    name: "日本語",     flag: "🇯🇵" },
  { code: "ko",    name: "한국어",     flag: "🇰🇷" },
  { code: "fr",    name: "Français",  flag: "🇫🇷" },
  { code: "de",    name: "Deutsch",   flag: "🇩🇪" },
  { code: "es",    name: "Español",   flag: "🇪🇸" },
  { code: "ru",    name: "Русский",   flag: "🇷🇺" },
  { code: "pt",    name: "Português", flag: "🇵🇹" },
  { code: "it",    name: "Italiano",  flag: "🇮🇹" },
  { code: "ar",    name: "العربية",   flag: "🇸🇦" },
] as const;

/** 翻译源完整元数据（用于设置面板与引导向导）。
 *  badgeFill 是徽标实心底色，白字压在其上必须 ≥4.5:1（旧 Tailwind 500 档
 *  只有 2.2–4.1:1，已统一加深）：blue #0058B3 6.89、purple #7E22CE 6.98、
 *  red #DC2626 4.83、green #15803D 5.02、gray #636366 5.99。 */
export const PROVIDERS = [
  {
    id: "tencent",
    name: "腾讯翻译",
    badge: "推荐",
    badgeFill: "#0058B3",
    dotColor: "#007AFF",
    freeQuota: "500 万字符/月",
    validationNote: "验证会发送一次极短的测试翻译（计入当月额度）",
    quality: "high",
    requiresApiKey: true,
    credentialFields: [
      { key: "tencent_secret_id",  label: "SecretId",  placeholder: "AKIDxxxxxxxx", type: "text" },
      { key: "tencent_secret_key", label: "SecretKey", placeholder: "xxxxxxxx",     type: "password" },
    ],
    setupUrl: "https://console.cloud.tencent.com/cam/capi",
    setupSteps: [
      "登录腾讯云控制台",
      "进入「访问管理 → API 密钥管理」",
      "点击「新建密钥」，复制 SecretId 和 SecretKey",
      "在腾讯云「机器翻译 TMT」控制台开通服务",
    ],
    description: "腾讯云机器翻译，中英互译质量优秀，每月 500 万免费字符",
  },
  {
    id: "deepl",
    name: "DeepL",
    badge: "高质量",
    badgeFill: "#7E22CE",
    dotColor: "#AF52DE",
    freeQuota: "50 万字符/月",
    validationNote: "验证查询 DeepL 用量接口，不消耗字符额度",
    quality: "highest",
    requiresApiKey: true,
    credentialFields: [
      { key: "deepl_api_key", label: "API Key", placeholder: "xxxx-xxxx-xxxx:fx", type: "password" },
    ],
    setupUrl: "https://www.deepl.com/pro-api",
    setupSteps: [
      "访问 deepl.com/pro-api",
      "注册免费账号，选择「DeepL API Free」",
      "在账号设置中找到「Authentication Key」",
      "复制 API Key（末尾含 :fx 为 Free 版）",
    ],
    description: "欧美语言翻译质量顶尖，每月 50 万免费字符，超出付费",
  },
  {
    id: "baidu",
    name: "百度翻译",
    badge: "中文优化",
    badgeFill: "#DC2626",
    dotColor: "#FF3B30",
    freeQuota: "100 万字符/月",
    validationNote: "验证会发送一次极短的测试翻译（计入当月额度）",
    quality: "high",
    requiresApiKey: true,
    credentialFields: [
      { key: "baidu_app_id",     label: "APP ID",     placeholder: "2015xxxxx",  type: "text" },
      { key: "baidu_secret_key", label: "密钥",       placeholder: "xxxxxxxxxx", type: "password" },
    ],
    setupUrl: "https://fanyi-api.baidu.com/",
    setupSteps: [
      "访问百度翻译开放平台，注册账号",
      "进入「管理控制台 → 通用翻译」",
      "创建应用，获取 APP ID 和密钥",
      "实名认证后每月享有 100 万免费字符",
    ],
    description: "百度翻译，中文语境理解优秀，适合中日韩互译",
  },
  {
    id: "youdao",
    name: "有道翻译",
    badge: "备用",
    badgeFill: "#15803D",
    dotColor: "#34C759",
    freeQuota: "按量计费",
    validationNote: "验证会发送一次极短的测试翻译（消耗赠送额度）",
    quality: "medium",
    requiresApiKey: true,
    credentialFields: [
      { key: "youdao_app_key",    label: "应用 ID",   placeholder: "xxxxxxxxxx", type: "text" },
      { key: "youdao_app_secret", label: "应用密钥", placeholder: "xxxxxxxxxx", type: "password" },
    ],
    setupUrl: "https://ai.youdao.com/",
    setupSteps: [
      "访问有道智云，注册账号",
      "创建「自然语言翻译」应用",
      "获取应用 ID 和应用密钥",
      "新用户赠送 50 元体验金",
    ],
    description: "有道智云翻译，支持多语言，新用户有赠送额度",
  },
  {
    id: "google",
    name: "Google Translate",
    badge: "免费无限",
    badgeFill: "#636366",
    dotColor: "#8E8E93",
    freeQuota: "无限制（非官方）",
    validationNote: "无需配置凭证，无需验证",
    quality: "medium",
    requiresApiKey: false,
    credentialFields: [],
    setupUrl: "",
    setupSteps: [],
    description: "无需配置，开箱即用。作为其他翻译源的兜底备选",
  },
] as const;

export type ProviderId = typeof PROVIDERS[number]["id"];

/** 翻译源 ID → 显示名 */
export const PROVIDER_LABELS: Record<string, string> = {
  deepl:   "DeepL",
  tencent: "腾讯",
  baidu:   "百度",
  youdao:  "有道",
  google:  "Google",
  // 非翻译源：所有翻译源都连不上时由本地缓存提供结果
  cache:   "本地缓存",
  // 非翻译源：复制的内容本身就是目标语言，后端原样返回（coordinator "none"）
  none:    "无需翻译",
};

export const ERROR_MESSAGES: Record<string, string> = {
  EMPTY_TEXT:          "请先输入要翻译的内容",
  NON_TEXT_CONTENT:    "暂只支持翻译文字内容",
  SAME_LANGUAGE:       "源语言与目标语言相同，无需翻译",
  SENSITIVE_CONTENT_BLOCKED: "内容可能包含密码、密钥等敏感信息，未发送到翻译服务",
  NETWORK_ERROR:       "网络连接失败，请检查网络后重试",
  AUTH_ERROR:          "翻译服务密钥无效，请到「设置 → 翻译源」检查",
  RATE_LIMIT:          "请求过于频繁，请稍后再试",
  QUOTA_EXHAUSTED:     "当前翻译服务的免费额度已用完，请更换翻译源或稍后再试",
  TIMEOUT:             "翻译超时，请重试",
  PROVIDER_REJECTED:   "翻译服务暂不支持这段内容或语言组合",
  // 计划第 31 节：不要把 DeepL timeout / Tencent 429 / Baidu 503 这类
  // 内部细节丢给普通用户。用户只需知道"暂时连不上、会自己恢复"。
  ALL_PROVIDERS_FAILED:"暂时无法连接翻译服务，请检查网络后重试",
  CLIPBOARD_ERROR:     "无法读取剪贴板，请重试",
  DATABASE_ERROR:      "读写本地数据失败，请重启应用后重试",
  CONFIG_ERROR:        "操作未能完成，请重试",
  // 后端导入失败的具体原因（格式不支持、文件过大、扫描件无文本层等）
  // 会随 message 一并下发，工作区优先展示它；这里是缺失时的兜底文案。
  DOCUMENT_IMPORT_FAILED: "无法导入文档，请确认文件格式正确且不超过 32 MB",
  DOCUMENT_EXPORT_FAILED: "无法保存文件，请检查保存位置是否可写、文件是否正被其他程序打开",
  CONFIG_SIDE_EFFECT_FAILED: "设置已保存，但部分项目未生效，请重试",
  // 计划第 52 节：error code ≠ user message。以下错误码原先缺席，
  // 会把 Rust 的 to_string() 原样漏进浮窗/设置面板。
  STORAGE_UNAVAILABLE: "本地历史记录暂时无法使用，翻译功能不受影响",
  DB_MIGRATION_FAILED: "本地数据需要修复，请重启应用",
  WINDOW_ERROR:        "窗口操作失败，请重试",
  CRYPTO_ERROR:        "已保存的密钥无法读取，请到「设置 → 翻译源」重新输入",
  SERDE_ERROR:         "数据读取异常，请重试",
  CONNECT_ERROR:       "无法连接翻译服务，请检查网络",
  PROTOCOL_ERROR:      "翻译服务暂时异常，请稍后重试",
  UNKNOWN:             "翻译失败，请重试",
};

export const LANG_NAMES: Record<string, string> = {
  zh: "中文", "zh-tw": "繁中", en: "英语", ja: "日语",
  ko: "韩语", fr: "法语", de: "德语", es: "西语",
  ru: "俄语", pt: "葡语", it: "意语", ar: "阿语", auto: "自动",
};

export function getLangName(code: string): string {
  return LANG_NAMES[code.toLowerCase()] ?? code.toUpperCase();
}
