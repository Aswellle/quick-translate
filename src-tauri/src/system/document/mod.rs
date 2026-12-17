// src-tauri/src/system/document/mod.rs
// 文稿翻译任务的运行时：任务注册表、串行执行、暂停/恢复/取消与事件发布。
//
// 与剪贴板路径的关系：
//   - 剪贴板路径的 coordinator 是 latest-wins（新请求作废旧请求），
//     而文稿任务要「同一份文稿持续推进」。两者语义互斥，因此文稿任务
//     有自己的注册表，不塞进 coordinator。
//   - 但它们**共用同一个 TranslationEngine** —— provider fallback、
//     熔断、预算、错误分类、缓存与术语全部复用，不另写一套 HTTP。
//
// 并发约束（硬性）：
//   - 每个任务同一时刻只有一个分段在飞（`JobRuntime::in_flight`）；
//   - 任务之间串行：全局一把 `run_lock`，避免多个文稿同时打满 provider；
//   - 交互式单段翻译（剪贴板/手动）不经过这把锁，因此不会被文稿饿死。

pub mod engine;
pub mod manager;

pub use engine::EngineSegmentTranslator;
pub use manager::{
    DocumentJobManager, JobEvent, JobHandle, SegmentOutcome, SegmentTranslator, SegmentView,
};
