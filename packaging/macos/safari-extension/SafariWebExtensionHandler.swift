import Darwin
import Foundation
import SafariServices

private let maxBridgeWireBytes = 1024 * 1024 + 512
private let sendTimeoutSeconds = 5
private let recvTimeoutSeconds = 15
private let nativeProtocolVersion = 2
private let minExtensionVersion = "0.7.1"
private let hostCapabilities = ["choose_video", "site_cookies"]

private struct BridgeRecord: Decodable {
    let token: String
    let loopbackPort: UInt16?
}

/// Solen Safari Web Extension 原生消息桥接处理器。
///
/// 接收扩展前端 `browser.runtime.sendNativeMessage("app.solen.desktop.safari", payload)`
/// 发来的单次 JSON 请求，读取当前登录用户真实主目录下的 `browser-bridge.json`（由运行中的
/// `Solen.app` 以 `0600` 权限写入），通过仅绑定 `127.0.0.1` 的本机回环通道与 256-bit
/// CSPRNG 令牌完成鉴权转发并回传 JSON 响应。
@objc(SafariWebExtensionHandler)
public final class SafariWebExtensionHandler: NSObject, NSExtensionRequestHandling {
    public func beginRequest(with context: NSExtensionContext) {
        let item = context.inputItems.first as? NSExtensionItem
        let rawMessage = item?.userInfo?[SFExtensionMessageKey]
        let payload = (rawMessage as? [String: Any]) ?? [:]
        DispatchQueue.global(qos: .userInitiated).async {
            let reply = Self.handleMessage(payload)
            let response = NSExtensionItem()
            response.userInfo = [SFExtensionMessageKey: reply]
            context.completeRequest(returningItems: [response], completionHandler: nil)
        }
    }

    static func handleMessage(_ incoming: [String: Any]) -> [String: Any] {
        let reqId = incoming["id"]
        let reqType = (incoming["type"] as? String) ?? ""
        var sanitized = incoming
        sanitized.removeValue(forKey: "_caller")
        sanitized.removeValue(forKey: "_trustedExtension")
        sanitized["browser"] = "safari"

        guard let recordPath = bridgeRecordPath(),
              let record = loadBridgeRecord(at: recordPath),
              let port = record.loopbackPort,
              port > 0,
              !record.token.isEmpty
        else {
            return offlineReply(for: reqType, id: reqId)
        }

        let envelope: [String: Any] = [
            "token": record.token,
            "payload": sanitized,
        ]
        // 先核对合法 JSON 对象再调用 JSONSerialization.data，防止 NaN/Infinity 等触发 ObjC NSInvalidArgumentException 崩溃
        guard JSONSerialization.isValidJSONObject(envelope),
              let requestBytes = try? JSONSerialization.data(withJSONObject: envelope, options: []),
              !requestBytes.isEmpty,
              requestBytes.count <= maxBridgeWireBytes
        else {
            return errorReply(
                id: reqId,
                code: "invalid-request",
                message: "Safari bridge request exceeds size limit or cannot be encoded"
            )
        }

        switch sendLoopbackFrame(port: port, body: requestBytes) {
        case .success(let responseBytes):
            guard let decoded = try? JSONSerialization.jsonObject(with: responseBytes, options: []),
                  var reply = decoded as? [String: Any]
            else {
                return errorReply(
                    id: reqId,
                    code: "bridge-error",
                    message: "Invalid JSON reply from Solen"
                )
            }
            if reply["id"] == nil, let reqId {
                reply["id"] = reqId
            }
            return reply
        case .notRunning:
            return offlineReply(for: reqType, id: reqId)
        case .failed(let reason):
            return errorReply(id: reqId, code: "bridge-error", message: reason)
        }
    }

    private static func bridgeRecordPath() -> URL? {
        // 使用线程安全可重入的 getpwuid_r 获取当前登录用户真实主目录（绕开沙盒重写后的 NSHomeDirectory）
        let sysBufSize = sysconf(_SC_GETPW_R_SIZE_MAX)
        let bufSize = sysBufSize > 0 ? Int(sysBufSize) : 16_384
        var pw = passwd()
        var result: UnsafeMutablePointer<passwd>?
        var buffer = [CChar](repeating: 0, count: bufSize)
        let realHome: String? = buffer.withUnsafeMutableBufferPointer { bufPtr in
            guard let base = bufPtr.baseAddress else {
                return nil
            }
            let status = getpwuid_r(getuid(), &pw, base, bufPtr.count, &result)
            guard status == 0, let found = result, let homeCString = found.pointee.pw_dir else {
                return nil
            }
            return String(cString: homeCString)
        }
        guard let realHome, !realHome.isEmpty else {
            return nil
        }
        return URL(fileURLWithPath: realHome, isDirectory: true)
            .appendingPathComponent("Library", isDirectory: true)
            .appendingPathComponent("Application Support", isDirectory: true)
            .appendingPathComponent("solen", isDirectory: true)
            .appendingPathComponent("browser-bridge.json", isDirectory: false)
    }

    private static func loadBridgeRecord(at url: URL) -> BridgeRecord? {
        guard let data = try? Data(contentsOf: url) else {
            return nil
        }
        return try? JSONDecoder().decode(BridgeRecord.self, from: data)
    }

    private static func hostVersion() -> String {
        let info = Bundle.main.infoDictionary
        return (info?["CFBundleShortVersionString"] as? String) ?? "0.0.0"
    }

    private static func offlineReply(for reqType: String, id: Any?) -> [String: Any] {
        var reply: [String: Any]
        switch reqType {
        case "hello", "ping":
            reply = [
                "ok": true,
                "connected": false,
                "appRunning": false,
                "hostVersion": hostVersion(),
                "minExtensionVersion": minExtensionVersion,
                "protocolVersion": nativeProtocolVersion,
                "capabilities": hostCapabilities,
                "chooseVideo": true,
                "siteCookies": true,
            ]
        case "get_rules":
            reply = [
                "ok": true,
                "appRunning": false,
                "rules": NSNull(),
            ]
        default:
            reply = [
                "ok": false,
                "accepted": false,
                "appRunning": false,
                "code": "app-not-running",
                "message": "Solen is not running",
            ]
        }
        if let id {
            reply["id"] = id
        }
        return reply
    }

    private static func errorReply(id: Any?, code: String, message: String) -> [String: Any] {
        var reply: [String: Any] = [
            "ok": false,
            "accepted": false,
            "code": code,
            "message": message,
        ]
        if let id {
            reply["id"] = id
        }
        return reply
    }

    private enum LoopbackResult {
        case success(Data)
        case notRunning
        case failed(String)
    }

    private static func sendLoopbackFrame(port: UInt16, body: Data) -> LoopbackResult {
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else {
            return .failed("Failed to create loopback socket")
        }
        defer { close(fd) }

        var noSigPipe: Int32 = 1
        _ = setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size))
        var sendTimeout = timeval(tv_sec: sendTimeoutSeconds, tv_usec: 0)
        var recvTimeout = timeval(tv_sec: recvTimeoutSeconds, tv_usec: 0)
        _ = setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &sendTimeout, socklen_t(MemoryLayout<timeval>.size))
        _ = setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &recvTimeout, socklen_t(MemoryLayout<timeval>.size))

        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = port.bigEndian
        addr.sin_addr = in_addr(s_addr: UInt32(INADDR_LOOPBACK).bigEndian)

        let connectStatus = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                connect(fd, sockPtr, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard connectStatus == 0 else {
            if errno == ECONNREFUSED || errno == ENOENT || errno == EHOSTUNREACH {
                return .notRunning
            }
            return .failed("Loopback connect failed (errno=\(errno))")
        }

        var frameLen = UInt32(body.count).littleEndian
        let headerData = withUnsafeBytes(of: &frameLen) { Data($0) }
        guard writeAll(fd: fd, data: headerData), writeAll(fd: fd, data: body) else {
            return .failed("Failed to write request frame to Solen")
        }

        guard let respHeader = readExact(fd: fd, count: 4), respHeader.count == 4 else {
            return .failed("Failed to read response header from Solen")
        }
        // 逐字节拼接小端 32 位长度，避免 Data 内联存储未对齐时 load(as: UInt32.self) 触发运行时崩溃
        let respLenU32 =
            UInt32(respHeader[0])
            | (UInt32(respHeader[1]) << 8)
            | (UInt32(respHeader[2]) << 16)
            | (UInt32(respHeader[3]) << 24)
        let respLen = Int(respLenU32)
        guard respLen > 0, respLen <= maxBridgeWireBytes else {
            return .failed("Solen response length out of bounds: \(respLen)")
        }
        guard let respBody = readExact(fd: fd, count: respLen) else {
            return .failed("Failed to read response payload from Solen")
        }
        return .success(respBody)
    }

    private static func writeAll(fd: Int32, data: Data) -> Bool {
        return data.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return true }
            var offset = 0
            while offset < data.count {
                let written = Darwin.send(fd, base.advanced(by: offset), data.count - offset, 0)
                if written > 0 {
                    offset += written
                } else if written < 0 && errno == EINTR {
                    continue
                } else {
                    return false
                }
            }
            return true
        }
    }

    private static func readExact(fd: Int32, count: Int) -> Data? {
        var buffer = Data(count: count)
        let ok = buffer.withUnsafeMutableBytes { raw -> Bool in
            guard let base = raw.baseAddress else { return false }
            var offset = 0
            while offset < count {
                let got = Darwin.recv(fd, base.advanced(by: offset), count - offset, 0)
                if got > 0 {
                    offset += got
                } else if got < 0 && errno == EINTR {
                    continue
                } else {
                    return false
                }
            }
            return true
        }
        return ok ? buffer : nil
    }
}
