// 浮窗 latest-wins 前端闸门：冷启动首结果（loading 早于监听注册）不误丢、迟到旧结果仍丢弃
import { describe, expect, it } from "vitest";
import { acceptsPayloadForRequest } from "../popupRequestGate";

describe("acceptsPayloadForRequest（浮窗 latest-wins 闸门）", () => {
  it("新建浮窗尚未收到 loading（current=null）时接受首个结果或错误", () => {
    expect(acceptsPayloadForRequest(null, "req-first")).toBe(true);
  });

  it("收到过 loading 后严格比对 request_id：同代结果接受、旧代迟到结果丢弃", () => {
    expect(acceptsPayloadForRequest("req-new", "req-new")).toBe(true);
    expect(acceptsPayloadForRequest("req-new", "req-old")).toBe(false);
  });

  it("current 非空时空串 payload 不会误放行", () => {
    expect(acceptsPayloadForRequest("req-1", "")).toBe(false);
  });
});
