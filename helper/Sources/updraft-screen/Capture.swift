import CoreGraphics
import CoreImage
import CoreMedia
import CoreVideo
import Foundation
import ImageIO
@preconcurrency import ScreenCaptureKit
import UniformTypeIdentifiers

// MARK: - Sendable Wrappers & Snapshots

final class PixelBufferBox: @unchecked Sendable {
    let buffer: CVPixelBuffer

    init(_ buffer: CVPixelBuffer) {
        self.buffer = buffer
    }
}

struct FrameSnapshot: Sendable {
    let pixelBuffer: PixelBufferBox
    let displayBounds: CGRect
    let ageMs: Int
    let changedMsAgo: Int
}

struct StreamStatusSnapshot: Sendable {
    let fpsMeasured: Double
    let frames: UInt64
    let lastFrameAgeMs: Int
}

struct EncodedJPEGInfo: Sendable {
    let width: Int
    let height: Int
}

// MARK: - Thumbnail & Change Detection

enum Thumbnailer {
    static let width = 64
    static let height = 40
    static let pixelCount = width * height
    static let madThreshold = 1.5

    /// Computes a 64x40 grayscale thumbnail (0-255) from a 32BGRA CVPixelBuffer.
    static func makeGrayscaleThumbnail(from pixelBuffer: CVPixelBuffer) -> [UInt8]? {
        CVPixelBufferLockBaseAddress(pixelBuffer, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, .readOnly) }

        guard let baseAddress = CVPixelBufferGetBaseAddress(pixelBuffer) else {
            return nil
        }

        let srcW = CVPixelBufferGetWidth(pixelBuffer)
        let srcH = CVPixelBufferGetHeight(pixelBuffer)
        let bytesPerRow = CVPixelBufferGetBytesPerRow(pixelBuffer)
        guard srcW > 0, srcH > 0, bytesPerRow >= srcW * 4 else {
            return nil
        }

        let ptr = baseAddress.assumingMemoryBound(to: UInt8.self)
        var thumb = [UInt8](repeating: 0, count: pixelCount)

        for ty in 0..<height {
            let y0 = (ty * srcH) / height
            let y1 = min(srcH - 1, ((ty * 2 + 1) * srcH) / (height * 2))
            let row0 = y0 * bytesPerRow
            let row1 = y1 * bytesPerRow

            for tx in 0..<width {
                let x0 = (tx * srcW) / width
                let x1 = min(srcW - 1, ((tx * 2 + 1) * srcW) / (width * 2))

                let o00 = row0 + x0 * 4
                let o01 = row0 + x1 * 4
                let o10 = row1 + x0 * 4
                let o11 = row1 + x1 * 4

                // BGRA layout: B=0, G=1, R=2
                let l00 = (29 * Int(ptr[o00]) + 150 * Int(ptr[o00 + 1]) + 77 * Int(ptr[o00 + 2])) >> 8
                let l01 = (29 * Int(ptr[o01]) + 150 * Int(ptr[o01 + 1]) + 77 * Int(ptr[o01 + 2])) >> 8
                let l10 = (29 * Int(ptr[o10]) + 150 * Int(ptr[o10 + 1]) + 77 * Int(ptr[o10 + 2])) >> 8
                let l11 = (29 * Int(ptr[o11]) + 150 * Int(ptr[o11 + 1]) + 77 * Int(ptr[o11 + 2])) >> 8

                thumb[ty * width + tx] = UInt8((l00 + l01 + l10 + l11) >> 2)
            }
        }

        return thumb
    }

    static func meanAbsoluteDifference(_ a: [UInt8], _ b: [UInt8]) -> Double {
        guard a.count == pixelCount, b.count == pixelCount else {
            return 255.0
        }
        var sum = 0
        for i in 0..<pixelCount {
            sum += abs(Int(a[i]) - Int(b[i]))
        }
        return Double(sum) / Double(pixelCount)
    }
}

// MARK: - Frame State Actor

actor FrameStore {
    private var displayBounds: CGRect
    private let startTimeNs: UInt64

    private var latestBuffer: PixelBufferBox?
    private var latestThumbnail: [UInt8]?
    private var totalFrames: UInt64 = 0
    private var lastFrameNs: UInt64?
    private var lastChangedNs: UInt64?
    private var recentFrameTimestampsNs: [UInt64] = []

    init(displayBounds: CGRect) {
        self.displayBounds = displayBounds
        self.startTimeNs = DispatchTime.now().uptimeNanoseconds
    }

    func setDisplayBounds(_ bounds: CGRect) {
        self.displayBounds = bounds
    }

    func update(buffer: PixelBufferBox, thumbnail: [UInt8]?, timestampNs: UInt64) {
        if let prevNs = lastFrameNs, timestampNs < prevNs {
            return
        }
        latestBuffer = buffer
        totalFrames &+= 1
        lastFrameNs = timestampNs

        if let thumb = thumbnail {
            if let prev = latestThumbnail {
                let mad = Thumbnailer.meanAbsoluteDifference(prev, thumb)
                if mad > Thumbnailer.madThreshold {
                    lastChangedNs = timestampNs
                }
            } else {
                lastChangedNs = timestampNs
            }
            latestThumbnail = thumb
        } else if lastChangedNs == nil {
            lastChangedNs = timestampNs
        }

        recentFrameTimestampsNs.append(timestampNs)
        pruneTimestamps(nowNs: timestampNs)
    }

    func latestSnapshot() -> FrameSnapshot? {
        guard let buffer = latestBuffer, let frameNs = lastFrameNs else {
            return nil
        }
        let nowNs = DispatchTime.now().uptimeNanoseconds
        let ageMs = nowNs >= frameNs ? Int((nowNs - frameNs) / 1_000_000) : 0
        let changedNs = lastChangedNs ?? frameNs
        let changedMsAgo = nowNs >= changedNs ? Int((nowNs - changedNs) / 1_000_000) : 0

        return FrameSnapshot(
            pixelBuffer: buffer,
            displayBounds: displayBounds,
            ageMs: ageMs,
            changedMsAgo: changedMsAgo
        )
    }

    func lastChangeTimestampNs() -> UInt64? {
        return lastChangedNs
    }

    func status() -> StreamStatusSnapshot {
        let nowNs = DispatchTime.now().uptimeNanoseconds
        pruneTimestamps(nowNs: nowNs)

        let windowSec = min(2.0, max(0.001, Double(nowNs &- startTimeNs) / 1_000_000_000.0))
        let fps = (Double(recentFrameTimestampsNs.count) / windowSec * 100.0).rounded() / 100.0
        let lastAgeMs: Int
        if let frameNs = lastFrameNs, nowNs >= frameNs {
            lastAgeMs = Int((nowNs - frameNs) / 1_000_000)
        } else {
            lastAgeMs = 0
        }

        return StreamStatusSnapshot(
            fpsMeasured: fps,
            frames: totalFrames,
            lastFrameAgeMs: lastAgeMs
        )
    }

    private func pruneTimestamps(nowNs: UInt64) {
        let windowNs: UInt64 = 2_000_000_000
        let cutoff = nowNs > windowNs ? nowNs - windowNs : 0
        if let firstValid = recentFrameTimestampsNs.firstIndex(where: { $0 >= cutoff }) {
            if firstValid > 0 {
                recentFrameTimestampsNs.removeFirst(firstValid)
            }
        } else if !recentFrameTimestampsNs.isEmpty {
            recentFrameTimestampsNs.removeAll(keepingCapacity: true)
        }
    }
}

// MARK: - Atomic JPEG Writer

final class JPEGEncoder: @unchecked Sendable {
    private let ciContext = CIContext(options: [.useSoftwareRenderer: false])
    private let encodeQueue = DispatchQueue(label: "updraft.screen.jpeg", qos: .userInitiated)

    enum EncodeError: Error, LocalizedError {
        case renderFailed
        case destinationFailed
        case finalizeFailed
        case renameFailed(Int32)

        var errorDescription: String? {
            switch self {
            case .renderFailed:
                return "Failed to render frame image."
            case .destinationFailed:
                return "Failed to create temporary JPEG file."
            case .finalizeFailed:
                return "Failed to encode JPEG image."
            case .renameFailed(let code):
                return "Failed to write JPEG atomically (errno \(code))."
            }
        }
    }

    func writeAtomicJPEG(
        from pixelBufferBox: PixelBufferBox,
        toPath path: String,
        maxEdge: Int,
        quality: Double
    ) async throws -> EncodedJPEGInfo {
        try await withCheckedThrowingContinuation { continuation in
            encodeQueue.async {
                do {
                    let info = try self.writeAtomicJPEGSync(
                        from: pixelBufferBox.buffer,
                        toPath: path,
                        maxEdge: maxEdge,
                        quality: quality
                    )
                    continuation.resume(returning: info)
                } catch {
                    continuation.resume(throwing: error)
                }
            }
        }
    }

    private func writeAtomicJPEGSync(
        from pixelBuffer: CVPixelBuffer,
        toPath path: String,
        maxEdge: Int,
        quality: Double
    ) throws -> EncodedJPEGInfo {
        var image = CIImage(cvPixelBuffer: pixelBuffer)
        let extent = image.extent
        let srcW = extent.width
        let srcH = extent.height
        let longEdge = max(srcW, srcH)

        let renderRect: CGRect
        if longEdge > Double(maxEdge), longEdge > 0 {
            let scale = Double(maxEdge) / longEdge
            let targetW = max(1, min(maxEdge, Int(floor(srcW * scale))))
            let targetH = max(1, min(maxEdge, Int(floor(srcH * scale))))
            let uniformScale = min(Double(targetW) / srcW, Double(targetH) / srcH)

            if let filter = CIFilter(name: "CILanczosScaleTransform") {
                filter.setValue(image, forKey: kCIInputImageKey)
                filter.setValue(uniformScale, forKey: kCIInputScaleKey)
                filter.setValue(1.0, forKey: kCIInputAspectRatioKey)
                if let output = filter.outputImage {
                    image = output
                }
            } else {
                image = image.transformed(by: CGAffineTransform(scaleX: uniformScale, y: uniformScale))
            }

            let clampedW = min(maxEdge, max(1, Int(floor(image.extent.width))))
            let clampedH = min(maxEdge, max(1, Int(floor(image.extent.height))))
            renderRect = CGRect(
                x: floor(image.extent.origin.x),
                y: floor(image.extent.origin.y),
                width: CGFloat(clampedW),
                height: CGFloat(clampedH)
            )
        } else {
            let clampedW = min(maxEdge, max(1, Int(floor(srcW))))
            let clampedH = min(maxEdge, max(1, Int(floor(srcH))))
            renderRect = CGRect(
                x: floor(extent.origin.x),
                y: floor(extent.origin.y),
                width: CGFloat(clampedW),
                height: CGFloat(clampedH)
            )
        }

        guard let cgImage = ciContext.createCGImage(image, from: renderRect) else {
            throw EncodeError.renderFailed
        }

        let targetURL = URL(fileURLWithPath: path)
        let parentDir = targetURL.deletingLastPathComponent()
        let tempURL = parentDir.appendingPathComponent(
            ".\(targetURL.lastPathComponent).tmp.\(UUID().uuidString)"
        )

        guard let destination = CGImageDestinationCreateWithURL(
            tempURL as CFURL,
            UTType.jpeg.identifier as CFString,
            1,
            nil
        ) else {
            throw EncodeError.destinationFailed
        }

        let properties: CFDictionary = [
            kCGImageDestinationLossyCompressionQuality: min(max(quality, 0.0), 1.0)
        ] as CFDictionary

        CGImageDestinationAddImage(destination, cgImage, properties)
        guard CGImageDestinationFinalize(destination) else {
            _ = Darwin.unlink(tempURL.path)
            throw EncodeError.finalizeFailed
        }

        if Darwin.rename(tempURL.path, targetURL.path) != 0 {
            let err = errno
            _ = Darwin.unlink(tempURL.path)
            throw EncodeError.renameFailed(err)
        }

        return EncodedJPEGInfo(width: cgImage.width, height: cgImage.height)
    }
}

// MARK: - ScreenCaptureKit Stream Manager

final class StreamOutputHandler: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private let store: FrameStore
    private let onStopped: @Sendable (Error) -> Void

    init(store: FrameStore, onStopped: @escaping @Sendable (Error) -> Void) {
        self.store = store
        self.onStopped = onStopped
        super.init()
    }

    func stream(
        _ stream: SCStream,
        didOutputSampleBuffer sampleBuffer: CMSampleBuffer,
        of type: SCStreamOutputType
    ) {
        guard type == .screen else { return }

        guard let attachmentsArray = CMSampleBufferGetSampleAttachmentsArray(
            sampleBuffer,
            createIfNecessary: false
        ) as? [[SCStreamFrameInfo: Any]],
              let attachments = attachmentsArray.first,
              let statusRaw = attachments[.status] as? Int,
              let status = SCFrameStatus(rawValue: statusRaw),
              status == .complete else {
            return
        }

        guard let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else {
            return
        }

        let nowNs = DispatchTime.now().uptimeNanoseconds
        let thumb = Thumbnailer.makeGrayscaleThumbnail(from: pixelBuffer)
        let box = PixelBufferBox(pixelBuffer)

        Task {
            await self.store.update(buffer: box, thumbnail: thumb, timestampNs: nowNs)
        }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        onStopped(error)
    }
}

actor ScreenCaptureManager {
    static let permissionDeniedMessage = "Screen Recording permission is off for Updraft."
    static let streamStoppedMessage = "Screen capture stopped."

    let store: FrameStore
    private let options: CLIOptions
    private let captureQueue: DispatchQueue
    private var stream: SCStream?
    private var outputHandler: StreamOutputHandler?
    private var streamActive = false
    private var isRestarting = false
    private var isShuttingDown = false

    private init(options: CLIOptions, store: FrameStore) {
        self.options = options
        self.store = store
        self.captureQueue = DispatchQueue(label: "updraft.screen.capture", qos: .userInitiated)
    }

    static func start(options: CLIOptions) async throws -> ScreenCaptureManager {
        guard CGPreflightScreenCaptureAccess() else {
            throw StartupError(message: permissionDeniedMessage)
        }

        let store = FrameStore(displayBounds: CGDisplayBounds(CGMainDisplayID()))
        let manager = ScreenCaptureManager(options: options, store: store)
        try await manager.startStream()
        return manager
    }

    func isStreamActive() -> Bool {
        return streamActive
    }

    func stop() async {
        isShuttingDown = true
        streamActive = false
        if let activeStream = stream {
            stream = nil
            outputHandler = nil
            try? await activeStream.stopCapture()
        }
    }

    private func startStream() async throws {
        guard CGPreflightScreenCaptureAccess() else {
            throw StartupError(message: Self.permissionDeniedMessage)
        }

        let content: SCShareableContent
        do {
            content = try await SCShareableContent.excludingDesktopWindows(
                false,
                onScreenWindowsOnly: false
            )
        } catch {
            if Self.isPermissionError(error) || !CGPreflightScreenCaptureAccess() {
                throw StartupError(message: Self.permissionDeniedMessage)
            }
            throw StartupError(message: "Failed to query displays: \(error.localizedDescription)")
        }

        let mainDisplayID = CGMainDisplayID()
        guard let display = content.displays.first(where: { $0.displayID == mainDisplayID })
            ?? content.displays.first else {
            throw StartupError(message: "No display available for capture.")
        }

        let displayBounds = CGDisplayBounds(display.displayID)
        await store.setDisplayBounds(displayBounds)

        let excludeSet = Set(options.excludeBundles)
        let excludedApps = content.applications.filter { excludeSet.contains($0.bundleIdentifier) }

        let filter = SCContentFilter(
            display: display,
            excludingApplications: excludedApps,
            exceptingWindows: []
        )

        let config = SCStreamConfiguration()
        config.minimumFrameInterval = CMTime(seconds: 1.0 / options.fps, preferredTimescale: 600)
        config.showsCursor = true
        config.pixelFormat = kCVPixelFormatType_32BGRA
        config.queueDepth = 5

        if let mode = CGDisplayCopyDisplayMode(display.displayID) {
            config.width = mode.pixelWidth
            config.height = mode.pixelHeight
        } else {
            config.width = display.width
            config.height = display.height
        }

        let handler = StreamOutputHandler(store: store) { [weak self] error in
            guard let self else { return }
            Task {
                await self.handleStreamStopped(error: error)
            }
        }
        let newStream = SCStream(filter: filter, configuration: config, delegate: handler)

        do {
            try newStream.addStreamOutput(handler, type: .screen, sampleHandlerQueue: captureQueue)
            try await newStream.startCapture()
        } catch {
            if Self.isPermissionError(error) || !CGPreflightScreenCaptureAccess() {
                throw StartupError(message: Self.permissionDeniedMessage)
            }
            throw StartupError(message: "Failed to start screen capture: \(error.localizedDescription)")
        }

        self.stream = newStream
        self.outputHandler = handler
        self.streamActive = true
    }

    private func handleStreamStopped(error: Error) async {
        if isShuttingDown { return }

        logStderr("stream stopped with error: \(error.localizedDescription)")
        streamActive = false
        stream = nil
        outputHandler = nil

        if isRestarting { return }
        isRestarting = true
        defer { isRestarting = false }

        let backoffsNs: [UInt64] = [500_000_000, 1_000_000_000, 2_000_000_000]
        for (idx, delayNs) in backoffsNs.enumerated() {
            let attempt = idx + 1
            try? await Task.sleep(nanoseconds: delayNs)
            if isShuttingDown { return }

            do {
                try await startStream()
                logStderr("stream restarted on attempt \(attempt)")
                return
            } catch let err as StartupError {
                logStderr("stream restart attempt \(attempt) failed: \(err.message)")
            } catch {
                logStderr("stream restart attempt \(attempt) failed: \(error.localizedDescription)")
            }
        }

        logStderr("stream restart exhausted after 3 attempts")
    }

    private static func isPermissionError(_ error: Error) -> Bool {
        if let scError = error as? SCStreamError, scError.code == .userDeclined {
            return true
        }
        let nsError = error as NSError
        return nsError.code == -3801
    }
}

struct StartupError: Error, Sendable {
    let message: String
}
