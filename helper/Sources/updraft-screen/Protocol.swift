import Foundation

// MARK: - CLI Arguments

struct CLIOptions: Sendable {
    var excludeBundles: [String] = []
    var fps: Double = 10.0

    static func parse(_ arguments: [String]) -> CLIOptions {
        var options = CLIOptions()
        var index = 1
        while index < arguments.count {
            let arg = arguments[index]
            switch arg {
            case "--exclude-bundle":
                if index + 1 < arguments.count {
                    options.excludeBundles.append(arguments[index + 1])
                    index += 2
                } else {
                    index += 1
                }
            case "--fps":
                if index + 1 < arguments.count {
                    if let parsed = Double(arguments[index + 1]), parsed > 0, parsed.isFinite {
                        options.fps = min(parsed, 120.0)
                    }
                    index += 2
                } else {
                    index += 1
                }
            default:
                index += 1
            }
        }
        return options
    }
}

// MARK: - Requests

struct BaseRequest: Decodable, Sendable {
    let id: UInt64
    let op: String
}

struct FrameRequest: Decodable, Sendable {
    let path: String
    let max_edge: Int?
    let quality: Double?
}

struct SettleRequest: Decodable, Sendable {
    let quiet_ms: Int?
    let max_ms: Int?
}

// MARK: - Responses

struct ReadyResponse: Encodable, Sendable {
    let ready: Bool
    let error: String?
}

struct ErrorResponse: Encodable, Sendable {
    let id: UInt64
    let ok: Bool = false
    let error: String
}

struct FrameResponse: Encodable, Sendable {
    let id: UInt64
    let ok: Bool = true
    let width: Int
    let height: Int
    let display_w_pt: Double
    let display_h_pt: Double
    let display_x_pt: Double
    let display_y_pt: Double
    let age_ms: Int
    let changed_ms_ago: Int
}

struct SettleResponse: Encodable, Sendable {
    let id: UInt64
    let ok: Bool = true
    let settled: Bool
    let waited_ms: Int
}

struct StatusResponse: Encodable, Sendable {
    let id: UInt64
    let ok: Bool = true
    let fps_measured: Double
    let frames: UInt64
    let last_frame_age_ms: Int
}

// MARK: - Stdout Writer

final class StdoutWriter: @unchecked Sendable {
    private let lock = NSLock()
    private let encoder: JSONEncoder

    init() {
        let enc = JSONEncoder()
        enc.outputFormatting = [.withoutEscapingSlashes]
        self.encoder = enc
    }

    func send<T: Encodable>(_ value: T) {
        lock.lock()
        defer { lock.unlock() }

        guard var data = try? encoder.encode(value) else {
            return
        }
        data.append(0x0A) // newline
        data.withUnsafeBytes { rawBuffer in
            guard let base = rawBuffer.baseAddress else { return }
            var remaining = rawBuffer.count
            var offset = 0
            while remaining > 0 {
                let written = Darwin.write(STDOUT_FILENO, base.advanced(by: offset), remaining)
                if written > 0 {
                    offset += written
                    remaining -= written
                } else if written == -1 && errno == EINTR {
                    continue
                } else {
                    break
                }
            }
        }
    }
}

func logStderr(_ message: String) {
    let line = "updraft-screen: \(message)\n"
    line.withCString { ptr in
        _ = Darwin.fputs(ptr, stderr)
        _ = Darwin.fflush(stderr)
    }
}
