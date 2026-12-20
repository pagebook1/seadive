import Foundation

actor InFlightTracker {
    private var tasks: [UUID: Task<Void, Never>] = [:]

    func spawn(_ operation: @Sendable @escaping () async -> Void) {
        let id = UUID()
        let task = Task.detached {
            await operation()
            await self.finish(id)
        }
        tasks[id] = task
    }

    private func finish(_ id: UUID) {
        tasks.removeValue(forKey: id)
    }

    func waitAll(timeoutSeconds: Double) async {
        let deadlineNs = DispatchTime.now().uptimeNanoseconds + UInt64(timeoutSeconds * 1_000_000_000)
        while !tasks.isEmpty {
            let nowNs = DispatchTime.now().uptimeNanoseconds
            if nowNs >= deadlineNs {
                for task in tasks.values {
                    task.cancel()
                }
                break
            }
            let remainingNs = deadlineNs - nowNs
            try? await Task.sleep(nanoseconds: min(20_000_000, remainingNs))
        }
    }
}

@main
struct UpdraftScreenApp {
    static func main() async {
        let options = CLIOptions.parse(CommandLine.arguments)
        let writer = StdoutWriter()
        let jpegEncoder = JPEGEncoder()
        let tracker = InFlightTracker()

        var captureManager: ScreenCaptureManager?
        var startupErrorMessage: String?

        do {
            captureManager = try await ScreenCaptureManager.start(options: options)
            writer.send(ReadyResponse(ready: true, error: nil))
        } catch let err as StartupError {
            startupErrorMessage = err.message
            writer.send(ReadyResponse(ready: false, error: err.message))
        } catch {
            let msg = ScreenCaptureManager.permissionDeniedMessage
            startupErrorMessage = msg
            writer.send(ReadyResponse(ready: false, error: msg))
        }

        let lines = AsyncStream<String> { continuation in
            let thread = Thread {
                while let line = readLine(strippingNewline: true) {
                    continuation.yield(line)
                }
                continuation.finish()
            }
            thread.name = "updraft.screen.stdin"
            thread.start()
        }

        let activeManager = captureManager
        let activeError = startupErrorMessage

        for await line in lines {
            let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
            if trimmed.isEmpty {
                continue
            }
            await tracker.spawn {
                await handleLine(
                    trimmed,
                    manager: activeManager,
                    startupError: activeError,
                    jpegEncoder: jpegEncoder,
                    writer: writer
                )
            }
        }

        await tracker.waitAll(timeoutSeconds: 3.0)

        if let manager = activeManager {
            await manager.stop()
        }
    }

    private static func handleLine(
        _ line: String,
        manager: ScreenCaptureManager?,
        startupError: String?,
        jpegEncoder: JPEGEncoder,
        writer: StdoutWriter
    ) async {
        guard let data = line.data(using: .utf8),
              let base = try? JSONDecoder().decode(BaseRequest.self, from: data) else {
            writer.send(ErrorResponse(id: 0, error: "bad request"))
            return
        }

        if let startupError {
            writer.send(ErrorResponse(id: base.id, error: startupError))
            return
        }

        guard let manager else {
            writer.send(ErrorResponse(id: base.id, error: ScreenCaptureManager.streamStoppedMessage))
            return
        }

        switch base.op {
        case "frame":
            await handleFrame(
                id: base.id,
                data: data,
                manager: manager,
                jpegEncoder: jpegEncoder,
                writer: writer
            )
        case "settle":
            await handleSettle(
                id: base.id,
                data: data,
                manager: manager,
                writer: writer
            )
        case "status":
            await handleStatus(
                id: base.id,
                store: manager.store,
                writer: writer
            )
        default:
            writer.send(ErrorResponse(id: base.id, error: "unknown op: \(base.op)"))
        }
    }

    private static func handleFrame(
        id: UInt64,
        data: Data,
        manager: ScreenCaptureManager,
        jpegEncoder: JPEGEncoder,
        writer: StdoutWriter
    ) async {
        guard let req = try? JSONDecoder().decode(FrameRequest.self, from: data),
              !req.path.isEmpty else {
            writer.send(ErrorResponse(id: id, error: "invalid frame request: path is required"))
            return
        }

        guard await manager.isStreamActive() else {
            writer.send(ErrorResponse(id: id, error: ScreenCaptureManager.streamStoppedMessage))
            return
        }

        let maxEdge = max(1, req.max_edge ?? 1280)
        let quality = req.quality ?? 0.7
        let store = manager.store

        // Wait briefly for the very first frame if called right after startup.
        var snapshot = await store.latestSnapshot()
        if snapshot == nil {
            let deadlineNs = DispatchTime.now().uptimeNanoseconds + 1_000_000_000
            while snapshot == nil && DispatchTime.now().uptimeNanoseconds < deadlineNs {
                if !(await manager.isStreamActive()) {
                    writer.send(ErrorResponse(id: id, error: ScreenCaptureManager.streamStoppedMessage))
                    return
                }
                try? await Task.sleep(nanoseconds: 20_000_000)
                snapshot = await store.latestSnapshot()
            }
        }

        guard await manager.isStreamActive() else {
            writer.send(ErrorResponse(id: id, error: ScreenCaptureManager.streamStoppedMessage))
            return
        }

        guard let frame = snapshot else {
            writer.send(ErrorResponse(id: id, error: "no frame available yet"))
            return
        }

        do {
            let info = try await jpegEncoder.writeAtomicJPEG(
                from: frame.pixelBuffer,
                toPath: req.path,
                maxEdge: maxEdge,
                quality: quality
            )
            writer.send(FrameResponse(
                id: id,
                width: info.width,
                height: info.height,
                display_w_pt: frame.displayBounds.size.width,
                display_h_pt: frame.displayBounds.size.height,
                display_x_pt: frame.displayBounds.origin.x,
                display_y_pt: frame.displayBounds.origin.y,
                age_ms: frame.ageMs,
                changed_ms_ago: frame.changedMsAgo
            ))
        } catch {
            writer.send(ErrorResponse(id: id, error: error.localizedDescription))
        }
    }

    private static func handleSettle(
        id: UInt64,
        data: Data,
        manager: ScreenCaptureManager,
        writer: StdoutWriter
    ) async {
        guard await manager.isStreamActive() else {
            writer.send(ErrorResponse(id: id, error: ScreenCaptureManager.streamStoppedMessage))
            return
        }

        let req = (try? JSONDecoder().decode(SettleRequest.self, from: data))
            ?? SettleRequest(quiet_ms: nil, max_ms: nil)
        let quietMs = max(0, req.quiet_ms ?? 250)
        let maxMs = max(0, req.max_ms ?? 2500)
        let store = manager.store

        let startNs = DispatchTime.now().uptimeNanoseconds
        let maxNs = UInt64(maxMs) * 1_000_000

        while true {
            guard await manager.isStreamActive() else {
                writer.send(ErrorResponse(id: id, error: ScreenCaptureManager.streamStoppedMessage))
                return
            }

            let nowNs = DispatchTime.now().uptimeNanoseconds
            let elapsedNs = nowNs >= startNs ? nowNs - startNs : 0
            let waitedMs = Int(elapsedNs / 1_000_000)

            if let lastChangedNs = await store.lastChangeTimestampNs() {
                let quietElapsedMs = nowNs >= lastChangedNs ? Int((nowNs - lastChangedNs) / 1_000_000) : 0
                if quietElapsedMs >= quietMs {
                    writer.send(SettleResponse(id: id, settled: true, waited_ms: waitedMs))
                    return
                }
            }

            if elapsedNs >= maxNs {
                writer.send(SettleResponse(id: id, settled: false, waited_ms: waitedMs))
                return
            }

            let remainingNs = maxNs - elapsedNs
            let sleepNs = min(20_000_000, remainingNs)
            try? await Task.sleep(nanoseconds: sleepNs)
        }
    }

    private static func handleStatus(
        id: UInt64,
        store: FrameStore,
        writer: StdoutWriter
    ) async {
        let st = await store.status()
        writer.send(StatusResponse(
            id: id,
            fps_measured: st.fpsMeasured,
            frames: st.frames,
            last_frame_age_ms: st.lastFrameAgeMs
        ))
    }
}
