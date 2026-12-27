// src/windows/popup/popupRequestGate.ts
// 浮窗结果/错误事件的 latest-wins 前端闸门（纯函数，便于单测）

/**
 * 判断 translation-result / translation-error 是否应被当前浮窗实例接收。
 *
 * - 已收到过 `translation-loading`（`currentRequestId !== null`）：
 *   严格比对 `request_id`，迟到的旧一代结果一律丢弃；
 * - 从未收到过 `translation-loading`（`currentRequestId === null`）：
 *   说明本浮窗实例是这笔翻译触发时才新建的，后端 `emit_loading` 早于 WebView
 *   完成挂载与 `listen()` 注册，loading 事件必然丢失。此时本实例此前没有任何
 *   在途请求，到达的首个 result / error 就是当前这次请求本身（否则会永远卡在
 *   「等待翻译…」，直到用户第二次触发才恢复）。事件通道同一发送方保序，不存在
 *   loading 排在 result 之后到达的情况。
 */
export function acceptsPayloadForRequest(
  currentRequestId: string | null,
  payloadRequestId: string
): boolean {
  if (currentRequestId === null) return true;
  return currentRequestId === payloadRequestId;
}
