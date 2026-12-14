// Native Messaging 长连接封装：兼容 Chrome / Edge (chrome.*) 与 Firefox (browser.*)。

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
    this.port = null;
    this.nextId = 1;
    this.pending = new Map();
    this.lastError = null;
  }

  /**
   * 尝试建立或复用 Native Messaging 端口。
   * @returns {object | null}
   */
  ensurePort() {
    if (this.port) {
      return this.port;
    }
    try {
      const port = api.runtime.connectNative(NATIVE_HOST_NAME);
      port.onMessage.addListener((msg) => this.handleMessage(msg));
      port.onDisconnect.addListener(() => {
        const err = api.runtime.lastError ? api.runtime.lastError.message : "Native host disconnected";
        this.lastError = err;
        this.port = null;
        for (const [, entry] of this.pending) {
          clearTimeout(entry.timer);
          entry.reject(new Error(err));
        }
        this.pending.clear();
      });
      this.port = port;
      this.lastError = null;
      return port;
    } catch (err) {
      this.lastError = err instanceof Error ? err.message : String(err);
      this.port = null;
      return null;
    }
  }

  handleMessage(msg) {
    if (!msg || typeof msg !== "object") {
      return;
    }
    const id = msg.id;
    const entry = this.pending.get(id);
    if (!entry) {
      return;
    }
    this.pending.delete(id);
    clearTimeout(entry.timer);
    entry.resolve(msg);
  }

  /**
   * 发送一条协议消息并等待主程序响应（超时自动 reject，防止阻塞下载判定）。
   * @param {string} type
   * @param {Record<string, unknown>} [payload]
   * @param {number} [timeoutMs]
   * @returns {Promise<Record<string, unknown>>}
   */
  request(type, payload = {}, timeoutMs = 4000) {
    const port = this.ensurePort();
    if (!port) {
      return Promise.reject(new Error(this.lastError || "Native host unavailable"));
    }
    const id = this.nextId++;
    const message = {
      id,
      type,
      browser: this.browser,
      extensionVersion: EXTENSION_VERSION,
      ...payload,
    };
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error("Native Messaging request timed out"));
      }, timeoutMs);
      this.pending.set(id, { resolve, reject, timer });
      try {
        port.postMessage(message);
      } catch (err) {
        clearTimeout(timer);
        this.pending.delete(id);
        this.port = null;
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    });
  }
}
