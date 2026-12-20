@preconcurrency import AVFAudio
import os
import Foundation
import Speech

private struct Failure: LocalizedError {
    let errorDescription: String?
    init(_ message: String) { errorDescription = message }
}

@main
struct Transcribe {
    static func main() async {
        do {
            print(try await run(Array(CommandLine.arguments.dropFirst())))
        } catch {
            FileHandle.standardError.write(Data("\(error.localizedDescription)\n".utf8))
            exit(1)
        }
    }

    private static func run(_ args: [String]) async throws -> String {
        let statusOnly = args == ["--status"]
        let install = args == ["--install"]
        var hints = [String]()
        if !statusOnly && !install {
            var options = args.makeIterator()
            while let option = options.next() {
                guard option == "--hint", let value = options.next(), !value.isEmpty else {
                    throw Failure("Usage: seadive-speech [--status | --install | --hint phrase ...]")
                }
                hints.append(value)
            }
        }

        guard SpeechTranscriber.isAvailable, let locale = await englishLocale() else {
            if statusOnly { return "unavailable" }
            throw Failure("On-device English speech recognition is unavailable.")
        }
        let transcriber = SpeechTranscriber(locale: locale, preset: .transcription)
        var status = await AssetInventory.status(forModules: [transcriber])
        if statusOnly {
            switch status {
            case .installed: return "installed"
            case .supported, .downloading: return "available"
            default: return "unavailable"
            }
        }
        if install && (status == .supported || status == .downloading) {
            let request = try await AssetInventory.assetInstallationRequest(supporting: [transcriber])
            try await request?.downloadAndInstall()
            status = await AssetInventory.status(forModules: [transcriber])
        }
        guard status == .installed else {
            throw Failure("On-device English speech assets are not installed.")
        }
        if install { return "installed" }

        let pcm = try FileHandle.standardInput.readToEnd() ?? Data()
        guard let format = await SpeechAnalyzer.bestAvailableAudioFormat(compatibleWith: [transcriber]) else {
            throw Failure("No compatible speech audio format.")
        }
        let input = try audioInput(pcm, format: format)
        let analyzer = SpeechAnalyzer(modules: [transcriber])
        if !hints.isEmpty {
            let context = AnalysisContext()
            context.contextualStrings[.general] = hints
            try await analyzer.setContext(context)
        }
        let stream = AsyncStream<AnalyzerInput> { continuation in
            continuation.yield(input)
            continuation.finish()
        }
        async let transcript = collectResults(transcriber)
        do {
            try await analyzer.start(inputSequence: stream)
            try await analyzer.finalizeAndFinishThroughEndOfInput()
            return try await transcript
        } catch {
            await analyzer.cancelAndFinishNow()
            throw error
        }
    }

    private static func englishLocale() async -> Locale? {
        let installed = await SpeechTranscriber.installedLocales.filter {
            $0.language.languageCode == "en"
        }
        if let locale = installed.first(where: { $0.region == "US" }) ?? installed.first {
            return locale
        }
        return await SpeechTranscriber.supportedLocale(equivalentTo: Locale(identifier: "en-US"))
    }

    private static func collectResults(_ transcriber: SpeechTranscriber) async throws -> String {
        var text = ""
        for try await result in transcriber.results where result.isFinal {
            text += String(result.text.characters)
        }
        let line = text.split(whereSeparator: \.isWhitespace).joined(separator: " ")
        guard !line.isEmpty else { throw Failure("No speech recognized.") }
        return line
    }

    // The caller sends a single short utterance as signed 16-bit little-endian mono PCM.
    private static func audioInput(_ pcm: Data, format: AVAudioFormat) throws -> AnalyzerInput {
        guard !pcm.isEmpty, pcm.count.isMultiple(of: 2), pcm.count <= 16_000 * 2 * 60 else {
            throw Failure("Expected up to one minute of 16 kHz mono Int16 PCM.")
        }
        let frames = AVAudioFrameCount(pcm.count / 2)
        guard let source = AVAudioFormat(commonFormat: .pcmFormatInt16, sampleRate: 16_000,
                                         channels: 1, interleaved: false),
              let buffer = AVAudioPCMBuffer(pcmFormat: source, frameCapacity: frames),
              let samples = buffer.int16ChannelData?[0] else {
            throw Failure("Could not allocate speech input.")
        }
        buffer.frameLength = frames
        pcm.copyBytes(to: UnsafeMutableRawBufferPointer(start: samples, count: pcm.count))
        if source == format { return AnalyzerInput(buffer: buffer) }

        let capacity = AVAudioFrameCount(ceil(Double(frames) * format.sampleRate / source.sampleRate))
        guard let converter = AVAudioConverter(from: source, to: format),
              let output = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: capacity) else {
            throw Failure("Could not prepare speech audio conversion.")
        }
        let supplied = OSAllocatedUnfairLock(initialState: false)
        var error: NSError?
        let status = converter.convert(to: output, error: &error) { _, inputStatus in
            let first = supplied.withLock { sent in
                defer { sent = true }
                return !sent
            }
            inputStatus.pointee = first ? .haveData : .endOfStream
            return first ? buffer : nil
        }
        if let error { throw error }
        guard status != .error, output.frameLength > 0 else {
            throw Failure("Could not convert speech audio.")
        }
        return AnalyzerInput(buffer: output)
    }
}
