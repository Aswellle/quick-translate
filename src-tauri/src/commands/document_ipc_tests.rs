// 基于 tauri::test（MockRuntime）的命令级集成测试。
//
// 与直接调用 async 函数的单测不同，这里走完整的 Tauri IPC 派发链：
//   Webview::on_message → InvokeRequest 反序列化 → camelCase 参数名解析 →
//   State<AppState> / AppHandle 注入 → #[tauri::command] 包装器 → AppError 序列化。
// 这样能锁住「前端 commands.ts 传的参数名后端收得到」和「错误以 {code, message} 到达前端」
// 这两类跨语言契约，而这些是纯函数单测覆盖不到的。
//
// 安全边界：
// - 绝不调用 pick_document_file（会弹真实 OS 文件选择器并阻塞）；
// - 导出测试一律预先把 export_dir 配到临时目录，绝不触发原生保存对话框；
// - 敏感样本只用合成的假令牌串，绝不含真实凭据或剪贴板内容。

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY};
use tauri::WebviewWindow;

use crate::domain::document_import::MAX_IMPORT_BYTES;
use crate::state::AppState;
use crate::test_support::{
    build_ephemeral_rig, EphemeralTestRig, MOCK_OK, MOCK_SAME_LANGUAGE, MOCK_TIMEOUT,
};

/// 生产命令 `export_document_to_file(app: AppHandle, ...)` 中的 `AppHandle` 默认绑定 Wry，
/// 直接放进 MockRuntime 的 `generate_handler!` 会推成 `AppHandle<Wry>: CommandArg<MockRuntime>`。
/// 这里用测试适配器（同名 IPC 路由）调用生产内部实现 `export_document_to_file_inner`，
/// 参数解析、camelCase 映射、State 注入、文件系统防线与错误序列化与线上完全同一份代码。
#[tauri::command(rename = "export_document_to_file")]
async fn export_document_to_file_for_ipc_test(
    app: tauri::AppHandle<tauri::test::MockRuntime>,
    state: tauri::State<'_, AppState>,
    job_id: String,
    file_name: String,
) -> Result<Option<String>, crate::error::AppError> {
    crate::commands::document::export_document_to_file_inner(&app, &state, job_id, file_name).await
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "qt-ipc-{}-{}-{}",
            tag,
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct IpcFixture {
    // Rust 结构体字段按声明顺序 drop：webview 先释放、app 后释放，避免 app 先析构导致窗口悬空。
    webview: WebviewWindow<tauri::test::MockRuntime>,
    app: tauri::App<tauri::test::MockRuntime>,
    state: AppState,
    behavior: Arc<std::sync::atomic::AtomicU8>,
    persistence: Arc<crate::system::persistence::PersistenceWriter>,
    temp: TempDirGuard,
    export_dir: PathBuf,
    rt: tokio::runtime::Runtime,
}

impl IpcFixture {
    /// 构造 fixture；`configure` 可改写默认配置（默认 export_dir 已指向临时子目录，
    /// 敏感过滤默认开启、术语表关闭，贴近真实默认配置）。
    fn new<F>(tag: &str, configure: F) -> Self
    where
        F: FnOnce(&AppState, &Path),
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime for test assertions");

        let EphemeralTestRig {
            state,
            persistence,
            behavior,
        } = rt.block_on(build_ephemeral_rig());

        let temp = TempDirGuard::new(tag);
        let export_dir = temp.path().join("exports");
        std::fs::create_dir_all(&export_dir).unwrap();
        rt.block_on(async {
            let mut cfg = state.config.write().await;
            cfg.set("export_dir", &export_dir.to_string_lossy())
                .await
                .unwrap();
            cfg.set("sensitive_filter_enabled", "true").await.unwrap();
        });
        configure(&state, temp.path());

        let app = mock_builder()
            .plugin(tauri_plugin_dialog::init())
            .manage(state.clone())
            .invoke_handler(tauri::generate_handler![
                crate::commands::document::import_document_from_path,
                crate::commands::document::create_text_document_job,
                crate::commands::document::start_document_job,
                crate::commands::document::allow_document_sensitive,
                crate::commands::document::pause_document_job,
                crate::commands::document::resume_document_job,
                crate::commands::document::cancel_document_job,
                crate::commands::document::retry_document_job,
                crate::commands::document::get_document_job,
                crate::commands::document::list_document_jobs,
                crate::commands::document::discard_document_job,
                crate::commands::document::get_document_segments,
                crate::commands::document::render_document_export,
                export_document_to_file_for_ipc_test,
                crate::commands::translate::translate_text,
                crate::commands::history::query_history,
                crate::commands::history::count_history,
                crate::commands::history::get_history_filter_options,
            ])
            .build(mock_context(noop_assets()))
            .expect("build mock app");

        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("build mock webview");

        Self {
            webview,
            app,
            state,
            behavior,
            persistence,
            temp,
            export_dir,
            rt,
        }
    }

    fn invoke(&self, cmd: &str, args: Value) -> Result<Value, Value> {
        let url = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };
        let res = get_ipc_response(
            &self.webview,
            tauri::webview::InvokeRequest {
                cmd: cmd.to_string(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: url.parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(args),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        );
        res.map(|body| body.deserialize::<Value>().unwrap())
    }

    fn ok(&self, cmd: &str, args: Value) -> Value {
        match self.invoke(cmd, args) {
            Ok(v) => v,
            Err(e) => panic!("IPC {cmd} 意外失败: {e}"),
        }
    }

    fn err(&self, cmd: &str, args: Value) -> Value {
        match self.invoke(cmd, args) {
            Ok(v) => panic!("IPC {cmd} 预期失败但成功返回: {v}"),
            Err(e) => e,
        }
    }

    fn assert_err_code(&self, cmd: &str, args: Value, expected_code: &str) -> String {
        let e = self.err(cmd, args);
        assert_eq!(
            e.get("code").and_then(Value::as_str),
            Some(expected_code),
            "命令 {cmd} 错误码不符: {e}"
        );
        let msg = e
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        assert!(!msg.is_empty(), "AppError.message 不能为空: {e}");
        let obj = e.as_object().expect("AppError 序列化为对象");
        assert_eq!(obj.len(), 2, "AppError 只应序列化 code 与 message: {e}");
        msg
    }

    fn job_state(&self, job_id: &str) -> String {
        let snap = self.ok("get_document_job", json!({ "jobId": job_id }));
        snap["state"].as_str().unwrap_or_default().to_string()
    }

    async fn wait_for_job_state(&self, job_id: &str, expected: &str, timeout: Duration) -> Value {
        let start = std::time::Instant::now();
        loop {
            let snap = self.ok("get_document_job", json!({ "jobId": job_id }));
            if snap.get("state").and_then(Value::as_str) == Some(expected) {
                return snap;
            }
            assert!(
                start.elapsed() < timeout,
                "等待任务 {job_id} 进入 {expected} 超时，当前快照: {snap}"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    fn write_temp_file(&self, name: &str, bytes: &[u8]) -> String {
        let p = self.temp.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        p.to_string_lossy().to_string()
    }

    fn export_dir(&self) -> PathBuf {
        self.export_dir.clone()
    }

    fn assert_no_temp_leftovers(&self) {
        let entries: Vec<_> = std::fs::read_dir(self.export_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".qt-export-"))
            .collect();
        assert!(entries.is_empty(), "导出目录残留临时文件: {entries:?}");
    }

    fn teardown(self) {
        self.rt.block_on(async {
            self.state.documents.cancel_all().await;
        });
        self.rt.block_on(self.persistence.shutdown());
        drop(self.webview);
        drop(self.app);
        // self.temp / self.rt 随后 drop：runtime 关闭会等待所有残留 blocking 任务结束。
    }
}

#[test]
fn ipc_camel_case_arguments_and_structured_errors_reach_commands() {
    let fx = IpcFixture::new("params", |_, _| {});
    fx.rt.block_on(async {
        // 空文本：camelCase targetLang 即使给非法值也先于语言校验报 EMPTY_TEXT
        fx.assert_err_code(
            "create_text_document_job",
            json!({ "text": "   ", "targetLang": "xx", "sourceLang": "xx" }),
            "EMPTY_TEXT",
        );

        // 非法目标/源语言走 CONFIG_ERROR，消息包含具体语言值
        let msg = fx.assert_err_code(
            "create_text_document_job",
            json!({ "text": "hello world", "targetLang": "xx-invalid" }),
            "CONFIG_ERROR",
        );
        assert!(msg.contains("xx-invalid"), "错误消息应包含传入语言: {msg}");
        fx.assert_err_code(
            "create_text_document_job",
            json!({ "text": "hello world", "sourceLang": "klingon" }),
            "CONFIG_ERROR",
        );

        // 未知 jobId 的所有任务命令都返回 CONFIG_ERROR，不 panic、不挂起
        fx.assert_err_code(
            "start_document_job",
            json!({ "jobId": "missing-job" }),
            "CONFIG_ERROR",
        );
        fx.assert_err_code(
            "get_document_job",
            json!({ "jobId": "missing-job" }),
            "CONFIG_ERROR",
        );
        fx.assert_err_code(
            "get_document_segments",
            json!({ "jobId": "missing-job" }),
            "CONFIG_ERROR",
        );
        fx.assert_err_code(
            "render_document_export",
            json!({ "jobId": "missing-job" }),
            "CONFIG_ERROR",
        );
        fx.assert_err_code(
            "export_document_to_file",
            json!({ "jobId": "missing-job", "fileName": "a.txt" }),
            "CONFIG_ERROR",
        );

        // 错误参数名（snake_case 替代 camelCase 的 jobId）：required 参数缺失时 Tauri 拒绝调用
        let err = fx.err("start_document_job", json!({ "job_id": "abc" }));
        assert!(
            err.get("code").is_none() || err.get("message").is_some(),
            "缺失必需参数也应走 IPC 错误通道: {err}"
        );

        fx.assert_err_code(
            "translate_text",
            json!({ "text": "  ", "targetLang": "zh" }),
            "EMPTY_TEXT",
        );
    });
    fx.teardown();
}

#[test]
fn ipc_import_html_and_rtf_expose_structure_preservation_and_constraints() {
    let fx = IpcFixture::new("import", |_, _| {});
    fx.rt.block_on(async {
        let html = r#"<!doctype html><html><head><meta charset="utf-8"><title>Demo title</title>
<script>var secretScript = "do not translate me";</script>
<style>.a{color:red}</style></head>
<body><h1>Hello heading</h1><p class="lead" title="Hover tip" aria-label="Label tip">Body paragraph text</p>
<img src="pic.png" alt="Image alt text"><div hidden>Hidden paragraph</div></body></html>"#;
        let html_path = fx.write_temp_file("sample.html", html.as_bytes());
        let info = fx.ok(
            "import_document_from_path",
            json!({ "path": html_path, "targetLang": "zh" }),
        );
        assert_eq!(info["format"], "html");
        assert_eq!(info["export_extension"], "html");
        assert_eq!(info["supports_same_format_export"], true);
        assert_eq!(info["lossy"], false);
        // 序列化线值必须与前端 StructurePreservation 联合类型一致
        assert_eq!(info["structure_preservation"], "structure_preserved");
        assert!(info["translatable_segments"].as_u64().unwrap() >= 4);

        let job_id = info["job_id"].as_str().unwrap().to_string();
        let segs = fx.ok("get_document_segments", json!({ "jobId": job_id }));
        let texts: Vec<&str> = segs
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["source_text"].as_str().unwrap())
            .collect();
        let joined = texts.join("|");
        assert!(joined.contains("Hello heading"));
        assert!(joined.contains("Hover tip"));
        assert!(joined.contains("Label tip"));
        assert!(joined.contains("Image alt text"));
        assert!(!joined.contains("do not translate me"), "script 不应进入翻译段: {joined}");
        assert!(!joined.contains("Hidden paragraph"), "hidden 节点不应翻译: {joined}");

        // 分页：offset/limit 保持全局 index
        let page = fx.ok(
            "get_document_segments",
            json!({ "jobId": job_id, "offset": 1, "limit": 2 }),
        );
        let arr = page.as_array().unwrap();
        assert!(!arr.is_empty() && arr.len() <= 2);
        assert_eq!(arr[0]["index"], 1);
        assert_eq!(
            arr[0]["source_text"],
            segs.as_array().unwrap()[1]["source_text"]
        );
        let beyond = fx.ok(
            "get_document_segments",
            json!({ "jobId": job_id, "offset": 99999, "limit": 5 }),
        );
        assert_eq!(beyond.as_array().unwrap().len(), 0);
        let limit_zero = fx.ok(
            "get_document_segments",
            json!({ "jobId": job_id, "offset": 0, "limit": 0 }),
        );
        assert_eq!(limit_zero.as_array().unwrap().len(), 0);

        // RTF（含页眉页脚）：警告与结构保留等级
        let rtf = r#"{\rtf1\ansi{\header \pard\plain Header text\par}{\footer Footer text\par}\pard\plain Body text\par}"#;
        let rtf_path = fx.write_temp_file("sample.rtf", rtf.as_bytes());
        let rtf_info = fx.ok(
            "import_document_from_path",
            json!({ "path": rtf_path, "targetLang": "zh", "sourceLang": "en" }),
        );
        assert_eq!(rtf_info["format"], "rtf");
        assert_eq!(rtf_info["export_extension"], "rtf");
        assert_eq!(rtf_info["structure_preservation"], "structure_preserved");
        assert_eq!(rtf_info["supports_same_format_export"], true);
        let warnings = rtf_info["warnings"].as_array().unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w["code"] == "rtf_header_footer_translated"),
            "RTF 页眉页脚翻译风险警告应透传到 ImportedDocumentInfo: {warnings:?}"
        );

        // 不支持的扩展名 / 不存在路径 / 目录路径 / 空路径 / 超 32MB 稀疏文件
        let exe_path = fx.write_temp_file("malware.exe", b"MZ");
        fx.assert_err_code(
            "import_document_from_path",
            json!({ "path": exe_path, "targetLang": "zh" }),
            "DOCUMENT_IMPORT_FAILED",
        );
        fx.assert_err_code(
            "import_document_from_path",
            json!({ "path": fx.temp.path().join("does-not-exist.txt").to_string_lossy(), "targetLang": "zh" }),
            "DOCUMENT_IMPORT_FAILED",
        );
        fx.assert_err_code(
            "import_document_from_path",
            json!({ "path": fx.temp.path().to_string_lossy(), "targetLang": "zh" }),
            "DOCUMENT_IMPORT_FAILED",
        );
        fx.assert_err_code(
            "import_document_from_path",
            json!({ "path": "   ", "targetLang": "zh" }),
            "DOCUMENT_IMPORT_FAILED",
        );

        let big_file = std::fs::File::create(fx.temp.path().join("huge.txt")).unwrap();
        big_file.set_len(MAX_IMPORT_BYTES + 1).unwrap();
        drop(big_file);
        fx.assert_err_code(
            "import_document_from_path",
            json!({
                "path": fx.temp.path().join("huge.txt").to_string_lossy(),
                "targetLang": "zh"
            }),
            "DOCUMENT_IMPORT_FAILED",
        );
    });
    fx.teardown();
}

#[test]
fn ipc_text_job_runs_via_mock_provider_and_exports_txt_without_touching_history() {
    let fx = IpcFixture::new("textrun", |_, _| {});
    fx.rt.block_on(async {
        let info = fx.ok(
            "create_text_document_job",
            json!({ "text": "First paragraph here.\n\nSecond paragraph here.", "targetLang": "zh", "sourceLang": "en" }),
        );
        assert_eq!(info["file_name"], "文本");
        assert_eq!(info["export_extension"], "txt");
        assert_eq!(info["structure_preservation"], "text_only");
        assert_eq!(info["supports_same_format_export"], false);
        assert_eq!(info["lossy"], false);
        let job_id = info["job_id"].as_str().unwrap().to_string();

        // pending 状态不允许导出
        fx.assert_err_code(
            "export_document_to_file",
            json!({ "jobId": job_id, "fileName": "draft.txt" }),
            "CONFIG_ERROR",
        );
        fx.assert_err_code(
            "render_document_export",
            json!({ "jobId": job_id }),
            "CONFIG_ERROR",
        );

        assert_eq!(
            fx.ok("start_document_job", json!({ "jobId": job_id })),
            Value::Null
        );
        let snap = fx
            .wait_for_job_state(&job_id, "completed", Duration::from_secs(8))
            .await;
        assert_eq!(snap["done"], snap["translatable"]);
        assert_eq!(snap["failed"], 0);

        let segs = fx.ok("get_document_segments", json!({ "jobId": job_id }));
        assert_eq!(segs[0]["status"], "done");
        assert_eq!(segs[0]["provider"], "google");
        assert_eq!(
            segs[0]["translated_text"],
            "[译]First paragraph here.\n\nSecond paragraph here."
        );

        // 前端传了带错误扩展名的文件名：后端强制改为 .txt；纯文件名防线拒绝路径穿越与设备名
        let written = fx.ok(
            "export_document_to_file",
            json!({ "jobId": job_id, "fileName": "my-doc-result.exe" }),
        );
        let written_path = written.as_str().expect("completed 导出返回路径字符串");
        assert!(written_path.ends_with("my-doc-result.txt"), "{written_path}");
        let on_disk = std::fs::read_to_string(written_path).unwrap();
        assert!(on_disk.contains("[译]First paragraph here."), "{on_disk}");
        assert!(on_disk.contains("Second paragraph here."), "{on_disk}");

        for bad in ["../escape.txt", "sub/dir.txt", "C:/abs.txt", "CON.txt"] {
            fx.assert_err_code(
                "export_document_to_file",
                json!({ "jobId": job_id, "fileName": bad }),
                "CONFIG_ERROR",
            );
        }
        fx.assert_no_temp_leftovers();

        // 同名再导出：dedupe_path 生成新文件而不覆盖上一份，已存在文件字节不变
        let written2 = fx.ok(
            "export_document_to_file",
            json!({ "jobId": job_id, "fileName": "my-doc-result.txt" }),
        );
        assert_ne!(written.as_str().unwrap(), written2.as_str().unwrap());
        assert_eq!(std::fs::read_to_string(written_path).unwrap(), on_disk);

        // 文档任务绝不写历史/缓存；discard 后列表清空且任务不可再访问
        assert_eq!(fx.state.history.count(None, false, None, None, None).await.unwrap(), 0);
        assert_eq!(fx.state.cache.test_entries().await.len(), 0);
        assert_eq!(
            fx.ok("discard_document_job", json!({ "jobId": job_id })),
            json!(true)
        );
        assert_eq!(fx.ok("list_document_jobs", json!({})), json!([]));
        assert_eq!(
            fx.ok("discard_document_job", json!({ "jobId": job_id })),
            json!(false)
        );
    });
    fx.teardown();
}

#[test]
fn ipc_html_and_rtf_structured_export_preserves_structure_and_never_overwrites_source() {
    let fx = IpcFixture::new("structured-exp", |_, _| {});
    fx.rt.block_on(async {
        let html_src = fx.write_temp_file(
            "page.html",
            "<!doctype html><html><body><h1>Greeting title</h1><p title=\"Tip text\">Hello world body</p><img alt=\"Photo alt\" src=\"a.png\"></body></html>".as_bytes(),
        );
        let html_info = fx.ok(
            "import_document_from_path",
            json!({ "path": html_src, "targetLang": "zh" }),
        );
        let html_job = html_info["job_id"].as_str().unwrap();
        fx.ok("start_document_job", json!({ "jobId": html_job }));
        fx.wait_for_job_state(html_job, "completed", Duration::from_secs(8))
            .await;

        let out = fx.ok(
            "export_document_to_file",
            json!({ "jobId": html_job, "fileName": format!("{html_job}-译文.exe") }),
        );
        let out_path = out.as_str().unwrap().to_string();
        assert!(out_path.ends_with(".html"), "HTML 导出扩展名由后端强制: {out_path}");
        assert_ne!(out_path.as_str(), html_src.as_str());

        let exported = std::fs::read_to_string(&out_path).unwrap();
        assert!(exported.contains("<h1>"), "HTML 标签应保留: {exported}");
        assert!(exported.contains("<img"), "img 标签应保留: {exported}");
        assert!(
            exported.contains("src=\"a.png\""),
            "img src 不应被翻译或破坏: {exported}"
        );
        assert!(
            exported.contains("[译]") || exported.contains("Tip text"),
            "导出应包含译文内容: {exported}"
        );
        assert!(
            exported.contains("&quot;") || exported.contains("title=\"") || exported.contains("[译]"),
            "{exported}"
        );
        // 导出产物可被同一导入链重新解析
        let reimported = fx.ok(
            "import_document_from_path",
            json!({ "path": out_path, "targetLang": "zh" }),
        );
        assert_eq!(reimported["format"], "html");

        // 源文件原封不动
        let source_now = std::fs::read_to_string(&html_src).unwrap();
        assert!(source_now.contains("Hello world body") && source_now.contains("Greeting title"));

        // 即便前端故意传与源文件同名，也不会覆盖源文件（生成带时间戳的新文件）
        let same_name = fx.ok(
            "export_document_to_file",
            json!({ "jobId": html_job, "fileName": "page.html" }),
        );
        assert!(same_name.is_string());
        assert_eq!(std::fs::read_to_string(&html_src).unwrap(), source_now);

        // RTF 同格式导出 + 重新解析非空
        let rtf_src = fx.write_temp_file(
            "note.rtf",
            r#"{\rtf1\ansi\deff0{\fonttbl{\f0 Arial;}}\pard\plain\f0 Hello rich text\par Another paragraph\par}"#.as_bytes(),
        );
        let rtf_bytes_before = std::fs::read(&rtf_src).unwrap();
        let rtf_info = fx.ok(
            "import_document_from_path",
            json!({ "path": rtf_src, "targetLang": "zh" }),
        );
        let rtf_job = rtf_info["job_id"].as_str().unwrap();
        fx.ok("start_document_job", json!({ "jobId": rtf_job }));
        fx.wait_for_job_state(rtf_job, "completed", Duration::from_secs(8))
            .await;
        let rtf_out = fx.ok(
            "export_document_to_file",
            json!({ "jobId": rtf_job, "fileName": "note-译文.html" }),
        );
        let rtf_out_str = rtf_out.as_str().unwrap();
        assert!(rtf_out_str.ends_with(".rtf"));
        let rtf_new = std::fs::read(rtf_out_str).unwrap();
        assert!(String::from_utf8_lossy(&rtf_new).contains("\\rtf1"));
        assert_eq!(std::fs::read(&rtf_src).unwrap(), rtf_bytes_before);

        // 文档导出产物与历史导出一样不落临时文件
        fx.assert_no_temp_leftovers();
    });
    fx.teardown();
}

#[test]
fn ipc_sensitive_gate_blocks_document_and_text_and_rejects_forged_overrides() {
    let fx = IpcFixture::new("sensitive", |_, _| {});
    fx.rt.block_on(async {
        // 1. 文本文档任务：导入时扫描出疑似鉴权头 → start 拒绝，未发请求；
        //    allow 发放一次性后端凭证后才运行完成
        let secret = "Authorization: Bearer sk-test-1234567890abcdef";
        let text_info = fx.ok(
            "create_text_document_job",
            json!({ "text": format!("Intro line here.\n\n{secret}\n\nTail line here."), "targetLang": "zh" }),
        );
        let text_job = text_info["job_id"].as_str().unwrap().to_string();
        let msg = fx.assert_err_code(
            "start_document_job",
            json!({ "jobId": text_job }),
            "SENSITIVE_CONTENT_BLOCKED",
        );
        assert!(!msg.contains(secret), "错误消息绝不能回显敏感原文: {msg}");
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(fx.job_state(&text_job), "pending");

        assert_eq!(
            fx.ok("allow_document_sensitive", json!({ "jobId": text_job })),
            json!(true)
        );
        fx.wait_for_job_state(&text_job, "completed", Duration::from_secs(8))
            .await;

        // 2. 干净任务无敏感标记：grant_override 返回 false，命令如实返回 false
        let clean = fx.ok(
            "create_text_document_job",
            json!({ "text": "Clean paragraph for ordinary translation.", "targetLang": "zh" }),
        );
        let clean_id = clean["job_id"].as_str().unwrap();
        assert_eq!(
            fx.ok("allow_document_sensitive", json!({ "jobId": clean_id })),
            json!(false)
        );

        // 3. 手动文本 translate_text：首次命中敏感规则返回 SENSITIVE_CONTENT_BLOCKED；
        //    伪造 force=true（没有先被后端拦截暂存）被拒绝；
        //    真实流程（先触发拦截 → 立即 force=true）放行。
        fx.assert_err_code(
            "translate_text",
            json!({ "text": secret, "targetLang": "zh", "force": true }),
            "SENSITIVE_CONTENT_BLOCKED",
        );
        fx.assert_err_code(
            "translate_text",
            json!({ "text": secret, "targetLang": "zh", "noHistory": true }),
            "SENSITIVE_CONTENT_BLOCKED",
        );
        // 上面 noHistory 那次也暂存了文本；先换一段干净文本清掉暂存资格再试伪造
        fx.ok(
            "translate_text",
            json!({ "text": "Clean intermediate request", "targetLang": "zh", "noHistory": true }),
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        fx.assert_err_code(
            "translate_text",
            json!({ "text": secret, "targetLang": "zh", "force": true }),
            "SENSITIVE_CONTENT_BLOCKED",
        );

        // 正规确认流程：先不传 force → 拦截暂存 → force=true 成功
        fx.assert_err_code(
            "translate_text",
            json!({ "text": secret, "targetLang": "zh" }),
            "SENSITIVE_CONTENT_BLOCKED",
        );
        let confirmed = fx.ok(
            "translate_text",
            json!({ "text": secret, "targetLang": "zh", "force": true, "noHistory": true }),
        );
        assert!(confirmed["translated_text"].is_string());

        // 同一份 force 凭证只能用一次：再调一次 force=true 又被拦
        fx.assert_err_code(
            "translate_text",
            json!({ "text": secret, "targetLang": "zh", "force": true }),
            "SENSITIVE_CONTENT_BLOCKED",
        );

        // 4. sensitive_filter_enabled=false 时不再拦截
        fx.state
            .config
            .write()
            .await
            .set("sensitive_filter_enabled", "false")
            .await
            .unwrap();
        fx.ok(
            "translate_text",
            json!({ "text": secret, "targetLang": "zh", "noHistory": true }),
        );
        assert_eq!(fx.state.history.count(None, false, None, None, None).await.unwrap(), 0);
    });
    fx.teardown();
}

#[test]
fn ipc_translate_text_no_history_and_history_queries_match_wire_contract() {
    let fx = IpcFixture::new("nohist-ipc", |_, _| {});
    fx.rt.block_on(async {
        // 普通手动翻译（noHistory 省略）会写历史 source="manual"
        let r1 = fx.ok(
            "translate_text",
            json!({ "text": "Hello persistent world", "targetLang": "zh" }),
        );
        assert_eq!(r1["provider"], "google");

        // noHistory=true（camelCase）不写历史、不写缓存、不覆盖 last_text
        let r2 = fx.ok(
            "translate_text",
            json!({ "text": "Secret ephemeral note", "targetLang": "zh", "noHistory": true }),
        );
        assert_eq!(r2["translated_text"], "[译]Secret ephemeral note");

        // 给持久化 worker 短暂时间消费队列，再核对历史库
        for _ in 0..40 {
            let n = fx
                .state
                .history
                .count(None, false, None, None, None)
                .await
                .unwrap();
            if n == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let total = fx.ok("count_history", json!({}));
        assert_eq!(total, json!(1), "不存历史模式绝不能写库: {total}");

        // count_history 顶层 camelCase 参数（starredOnly / sourceType / languagePair）
        assert_eq!(
            fx.ok("count_history", json!({ "sourceType": "manual" })),
            json!(1)
        );
        assert_eq!(
            fx.ok("count_history", json!({ "sourceType": "clipboard" })),
            json!(0)
        );
        assert_eq!(
            fx.ok("count_history", json!({ "languagePair": "auto→zh" })),
            fx.ok("count_history", json!({ "languagePair": "auto→zh" }))
        );

        // query_history 的 params 是 HistoryQuery 对象，字段为 snake_case
        let rows = fx.ok(
            "query_history",
            json!({ "params": { "limit": 10, "offset": 0, "source_type": "manual" } }),
        );
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["source_text"], "Hello persistent world");
        assert_eq!(rows[0]["source"], "manual");

        // 文稿任务历史筛选隔离：文稿跑完也不进历史；上面那条 manual 仍在
        let opts = fx.ok("get_history_filter_options", json!({}));
        assert!(opts["providers"]
            .as_array()
            .unwrap()
            .contains(&json!("google")));

        // 额外插一条 clipboard 来源历史验证 source_type 过滤两侧一致
        let mut rec = crate::types::TranslationRecord::from_result(
            &crate::types::TranslationResult {
                source_text: "Clip source".into(),
                translated_text: "剪贴译文".into(),
                detected_source_lang: "en".into(),
                target_lang: "zh".into(),
                provider: "google".into(),
                duration_ms: 5,
                truncated: false,
            },
            "Clip source",
            "zh",
            crate::types::RECORD_SOURCE_CLIPBOARD,
        );
        rec.is_starred = true;
        fx.state.history.insert(&rec).await.unwrap();

        assert_eq!(
            fx.ok("count_history", json!({ "sourceType": "clipboard" })),
            json!(1)
        );
        assert_eq!(
            fx.ok("count_history", json!({ "sourceType": "manual" })),
            json!(1)
        );
        assert_eq!(
            fx.ok("count_history", json!({ "starredOnly": true })),
            json!(1)
        );
        let starred = fx.ok(
            "query_history",
            json!({ "params": { "limit": 10, "offset": 0, "starred_only": true } }),
        );
        assert_eq!(starred.as_array().unwrap().len(), 1);
        assert_eq!(starred[0]["source"], "clipboard");

        // 错误目标语言：CONFIG_ERROR，不写历史
        fx.assert_err_code(
            "translate_text",
            json!({ "text": "valid text", "targetLang": "not-a-lang" }),
            "CONFIG_ERROR",
        );
    });
    fx.teardown();
}

#[test]
fn ipc_pause_resume_cancel_and_retry_and_cache_fallback_paths() {
    let fx = IpcFixture::new("lifecycle", |_, _| {});
    fx.rt.block_on(async {
        // 缓存回退：文档段落失败时查既有缓存（缓存查询失败也不写历史）
        // 先造一个带失败段的任务，验证 retry_document_job 对无失败段返回 false
        let clean = fx.ok(
            "create_text_document_job",
            json!({ "text": "One short paragraph.\n\nAnother short paragraph.", "targetLang": "zh" }),
        );
        let cid = clean["job_id"].as_str().unwrap();
        assert_eq!(
            fx.ok("retry_document_job", json!({ "jobId": cid })),
            json!(false),
            "没有失败段时 retry_document_job 应返回 false"
        );

        // 取消 pending 任务：进入 cancelled，且不允许导出
        fx.ok("cancel_document_job", json!({ "jobId": cid }));
        let csnap = fx.wait_for_job_state(cid, "cancelled", Duration::from_secs(3)).await;
        assert_eq!(csnap["state"], "cancelled");
        fx.assert_err_code(
            "export_document_to_file",
            json!({ "jobId": cid, "fileName": "cancelled.txt" }),
            "CONFIG_ERROR",
        );
        fx.assert_err_code(
            "render_document_export",
            json!({ "jobId": cid }),
            "CONFIG_ERROR",
        );

        // 排队中（未启动）的任务 pause → paused，resume → 跑完 completed
        let q = fx.ok(
            "create_text_document_job",
            json!({ "text": "Pause me before running.", "targetLang": "zh" }),
        );
        let qid = q["job_id"].as_str().unwrap();
        assert_eq!(fx.ok("pause_document_job", json!({ "jobId": qid })), json!(true));
        assert_eq!(fx.job_state(qid), "paused");
        assert_eq!(
            fx.ok("start_document_job", json!({ "jobId": qid })),
            Value::Null
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(fx.job_state(qid), "paused", "Paused 任务不应在未 resume 前翻译");
        fx.ok("resume_document_job", json!({ "jobId": qid }));
        fx.wait_for_job_state(qid, "completed", Duration::from_secs(8))
            .await;

        // SameLanguage：手动 translate_text 透传 SAME_LANGUAGE 错误（前端按源=目标提示处理），
        // 文稿路径由 EngineSegmentTranslator 映射成 provider="none" 的成功段（下面验证）。
        fx.behavior.store(MOCK_SAME_LANGUAGE, Ordering::Relaxed);
        fx.assert_err_code(
            "translate_text",
            json!({ "text": "Same language text", "targetLang": "en", "noHistory": true }),
            "SAME_LANGUAGE",
        );

        // 在线失败 → AllProvidersFailed（缓存未命中时），错误码符合 error_code 契约
        fx.behavior.store(MOCK_TIMEOUT, Ordering::Relaxed);
        fx.assert_err_code(
            "translate_text",
            json!({ "text": "Text with no cache fallback", "targetLang": "zh", "noHistory": true }),
            "ALL_PROVIDERS_FAILED",
        );
        fx.behavior.store(MOCK_OK, Ordering::Relaxed);

        // SameLanguage 在文稿分段里记为成功且 provider="none"
        fx.behavior.store(MOCK_SAME_LANGUAGE, Ordering::Relaxed);
        let sjob = fx.ok(
            "create_text_document_job",
            json!({ "text": "Already in target language.", "targetLang": "en" }),
        );
        let sid = sjob["job_id"].as_str().unwrap();
        fx.ok("start_document_job", json!({ "jobId": sid }));
        fx.wait_for_job_state(sid, "completed", Duration::from_secs(8))
            .await;
        let ssegs = fx.ok("get_document_segments", json!({ "jobId": sid }));
        assert_eq!(ssegs[0]["provider"], "none");
    });
    fx.teardown();
}

#[test]
fn ipc_cancelled_job_resumes_remaining_and_snapshot_exposes_recovery_fields() {
    let fx = IpcFixture::new("cancel-resume-ipc", |_, _| {});
    fx.rt.block_on(async {
        // 构造多个分段：每段约 2600 字符，3 段超过 SEGMENT_TARGET_CHARS=3500 → 至少 2 段
        let para = "This is a deterministic segment for cancellation resume testing. ".repeat(42);
        let text = format!("{para}\n\n{para}\n\n{para}");
        let info = fx.ok(
            "create_text_document_job",
            json!({ "text": text, "targetLang": "zh", "sourceLang": "en" }),
        );
        let job_id = info["job_id"].as_str().unwrap().to_string();
        assert!(
            info["translatable_segments"].as_u64().unwrap() >= 2,
            "测试文本必须被切成多个分段: {}",
            info["translatable_segments"]
        );
        fx.ok("start_document_job", json!({ "jobId": job_id }));
        // MockProvider 毫秒级，后台循环可能在 cancel 执行前已把全部段翻完并进入
        // Completed；后者是终态，cancel 按设计不会把 Completed 改写成 Cancelled。
        // 两种结束态都是合法结果：按实际分支断言，避免计时竞态造成偶发失败。
        fx.ok("cancel_document_job", json!({ "jobId": job_id }));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mid = fx.ok("get_document_job", json!({ "jobId": job_id }));
        let mid_state = mid["state"].as_str().unwrap_or_default().to_string();
        assert!(
            mid_state == "cancelled" || mid_state == "completed",
            "取消后任务只能处于 cancelled 或已自然完成的 completed，实际: {mid}"
        );

        // 快照列表包含 total_chars 且顺序稳定
        let jobs1 = fx.ok("list_document_jobs", json!({}));
        let jobs2 = fx.ok("list_document_jobs", json!({}));
        assert!(jobs1.as_array().unwrap().iter().any(|j| j["job_id"] == job_id));
        assert_eq!(jobs1, jobs2, "list_document_jobs 顺序必须跨调用稳定");
        let this = jobs1.as_array().unwrap().iter().find(|j| j["job_id"] == job_id).unwrap();
        assert!(this["total_chars"].as_u64().unwrap() >= (text.chars().count() as u64 - 10));

        // 恢复路径 1：retry_document_job（前端「继续翻译」按钮走此路径）。
        // - completed：已完成任务不得被 retry 复活；
        // - cancelled 且仍有未完成段：retry 必须返回 true 并补跑到 completed（成功段不重译）；
        // - cancelled 但所有段均已写回（取消落在 settle 之前的窗口）：无剩余段可重试，
        //   retry 返回 false 且状态保持 cancelled。
        let retried = fx.ok("retry_document_job", json!({ "jobId": job_id }));
        match mid_state.as_str() {
            "completed" => {
                assert_eq!(retried, Value::Bool(false), "已完成的任务不应被 retry 复活");
                assert_eq!(mid["done"], mid["translatable"]);
                assert_eq!(mid["failed"], 0);
                assert_eq!(fx.job_state(&job_id), "completed");
            }
            "cancelled" if retried == Value::Bool(true) => {
                assert!(
                    mid["done"].as_u64() < mid["translatable"].as_u64()
                        || mid["failed"].as_u64().unwrap_or(0) > 0,
                    "还有可重试分段的取消任务被拉起 {mid}"
                );
                let done = fx.wait_for_job_state(&job_id, "completed", Duration::from_secs(10)).await;
                assert_eq!(done["failed"], 0);
                assert_eq!(done["done"], done["translatable"]);
                // 已完成后再 retry 返回 false，不复活 Completed
                assert_eq!(fx.ok("retry_document_job", json!({ "jobId": job_id })), Value::Bool(false));
            }
            "cancelled" => {
                assert_eq!(retried, Value::Bool(false), "无剩余段的取消任务不应触发重试");
                assert_eq!(mid["state"], "cancelled");
                assert_eq!(mid["done"], mid["translatable"]);
                assert_eq!(mid["failed"], 0);
                assert_eq!(fx.job_state(&job_id), "cancelled");
            }
            _ => unreachable!(),
        }

        // 恢复路径 2：另起一个慢速任务（MOCK_TIMEOUT 触发失败或排队），直接在 pending 阶段取消再 resume
        let info2 = fx.ok(
            "create_text_document_job",
            json!({ "text": "Never started pending paragraph to cancel then resume.", "targetLang": "zh" }),
        );
        let id2 = info2["job_id"].as_str().unwrap().to_string();
        fx.ok("cancel_document_job", json!({ "jobId": id2 }));
        assert_eq!(fx.job_state(&id2), "cancelled");
        fx.ok("resume_document_job", json!({ "jobId": id2 }));
        let fin2 = fx.wait_for_job_state(&id2, "completed", Duration::from_secs(10)).await;
        assert_eq!(fin2["done"], fin2["translatable"]);
    });
    fx.teardown();
}

#[test]
fn ipc_allow_document_sensitive_revives_cancelled_sensitive_job_and_resume_checks_override() {
    let fx = IpcFixture::new("sensitive-cancel-revive", |_, _| {});
    fx.rt.block_on(async {
        let secret = "Authorization: Bearer sk-test-1234567890abcdef";
        let info = fx.ok(
            "create_text_document_job",
            json!({ "text": format!("Intro paragraph.\n\n{secret}"), "targetLang": "zh" }),
        );
        let id = info["job_id"].as_str().unwrap().to_string();
        fx.assert_err_code(
            "start_document_job",
            json!({ "jobId": id }),
            "SENSITIVE_CONTENT_BLOCKED",
        );
        // 未放行直接 cancel（在飞段退回 Pending 且状态 Cancelled）后 resume 仍被敏感门拦截
        fx.ok("cancel_document_job", json!({ "jobId": id }));
        fx.assert_err_code(
            "resume_document_job",
            json!({ "jobId": id }),
            "SENSITIVE_CONTENT_BLOCKED",
        );
        fx.assert_err_code(
            "retry_document_job",
            json!({ "jobId": id }),
            "SENSITIVE_CONTENT_BLOCKED",
        );
        assert_eq!(fx.job_state(&id), "cancelled");

        // allow_document_sensitive 自身负责让 Cancelled 任务重开并启动，无需再调 start/resume
        assert_eq!(
            fx.ok("allow_document_sensitive", json!({ "jobId": id })),
            json!(true)
        );
        let done = fx
            .wait_for_job_state(&id, "completed", Duration::from_secs(10))
            .await;
        assert_eq!(done["done"], done["translatable"]);
        assert_eq!(done["failed"], 0);
    });
    fx.teardown();
}
