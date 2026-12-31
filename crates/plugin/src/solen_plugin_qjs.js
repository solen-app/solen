// Solen QuickJS-NG 受控插件引导层（通过 `qjs --std --memory-limit <kb> -I solen_plugin_qjs.js -m <entry.js> serve` 加载）。
// 启动瞬间捕获最小 stdio 与事件循环句柄至 IIFE 私有闭包，立即从 globalThis 移除 std / os / bjson，
// 仅向插件暴露受控异步 `globalThis.host`（http / crypto / kv）、协议通信接口 `globalThis.solen`
// 以及供 `@solen/plugin-sdk` 接入的受控行级 I/O 桥 `globalThis.__solen_io`。

(function () {
  "use strict";

  const _std = globalThis.std;
  const _os = globalThis.os;
  if (!_std || !_os) {
    throw new Error("solen_plugin_qjs bootstrap requires --std");
  }

  const _inFd = _std.in.fileno();
  const _out = _std.out;
  const _err = _std.err;
  const _exit = _std.exit;
  const _read = _os.read;
  const _setReadHandler = _os.setReadHandler;
  const _setTimeout = _os.setTimeout;
  const _clearTimeout = _os.clearTimeout;
  const _eintr = typeof _os.EINTR === "number" ? -_os.EINTR : -4;
  const _eagain =
    typeof _os.EAGAIN === "number"
      ? -_os.EAGAIN
      : _os.platform === "darwin"
        ? -35
        : -11;

  // 立即摘除底层模块全局入口与直接 eval，阻断插件脚本直接访问文件系统、环境变量或执行动态代码。
  delete globalThis.std;
  delete globalThis.os;
  delete globalThis.bjson;
  delete globalThis.eval;

  function writeStderr(text) {
    try {
      _err.puts(String(text));
      _err.flush();
    } catch (_) {
      // 忽略标准错误写入异常
    }
  }

  // 重定向 print 与 console 到 stderr，严禁污染 stdout 协议流。
  globalThis.print = function (...args) {
    writeStderr(args.map((a) => String(a)).join(" ") + "\n");
  };
  const _console = Object.freeze({
    log: (...args) => writeStderr(args.map(formatLogArg).join(" ") + "\n"),
    info: (...args) => writeStderr(args.map(formatLogArg).join(" ") + "\n"),
    warn: (...args) => writeStderr("[warn] " + args.map(formatLogArg).join(" ") + "\n"),
    error: (...args) => writeStderr("[error] " + args.map(formatLogArg).join(" ") + "\n"),
    debug: (...args) => writeStderr("[debug] " + args.map(formatLogArg).join(" ") + "\n"),
  });
  globalThis.console = _console;
  if (typeof globalThis.setTimeout !== "function") {
    globalThis.setTimeout = _setTimeout;
  }
  if (typeof globalThis.clearTimeout !== "function") {
    globalThis.clearTimeout = _clearTimeout;
  }

  function formatLogArg(val) {
    if (typeof val === "string") return val;
    try {
      return JSON.stringify(val);
    } catch (_) {
      return String(val);
    }
  }

  // 纯 ASCII 安全 JSON 序列化（转义全部非 ASCII 字符、替换值与键名中的孤立 UTF-16 代理项为 U+FFFD 并过滤非法浮点，防止宿主 serde_json 拒收）。
  function encodeProtocolJson(obj) {
    const raw = JSON.stringify(obj, (_key, value) => {
      if (typeof value === "number" && !Number.isFinite(value)) {
        return null;
      }
      return value;
    });
    const parts = [];
    let chunk = "";
    const len = raw.length;
    for (let i = 0; i < len; i++) {
      const code = raw.charCodeAt(i);
      if (code === 0x5c && i + 1 < len) {
        const next = raw.charCodeAt(i + 1);
        if (next === 0x75 && i + 5 < len) {
          const hexHi = raw.slice(i + 2, i + 6);
          const hi = parseInt(hexHi, 16);
          if (hi >= 0xd800 && hi <= 0xdbff) {
            if (
              i + 11 < len &&
              raw.charCodeAt(i + 6) === 0x5c &&
              raw.charCodeAt(i + 7) === 0x75
            ) {
              const lo = parseInt(raw.slice(i + 8, i + 12), 16);
              if (lo >= 0xdc00 && lo <= 0xdfff) {
                chunk += raw.slice(i, i + 12);
                i += 11;
              } else {
                chunk += "\\ufffd";
                i += 5;
              }
            } else {
              chunk += "\\ufffd";
              i += 5;
            }
          } else if (hi >= 0xdc00 && hi <= 0xdfff) {
            chunk += "\\ufffd";
            i += 5;
          } else {
            chunk += raw.slice(i, i + 6);
            i += 5;
          }
        } else {
          chunk += raw.slice(i, i + 2);
          i += 1;
        }
      } else if (code < 0x80) {
        chunk += raw[i];
      } else if (code >= 0xd800 && code <= 0xdbff) {
        if (i + 1 < len) {
          const low = raw.charCodeAt(i + 1);
          if (low >= 0xdc00 && low <= 0xdfff) {
            chunk +=
              "\\u" +
              code.toString(16).padStart(4, "0") +
              "\\u" +
              low.toString(16).padStart(4, "0");
            i += 1;
          } else {
            chunk += "\\ufffd";
          }
        } else {
          chunk += "\\ufffd";
        }
      } else if (code >= 0xdc00 && code <= 0xdfff) {
        chunk += "\\ufffd";
      } else {
        chunk += "\\u" + code.toString(16).padStart(4, "0");
      }
      if (chunk.length >= 8192) {
        parts.push(chunk);
        chunk = "";
      }
    }
    if (chunk.length > 0) {
      parts.push(chunk);
    }
    return parts.length === 1 ? parts[0] : parts.join("");
  }

  function sendFrame(obj) {
    _out.puts(encodeProtocolJson(obj) + "\n");
    _out.flush();
  }

  // Base64 编码（分块拼接避免大二进制载荷下字符串 O(N^2) 拷贝）。
  const B64_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  function bytesToBase64(bytes) {
    const parts = [];
    let chunk = "";
    const len = bytes.length;
    for (let i = 0; i < len; i += 3) {
      const a = bytes[i];
      const b = i + 1 < len ? bytes[i + 1] : 0;
      const c = i + 2 < len ? bytes[i + 2] : 0;
      const triple = (a << 16) | (b << 8) | c;
      chunk += B64_CHARS[(triple >> 18) & 63];
      chunk += B64_CHARS[(triple >> 12) & 63];
      chunk += i + 1 < len ? B64_CHARS[(triple >> 6) & 63] : "=";
      chunk += i + 2 < len ? B64_CHARS[triple & 63] : "=";
      if (chunk.length >= 8192) {
        parts.push(chunk);
        chunk = "";
      }
    }
    if (chunk.length > 0) {
      parts.push(chunk);
    }
    return parts.length === 1 ? parts[0] : parts.join("");
  }

  // UTF-8 线性分块解码器（避免数兆字节单行逐字符 += 退化为平方级耗时）。
  function decodeUtf8(bytes) {
    const parts = [];
    const codes = [];
    let i = 0;
    const len = bytes.length;
    while (i < len) {
      const b0 = bytes[i++];
      if (b0 < 0x80) {
        codes.push(b0);
      } else if ((b0 & 0xe0) === 0xc0 && i < len) {
        const b1 = bytes[i++];
        codes.push(((b0 & 0x1f) << 6) | (b1 & 0x3f));
      } else if ((b0 & 0xf0) === 0xe0 && i + 1 < len) {
        const b1 = bytes[i++];
        const b2 = bytes[i++];
        codes.push(((b0 & 0x0f) << 12) | ((b1 & 0x3f) << 6) | (b2 & 0x3f));
      } else if ((b0 & 0xf8) === 0xf0 && i + 2 < len) {
        const b1 = bytes[i++];
        const b2 = bytes[i++];
        const b3 = bytes[i++];
        const cp = (((b0 & 0x07) << 18) | ((b1 & 0x3f) << 12) | ((b2 & 0x3f) << 6) | (b3 & 0x3f)) - 0x10000;
        codes.push(0xd800 + (cp >> 10), 0xdc00 + (cp & 0x3ff));
      } else {
        codes.push(0xfffd);
      }
      if (codes.length >= 2048) {
        parts.push(String.fromCharCode.apply(null, codes));
        codes.length = 0;
      }
    }
    if (codes.length > 0) {
      parts.push(String.fromCharCode.apply(null, codes));
    }
    return parts.length === 1 ? parts[0] : parts.join("");
  }

  function normalizeBinaryInput(data) {
    if (typeof data === "string") {
      return { utf8: data };
    }
    if (data instanceof Uint8Array) {
      return { base64: bytesToBase64(data) };
    }
    if (data instanceof ArrayBuffer) {
      return { base64: bytesToBase64(new Uint8Array(data)) };
    }
    if (ArrayBuffer.isView(data)) {
      return { base64: bytesToBase64(new Uint8Array(data.buffer, data.byteOffset, data.byteLength)) };
    }
    if (data && typeof data === "object") {
      const out = {};
      if (typeof data.utf8 === "string") out.utf8 = data.utf8;
      if (typeof data.base64 === "string") out.base64 = data.base64;
      if (typeof data.hex === "string") out.hex = data.hex;
      return out;
    }
    throw new TypeError("binary input must be string, Uint8Array, or { utf8 | base64 | hex }");
  }

  // Host 反向 RPC 状态。
  let nextHostId = 1;
  const pendingHostCalls = new Map();
  let currentReqId = null;

  class HostError extends Error {
    constructor(kind, message) {
      super(message || "host operation failed");
      this.name = "HostError";
      this.kind = kind || "other";
    }
  }

  class PluginFailError extends Error {
    constructor(kind, message, reason) {
      super(message || "plugin error");
      this.name = "PluginFailError";
      this.kind = kind || "other";
      this.reason = reason || null;
    }
  }

  function callHost(op, params, explicitReqId) {
    ensureReaderStarted();
    const hostId = nextHostId++;
    const reqId = explicitReqId !== undefined ? explicitReqId : currentReqId;
    return new Promise((resolve, reject) => {
      pendingHostCalls.set(hostId, { resolve, reject });
      sendFrame({
        host_id: hostId,
        req_id: reqId === undefined ? null : reqId,
        host_op: op,
        params: params || {},
      });
    });
  }

  const HTTP_INIT_KEYS = new Set([
    "headers",
    "body",
    "bodyBase64",
    "timeoutMs",
    "followRedirects",
    "responseType",
  ]);

  function isPlainObject(value) {
    return (
      Boolean(value) &&
      typeof value === "object" &&
      !Array.isArray(value) &&
      !(value instanceof ArrayBuffer) &&
      !ArrayBuffer.isView(value)
    );
  }

  function isHttpRequestInit(value) {
    if (!isPlainObject(value)) {
      return false;
    }
    const keys = Object.keys(value);
    if (keys.length === 0) {
      return false;
    }
    for (let i = 0; i < keys.length; i++) {
      if (!HTTP_INIT_KEYS.has(keys[i])) {
        return false;
      }
    }
    if (
      Object.prototype.hasOwnProperty.call(value, "headers") &&
      value.headers !== undefined &&
      !isPlainObject(value.headers)
    ) {
      return false;
    }
    if (
      Object.prototype.hasOwnProperty.call(value, "bodyBase64") &&
      value.bodyBase64 !== undefined &&
      typeof value.bodyBase64 !== "string"
    ) {
      return false;
    }
    if (
      Object.prototype.hasOwnProperty.call(value, "timeoutMs") &&
      value.timeoutMs !== undefined &&
      typeof value.timeoutMs !== "number"
    ) {
      return false;
    }
    if (
      Object.prototype.hasOwnProperty.call(value, "followRedirects") &&
      value.followRedirects !== undefined &&
      typeof value.followRedirects !== "boolean"
    ) {
      return false;
    }
    if (
      Object.prototype.hasOwnProperty.call(value, "responseType") &&
      value.responseType !== undefined &&
      typeof value.responseType !== "string"
    ) {
      return false;
    }
    return true;
  }

  function makeHostApi(boundReqId) {
    const httpRequest = (opts) => {
      if (!opts || typeof opts !== "object" || typeof opts.url !== "string") {
        return Promise.reject(new HostError("invalid_input", "host.http.request requires { url }"));
      }
      const payload = {
        url: opts.url,
        method: opts.method || "GET",
      };
      if (opts.headers && typeof opts.headers === "object") {
        payload.headers = opts.headers;
      }
      if (opts.body instanceof Uint8Array) {
        payload.bodyBase64 = bytesToBase64(opts.body);
      } else if (opts.body instanceof ArrayBuffer) {
        payload.bodyBase64 = bytesToBase64(new Uint8Array(opts.body));
      } else if (ArrayBuffer.isView(opts.body)) {
        payload.bodyBase64 = bytesToBase64(
          new Uint8Array(opts.body.buffer, opts.body.byteOffset, opts.body.byteLength)
        );
      } else if (typeof opts.body === "string") {
        payload.body = opts.body;
      } else if (opts.body !== undefined && opts.body !== null) {
        payload.body = JSON.stringify(opts.body);
      }
      if (typeof opts.bodyBase64 === "string") {
        payload.bodyBase64 = opts.bodyBase64;
      }
      if (typeof opts.timeoutMs === "number") {
        payload.timeoutMs = opts.timeoutMs;
      }
      if (typeof opts.followRedirects === "boolean") {
        payload.followRedirects = opts.followRedirects;
      }
      if (typeof opts.responseType === "string") {
        payload.responseType = opts.responseType;
      }
      return callHost("http.request", payload, boundReqId);
    };

    const http = Object.freeze({
      request: httpRequest,
      get(url, opts) {
        return httpRequest(Object.assign({}, opts || {}, { url, method: "GET" }));
      },
      post(url, bodyOrInit, opts) {
        if (opts === undefined && isHttpRequestInit(bodyOrInit)) {
          return httpRequest(Object.assign({}, bodyOrInit, { url, method: "POST" }));
        }
        const merged = Object.assign({}, opts || {}, { url, method: "POST" });
        if (
          bodyOrInit !== undefined &&
          merged.body === undefined &&
          merged.bodyBase64 === undefined
        ) {
          merged.body = bodyOrInit;
        }
        return httpRequest(merged);
      },
    });

    const crypto = Object.freeze({
      digest(algorithm, data) {
        return callHost(
          "crypto.digest",
          { algorithm: String(algorithm), data: normalizeBinaryInput(data) },
          boundReqId
        ).then((res) => (typeof res === "string" ? res : res.hex));
      },
      hmac(algorithm, key, data) {
        return callHost(
          "crypto.hmac",
          {
            algorithm: String(algorithm),
            key: normalizeBinaryInput(key),
            data: normalizeBinaryInput(data),
          },
          boundReqId
        );
      },
      randomBytes(length) {
        return callHost("crypto.randomBytes", { length: Number(length) }, boundReqId).then((res) =>
          typeof res === "string" ? res : res.hex
        );
      },
    });

    const kv = Object.freeze({
      get(key) {
        return callHost("kv.get", { key: String(key) }, boundReqId).then((res) =>
          res && Object.prototype.hasOwnProperty.call(res, "value") ? res.value : null
        );
      },
      set(key, value) {
        return callHost("kv.set", { key: String(key), value }, boundReqId).then(() => undefined);
      },
      delete(key) {
        return callHost("kv.delete", { key: String(key) }, boundReqId).then((res) =>
          Boolean(res && res.deleted)
        );
      },
      list(prefix) {
        const params = prefix === undefined || prefix === null ? {} : { prefix: String(prefix) };
        return callHost("kv.list", params, boundReqId).then((res) =>
          res && Array.isArray(res.keys) ? res.keys : []
        );
      },
    });

    return Object.freeze({ http, crypto, kv, HostError });
  }

  const rootHost = makeHostApi(undefined);
  globalThis.host = rootHost;

  // 协议消息循环与处理器分发。
  const opHandlers = new Map();
  let ioLineListener = null;
  let customMessageListener = null;
  let customDispatch = null;
  let pluginMeta = null;
  let helloHandler = null;
  let solenServing = false;
  let readerStarted = false;
  let readerClosed = false;
  let eofExitTimer = null;
  const queuedInboundLines = [];
  const MAX_QUEUED_INBOUND_LINES = 64;
  const activeContexts = new Map();

  function rejectPendingHostCalls(message) {
    for (const waiter of pendingHostCalls.values()) {
      waiter.reject(new HostError("cancelled", message));
    }
    pendingHostCalls.clear();
  }

  function flushQueuedInboundLines() {
    while (!readerClosed && queuedInboundLines.length > 0) {
      const nextLine = queuedInboundLines.shift();
      processRawLine(nextLine);
    }
  }

  // 指数扩容接收缓冲 + 增量扫描游标，确保数兆字节单行帧扫描复杂度严格 O(N)
  let pendingBuf = new Uint8Array(16384);
  let pendingLen = 0;
  let scanOffset = 0;
  const readChunkBuf = new ArrayBuffer(16384);
  const readChunkView = new Uint8Array(readChunkBuf);

  function appendPending(src, count) {
    const needed = pendingLen + count;
    if (needed > pendingBuf.length) {
      let nextCap = pendingBuf.length || 16384;
      while (nextCap < needed) {
        nextCap *= 2;
      }
      const grown = new Uint8Array(nextCap);
      grown.set(pendingBuf.subarray(0, pendingLen), 0);
      pendingBuf = grown;
    }
    pendingBuf.set(src.subarray(0, count), pendingLen);
    pendingLen = needed;
  }

  function processRawLine(lineStr) {
    if (!lineStr || !lineStr.trim()) return;
    let msg;
    try {
      msg = JSON.parse(lineStr);
    } catch (err) {
      if (ioLineListener) {
        try {
          ioLineListener(lineStr);
        } catch (cbErr) {
          writeStderr("solen __solen_io listener error: " + String(cbErr) + "\n");
        }
        return;
      }
      writeStderr("invalid JSON from host: " + String(err) + "\n");
      return;
    }

    // 1. 宿主对插件 `host_op` 反向调用的回复帧（永远优先由引导层消费）
    if (msg && typeof msg.host_id === "number") {
      const waiter = pendingHostCalls.get(msg.host_id);
      if (waiter) {
        pendingHostCalls.delete(msg.host_id);
        if (msg.error) {
          waiter.reject(new HostError(msg.error.kind, msg.error.message));
        } else {
          waiter.resolve(msg.ok);
        }
      }
      return;
    }

    // 2. 若插件经 `globalThis.__solen_io.onLine` 接管协议行（如 @solen/plugin-sdk）
    if (ioLineListener) {
      const prevReqId = currentReqId;
      currentReqId =
        msg &&
        typeof msg.id === "number" &&
        Number.isFinite(msg.id) &&
        msg.op !== "cancel"
          ? Math.trunc(msg.id)
          : null;
      try {
        ioLineListener(lineStr);
      } catch (err) {
        writeStderr("solen __solen_io listener error: " + String(err) + "\n");
      } finally {
        currentReqId = prevReqId;
      }
      return;
    }

    // 3. 若插件注册了原始消息监听，直接移交
    if (customMessageListener) {
      Promise.resolve(customMessageListener(msg)).catch((err) => {
        writeStderr("solen message listener error: " + String(err) + "\n");
      });
      return;
    }

    // 4. 若插件在启动消息循环前提前调用了 `host.*`，先暂存非 `host_id` 入站协议帧，待注册监听后重放
    if (!solenServing) {
      if (queuedInboundLines.length < MAX_QUEUED_INBOUND_LINES) {
        queuedInboundLines.push(lineStr);
      } else {
        writeStderr("solen inbound queue overflow before listener registration\n");
      }
      return;
    }

    // 5. 标准 Solen 协议请求帧
    handleProtocolRequest(msg);
  }

  function createRequestContext(reqId, req) {
    let cancelled = false;
    const cancelListeners = [];
    const ctx = {
      id: reqId,
      req,
      host: makeHostApi(reqId),
      get isCancelled() {
        return cancelled;
      },
      checkCancelled() {
        if (cancelled) {
          throw new PluginFailError("cancelled", "request cancelled");
        }
      },
      onCancel(cb) {
        if (typeof cb !== "function") return;
        if (cancelled) {
          try {
            cb();
          } catch (_) {
            // 忽略回调异常
          }
        } else {
          cancelListeners.push(cb);
        }
      },
      stage(name) {
        sendFrame({ id: reqId, stage: String(name) });
      },
      progress(bytes, total) {
        sendFrame({
          id: reqId,
          progress: {
            bytes: bytes === undefined || bytes === null ? null : Number(bytes),
            total: total === undefined || total === null ? null : Number(total),
          },
        });
      },
      _markCancelled() {
        if (cancelled) return;
        cancelled = true;
        while (cancelListeners.length > 0) {
          const cb = cancelListeners.shift();
          try {
            cb();
          } catch (_) {
            // 忽略回调异常
          }
        }
      },
    };
    return ctx;
  }

  function handleProtocolRequest(msg) {
    if (!msg || typeof msg.id !== "number" || typeof msg.op !== "string") {
      return;
    }
    const reqId = msg.id;
    const op = msg.op;

    if (op === "cancel") {
      const targetId = msg.target_id;
      const targetCtx = activeContexts.get(targetId);
      if (targetCtx) {
        targetCtx._markCancelled();
      }
      sendFrame({ id: reqId, ok: { cancelled: true } });
      return;
    }

    if (op === "control") {
      const handler = opHandlers.get("control");
      if (handler) {
        runHandler(reqId, msg, handler);
      } else {
        sendFrame({ id: reqId, ok: {} });
      }
      return;
    }

    if (op === "shutdown") {
      const handler = opHandlers.get("shutdown");
      const finish = () => {
        sendFrame({ id: reqId, ok: {} });
        _setReadHandler(_inFd, null);
        _exit(0);
      };
      if (handler) {
        Promise.resolve()
          .then(() => handler(createRequestContext(reqId, msg), msg))
          .then(finish, finish);
      } else {
        finish();
      }
      return;
    }

    if (op === "hello") {
      const handler = helloHandler || opHandlers.get("hello");
      if (handler) {
        runHandler(reqId, msg, handler);
      } else if (pluginMeta) {
        const ack = {
          id: pluginMeta.id,
          version: pluginMeta.version,
          ops: pluginMeta.ops,
        };
        if (pluginMeta.protocol !== undefined) ack.protocol = pluginMeta.protocol;
        if (pluginMeta.ui_version !== undefined) ack.ui_version = pluginMeta.ui_version;
        if (pluginMeta.session !== undefined) ack.session = pluginMeta.session;
        if (pluginMeta.contracts !== undefined) ack.contracts = pluginMeta.contracts;
        sendFrame({ id: reqId, ok: ack });
      } else if (customDispatch) {
        runHandler(reqId, msg, customDispatch);
      } else {
        sendFrame({
          id: reqId,
          error: { kind: "other", message: "plugin did not register hello handler" },
        });
      }
      return;
    }

    const handler = opHandlers.get(op) || customDispatch;
    if (!handler) {
      sendFrame({
        id: reqId,
        error: { kind: "unsupported", message: "unsupported op: " + op },
      });
      return;
    }
    runHandler(reqId, msg, handler);
  }

  function runHandler(reqId, req, handler) {
    const ctx = createRequestContext(reqId, req);
    activeContexts.set(reqId, ctx);
    const prevReqId = currentReqId;
    currentReqId = reqId;
    let promise;
    try {
      promise = Promise.resolve(handler(ctx, req));
    } catch (err) {
      promise = Promise.reject(err);
    } finally {
      currentReqId = prevReqId;
    }
    promise.then(
      (result) => {
        activeContexts.delete(reqId);
        if (ctx.isCancelled) {
          sendFrame({
            id: reqId,
            error: { kind: "cancelled", message: "request cancelled" },
          });
          return;
        }
        sendFrame({ id: reqId, ok: result === undefined ? {} : result });
      },
      (err) => {
        activeContexts.delete(reqId);
        if (err && (err instanceof PluginFailError || err instanceof HostError)) {
          const payload = { kind: err.kind || "other", message: err.message || String(err) };
          if (err.reason) payload.reason = err.reason;
          sendFrame({ id: reqId, error: payload });
        } else if (ctx.isCancelled) {
          sendFrame({
            id: reqId,
            error: { kind: "cancelled", message: "request cancelled" },
          });
        } else {
          const message = err && err.message ? String(err.message) : String(err);
          sendFrame({ id: reqId, error: { kind: "other", message } });
        }
      }
    );
  }

  function ensureReaderStarted() {
    if (readerStarted || readerClosed) return;
    readerStarted = true;
    _setReadHandler(_inFd, () => {
      const n = _read(_inFd, readChunkBuf, 0, readChunkBuf.byteLength);
      if (n < 0 && (n === _eintr || n === _eagain)) {
        return;
      }
      if (n <= 0) {
        _setReadHandler(_inFd, null);
        readerStarted = false;
        readerClosed = true;
        if (pendingLen > 0) {
          let end = pendingLen;
          if (end > 0 && pendingBuf[end - 1] === 0x0d) {
            end -= 1;
          }
          const lastLine = decodeUtf8(pendingBuf.subarray(0, end));
          pendingLen = 0;
          scanOffset = 0;
          processRawLine(lastLine);
        }
        // 清理未决 host 调用
        rejectPendingHostCalls("host pipe closed");
        if (ioLineListener) {
          const listener = ioLineListener;
          ioLineListener = null;
          if (eofExitTimer !== null) {
            _clearTimeout(eofExitTimer);
          }
          // 留出 250ms 给异步 onShutdown 清理；若回调正常调用 close() 会立即取消该兜底定时器
          eofExitTimer = _setTimeout(() => {
            eofExitTimer = null;
            _exit(0);
          }, 250);
          try {
            listener(null);
          } catch (err) {
            writeStderr("solen __solen_io EOF listener error: " + String(err) + "\n");
          }
        } else {
          _exit(0);
        }
        return;
      }
      appendPending(readChunkView, n);
      let start = 0;
      for (let i = scanOffset; i < pendingLen; i++) {
        if (readerClosed) {
          pendingLen = 0;
          scanOffset = 0;
          return;
        }
        if (pendingBuf[i] === 0x0a) {
          let end = i;
          if (end > start && pendingBuf[end - 1] === 0x0d) {
            end -= 1;
          }
          const line = decodeUtf8(pendingBuf.subarray(start, end));
          start = i + 1;
          processRawLine(line);
          if (readerClosed) {
            pendingLen = 0;
            scanOffset = 0;
            return;
          }
        }
      }
      if (start > 0) {
        const remain = pendingLen - start;
        if (remain > 0) {
          pendingBuf.copyWithin(0, start, pendingLen);
        }
        pendingLen = remain;
        scanOffset = remain;
      } else {
        scanOffset = pendingLen;
      }
    });
  }

  globalThis.__solen_io = Object.freeze({
    onLine(handler) {
      if (typeof handler !== "function") {
        throw new TypeError("__solen_io.onLine requires a function");
      }
      ioLineListener = handler;
      readerClosed = false;
      if (eofExitTimer !== null) {
        _clearTimeout(eofExitTimer);
        eofExitTimer = null;
      }
      ensureReaderStarted();
      flushQueuedInboundLines();
    },
    hostForRequest(reqId) {
      if (typeof reqId === "number" && Number.isFinite(reqId)) {
        return makeHostApi(Math.trunc(reqId));
      }
      return rootHost;
    },
    writeLine(line) {
      _out.puts(String(line) + "\n");
      _out.flush();
    },
    writeErr(text) {
      writeStderr(text);
    },
    exit(code) {
      if (eofExitTimer !== null) {
        _clearTimeout(eofExitTimer);
        eofExitTimer = null;
      }
      _exit(typeof code === "number" && Number.isFinite(code) ? Math.trunc(code) : 0);
    },
    close() {
      _setReadHandler(_inFd, null);
      readerStarted = false;
      readerClosed = true;
      ioLineListener = null;
      queuedInboundLines.length = 0;
      if (eofExitTimer !== null) {
        _clearTimeout(eofExitTimer);
        eofExitTimer = null;
      }
      rejectPendingHostCalls("host io closed");
    },
  });

  globalThis.solen = Object.freeze({
    PluginFailError,
    HostError,
    fail(kind, message, reason) {
      throw new PluginFailError(kind, message, reason);
    },
    meta(info) {
      pluginMeta = info;
    },
    onHello(fn) {
      helloHandler = fn;
    },
    on(op, fn) {
      opHandlers.set(String(op), fn);
    },
    serve(fn) {
      if (typeof fn === "function") {
        customDispatch = fn;
      }
      solenServing = true;
      ensureReaderStarted();
      flushQueuedInboundLines();
    },
    run() {
      solenServing = true;
      ensureReaderStarted();
      flushQueuedInboundLines();
    },
    send(frame) {
      sendFrame(frame);
    },
    onMessage(fn) {
      customMessageListener = fn;
      solenServing = true;
      ensureReaderStarted();
      flushQueuedInboundLines();
    },
  });
})();
