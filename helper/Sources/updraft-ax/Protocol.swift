import CoreGraphics
import Foundation
import os

struct ReadyResponse: Encodable, Sendable {
    let ready: Bool
    let error: String?
}

struct ErrorResponse: Encodable, Sendable {
    let id: UInt64
    let ok: Bool
    let error: String

    init(id: UInt64, error: String) {
        self.id = id
        self.ok = false
        self.error = error
    }
}

struct FocusedResponse: Encodable, Sendable {
    let id: UInt64
    let ok: Bool
    let role: String
    let subrole: String
    let secure: Bool

    init(id: UInt64, role: String, subrole: String, secure: Bool) {
        self.id = id
        self.ok = true
        self.role = role
        self.subrole = subrole
        self.secure = secure
    }
}

struct FocusedDetail: Encodable, Sendable {
    let role: String
    let subrole: String
    let label: String
    let secure: Bool
}

struct ElementInfo: Encodable, Sendable {
    let id: Int
    let role: String
    let label: String
    let value: String
    let x: Double
    let y: Double
    let w: Double
    let h: Double
}

struct SnapshotResponse: Encodable, Sendable {
    let id: UInt64
    let ok: Bool
    let app: String
    let bundle: String
    let pid: Int32
    let window_title: String
    let focused: FocusedDetail?
    let elements: [ElementInfo]

    enum CodingKeys: String, CodingKey {
        case id, ok, app, bundle, pid, window_title, focused, elements
    }

    init(
        id: UInt64,
        app: String,
        bundle: String,
        pid: Int32,
        windowTitle: String,
        focused: FocusedDetail?,
        elements: [ElementInfo]
    ) {
        self.id = id
        self.ok = true
        self.app = app
        self.bundle = bundle
        self.pid = pid
        self.window_title = windowTitle
        self.focused = focused
        self.elements = elements
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(id, forKey: .id)
        try container.encode(ok, forKey: .ok)
        try container.encode(app, forKey: .app)
        try container.encode(bundle, forKey: .bundle)
        try container.encode(pid, forKey: .pid)
        try container.encode(window_title, forKey: .window_title)
        if let focused {
            try container.encode(focused, forKey: .focused)
        } else {
            try container.encodeNil(forKey: .focused)
        }
        try container.encode(elements, forKey: .elements)
    }
}

struct PressResponse: Encodable, Sendable {
    let id: UInt64
    let ok: Bool
    let pressed: Bool
    let x: Double
    let y: Double
    let w: Double
    let h: Double

    init(id: UInt64, pressed: Bool, frame: CGRect) {
        self.id = id
        self.ok = true
        self.pressed = pressed
        self.x = frame.origin.x.isFinite ? Double(frame.origin.x) : 0
        self.y = frame.origin.y.isFinite ? Double(frame.origin.y) : 0
        self.w = frame.size.width.isFinite ? Double(frame.size.width) : 0
        self.h = frame.size.height.isFinite ? Double(frame.size.height) : 0
    }
}

enum ParsedOp: Sendable {
    case snapshot(max: Int, budgetMs: Int)
    case press(targetId: Int?)
    case focused
    case unknown(String)
}

struct ParsedRequest: Sendable {
    let id: UInt64
    let op: ParsedOp
}

enum RequestParser {
    static func parse(line: String) -> ParsedRequest? {
        guard let data = line.data(using: .utf8),
              let raw = try? JSONSerialization.jsonObject(with: data, options: []),
              let dict = raw as? [String: Any],
              let id = parseUInt64(dict["id"]),
              let opName = dict["op"] as? String else {
            return nil
        }

        switch opName {
        case "snapshot":
            let maxCount = Swift.max(0, parseInt(dict["max"]) ?? 80)
            let budgetMs = Swift.max(1, parseInt(dict["budget_ms"]) ?? 300)
            return ParsedRequest(id: id, op: .snapshot(max: maxCount, budgetMs: budgetMs))

        case "press":
            let targetId =
                parseInt(dict["element"]) ??
                parseInt(dict["element_id"]) ??
                parseInt(dict["target_id"]) ??
                parseInt(dict["index"])
            return ParsedRequest(id: id, op: .press(targetId: targetId))

        case "focused":
            return ParsedRequest(id: id, op: .focused)

        default:
            return ParsedRequest(id: id, op: .unknown(opName))
        }
    }

    private static func parseUInt64(_ value: Any?) -> UInt64? {
        guard let num = value as? NSNumber else { return nil }
        if CFGetTypeID(num) == CFBooleanGetTypeID() { return nil }
        let d = num.doubleValue
        if !d.isFinite || d < 0 || d.rounded(.towardZero) != d { return nil }
        return num.uint64Value
    }

    private static func parseInt(_ value: Any?) -> Int? {
        guard let num = value as? NSNumber else { return nil }
        if CFGetTypeID(num) == CFBooleanGetTypeID() { return nil }
        let d = num.doubleValue
        if !d.isFinite || d.rounded(.towardZero) != d { return nil }
        return num.intValue
    }
}

final class StdoutWriter: Sendable {
    private let lock = OSAllocatedUnfairLock()

    func send<T: Encodable>(_ payload: T, fallbackId: UInt64? = nil) {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.withoutEscapingSlashes]
        var data: Data
        if let encoded = try? encoder.encode(payload) {
            data = encoded
        } else if let id = fallbackId {
            let fallback = ErrorResponse(id: id, error: "Failed to encode response.")
            data = (try? encoder.encode(fallback))
                ?? Data("{\"id\":\(id),\"ok\":false,\"error\":\"Failed to encode response.\"}".utf8)
        } else {
            data = Data("{\"ready\":false,\"error\":\"Failed to encode response.\"}".utf8)
        }
        data.append(0x0A)
        let line = data
        lock.withLock {
            try? FileHandle.standardOutput.write(contentsOf: line)
        }
    }
}
