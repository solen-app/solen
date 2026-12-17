// Native Messaging 通信：兼容 Chrome / Edge (chrome.*) 与 Firefox (browser.*)。

import { EXTENSION_VERSION, NATIVE_HOST_NAME } from "./constants.js";

export const api = typeof globalThis.browser !== "undefined" ? globalThis.browser : globalThis.chrome;

/**
 * 检测当前运行的浏览器类型（chrome / edge / firefox）。
 * @returns {"chrome" | "edge" | "firefox"}
 */
export function detectBrowserKind() {
  const ua = typeof navigator !== "undefined" ? navigator.userAgent : "";
  if (/Firefox\//i.test(ua)) {
    return "firefox";
  }
  if (/Edg\//i.test(ua)) {
    return "edge";
  }
  return "chrome";
}

/**
 * 维护与 Solen Native Messaging 宿主的请求-响应通信。
 */
export class NativeBridgeClient {
  constructor() {
    this.browser = detectBrowserKind();
    this.nextId = 1;
  }

  // Windows 更新时需替换宿主程序。端口仅在本次请求期间存活，超时或断线不影响并发交接。
  async request(type, payload = {}, timeoutMs = 4000) {
    const id = this.nextId++;
    const port = api.runtime.connectNative(NATIVE_HOST_NAME);
    let timer;
    try {
      return await new Promise((resolve, reject) => {
        timer = setTimeout(() => reject(new Error("Native Messaging request timed out")), timeoutMs);
        port.onDisconnect.addListener(() => {
          const error = api.runtime.lastError || port.error;
          reject(new Error(error?.message || "Native host disconnected"));
        });
        port.onMessage.addListener((reply) => {
          if (reply?.id === id) resolve(reply);
          else reject(new Error("Unexpected Native Messaging reply"));
        });
        port.postMessage({ id, type, browser: this.browser, extensionVersion: EXTENSION_VERSION, ...payload });
      });
    } finally {
      clearTimeout(timer);
      port.disconnect();
    }
  }
}
