import Foundation
import FoundationModels

@Generable
enum RouteKind: String, Sendable {
    case open_url
    case open_app
    case web_search
    case complex
}

@Generable
struct RouteDecision: Sendable {
    @Guide(description: "open_url, open_app, web_search, or complex")
    var kind: RouteKind

    @Guide(description: "https URL, app name, search query, or empty for complex")
    var arg: String

    @Guide(description: "false only if cut off mid-sentence, else true")
    var complete: Bool
}

private let routerInstructions = """
Classify macOS voice commands into kind, arg, complete.
- open_url: only "go to/open <site>" or searching a site: GitHub github.com/search?q=, YouTube www.youtube.com/results?search_query=, Google www.google.com/search?q=, Wikipedia en.wikipedia.org/w/index.php?search=, Amazon www.amazon.com/s?k=, Reddit www.reddit.com/search/?q=, X x.com/search?q=, LinkedIn www.linkedin.com/search/results/all/?keywords=, Stack Overflow stackoverflow.com/search?q=, npm www.npmjs.com/search?q=, crates.io crates.io/search?q=. Always https://, %20 for spaces, keep exact user words.
- open_app: only "open/launch/start <app>". arg=app name.
- web_search: "search (the web/Google) for <x>" or "look up <x>". arg=query.
- complex: multi-step, typing, clicking, UI/screen actions, replying, sending, or unsure. arg="".
- complete: true for finished commands (including complex); false only if cut off mid-sentence (then kind=complex, arg="").

Examples (text -> kind | arg | complete):
"go to github and search for ocean v2" -> open_url | https://github.com/search?q=ocean%20v2 | true
"open spotify" -> open_app | Spotify | true
"search the web for best ramen in makati" -> web_search | best ramen in makati | true
"open notes and write a shopping list" -> complex | | true
"reply to the last email from Dana" -> complex | | true
"go to chrome where" -> complex | | false
"youtube lofi beats" -> open_url | https://www.youtube.com/results?search_query=lofi%20beats | true
"click the blue button" -> complex | | true
"go to reddit" -> open_url | https://www.reddit.com | true
"look up weather in tokyo" -> web_search | weather in tokyo | true
"""

// MARK: - Protocol Types

private struct ReadyResponse: Encodable, Sendable {
    let ready: Bool
    let error: String?
}

private struct IncomingRequest: Decodable, Sendable {
    let id: UInt64
    let op: String
    let text: String?
}

private struct ErrorResponse: Encodable, Sendable {
    let id: UInt64
    let ok: Bool = false
    let error: String
}

private struct PrewarmResponse: Encodable, Sendable {
    let id: UInt64
    let ok: Bool = true
}

private struct RouteResponse: Encodable, Sendable {
    let id: UInt64
    let ok: Bool = true
    let kind: String
    let arg: String
    let complete: Bool
    let ms: Int
}

// MARK: - Stdout Writer

private actor LineWriter {
    private let encoder: JSONEncoder = {
        let enc = JSONEncoder()
        enc.outputFormatting = [.withoutEscapingSlashes]
        return enc
    }()

    func write<T: Encodable & Sendable>(_ value: T) {
        guard var data = try? encoder.encode(value) else { return }
        data.append(0x0A)
        FileHandle.standardOutput.write(data)
    }
}

// MARK: - Validation & Routing

private struct ValidatedRoute: Sendable {
    let kind: RouteKind
    let arg: String
    let complete: Bool
}

private func validateDecision(_ decision: RouteDecision) -> ValidatedRoute {
    if !decision.complete {
        return ValidatedRoute(kind: .complex, arg: "", complete: false)
    }

    let trimmedArg = decision.arg.trimmingCharacters(in: .whitespacesAndNewlines)

    switch decision.kind {
    case .open_url:
        if let url = parseValidHTTPSURL(trimmedArg) {
            return ValidatedRoute(kind: .open_url, arg: url.absoluteString, complete: true)
        }
        return ValidatedRoute(kind: .complex, arg: "", complete: true)

    case .open_app:
        if !trimmedArg.isEmpty {
            return ValidatedRoute(kind: .open_app, arg: trimmedArg, complete: true)
        }
        return ValidatedRoute(kind: .complex, arg: "", complete: true)

    case .web_search:
        if !trimmedArg.isEmpty {
            return ValidatedRoute(kind: .web_search, arg: trimmedArg, complete: true)
        }
        return ValidatedRoute(kind: .complex, arg: "", complete: true)

    case .complex:
        return ValidatedRoute(kind: .complex, arg: "", complete: true)
    }
}

private func parseValidHTTPSURL(_ raw: String) -> URL? {
    guard !raw.isEmpty else { return nil }
    guard let components = URLComponents(string: raw),
          let scheme = components.scheme?.lowercased(),
          scheme == "https",
          let host = components.host,
          !host.isEmpty,
          let url = components.url
    else {
        return nil
    }
    return url
}

// MARK: - Session Pool

private actor SessionPool {
    private let targetSize = 2
    private var ready: [LanguageModelSession] = []

    func prewarmAll() {
        while ready.count < targetSize {
            ready.append(Self.makePrewarmed())
        }
    }

    func take() -> LanguageModelSession {
        let session: LanguageModelSession
        if !ready.isEmpty {
            session = ready.removeFirst()
        } else {
            session = LanguageModelSession(instructions: routerInstructions)
        }
        Task { [weak self] in
            let replacement = Self.makePrewarmed()
            await self?.store(replacement)
        }
        return session
    }

    private func store(_ session: LanguageModelSession) {
        if ready.count < targetSize {
            ready.append(session)
        }
    }

    private nonisolated static func makePrewarmed() -> LanguageModelSession {
        let session = LanguageModelSession(instructions: routerInstructions)
        session.prewarm()
        return session
    }
}

private func runRoute(text: String, pool: SessionPool) async throws -> (ValidatedRoute, Int) {
    let clock = ContinuousClock()
    let start = clock.now

    let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
    if trimmed.isEmpty {
        let elapsed = elapsedMs(since: start, clock: clock)
        return (ValidatedRoute(kind: .complex, arg: "", complete: false), elapsed)
    }

    let session = await pool.take()
    let options = GenerationOptions(temperature: 0)
    let response = try await session.respond(
        to: trimmed,
        generating: RouteDecision.self,
        options: options
    )

    let validated = validateDecision(response.content)
    let elapsed = elapsedMs(since: start, clock: clock)
    return (validated, elapsed)
}

private func elapsedMs(since start: ContinuousClock.Instant, clock: ContinuousClock) -> Int {
    let duration = start.duration(to: clock.now)
    let seconds = duration.components.seconds
    let attoseconds = duration.components.attoseconds
    return Int(seconds * 1000 + attoseconds / 1_000_000_000_000_000)
}

// MARK: - Stdin Reader

private func stdinLines() -> AsyncStream<String> {
    AsyncStream { continuation in
        DispatchQueue.global(qos: .userInitiated).async {
            while let line = readLine(strippingNewline: true) {
                continuation.yield(line)
            }
            continuation.finish()
        }
    }
}

// MARK: - Entry Point

@main
struct UpdraftRouter {
    private static let unavailableError = "On-device model unavailable."

    static func main() async {
        let writer = LineWriter()

        let model = SystemLanguageModel.default
        let isAvailable: Bool
        if case .available = model.availability {
            isAvailable = true
        } else {
            isAvailable = false
        }

        let pool = SessionPool()

        if isAvailable {
            await pool.prewarmAll()
            await writer.write(ReadyResponse(ready: true, error: nil))
        } else {
            await writer.write(ReadyResponse(ready: false, error: unavailableError))
        }

        await withTaskGroup(of: Void.self) { group in
            for await line in stdinLines() {
                group.addTask {
                    await handleLine(line, isAvailable: isAvailable, pool: pool, writer: writer)
                }
            }
        }
    }

    private static func handleLine(
        _ line: String,
        isAvailable: Bool,
        pool: SessionPool,
        writer: LineWriter
    ) async {
        guard let data = line.data(using: .utf8),
              let request = try? JSONDecoder().decode(IncomingRequest.self, from: data)
        else {
            await writer.write(ErrorResponse(id: 0, error: "bad request"))
            return
        }

        guard isAvailable else {
            await writer.write(ErrorResponse(id: request.id, error: unavailableError))
            return
        }

        switch request.op {
        case "prewarm":
            await pool.prewarmAll()
            await writer.write(PrewarmResponse(id: request.id))

        case "route":
            guard let text = request.text else {
                await writer.write(ErrorResponse(id: request.id, error: "missing text"))
                return
            }
            do {
                let (result, ms) = try await runRoute(text: text, pool: pool)
                await writer.write(RouteResponse(
                    id: request.id,
                    kind: result.kind.rawValue,
                    arg: result.arg,
                    complete: result.complete,
                    ms: ms
                ))
            } catch {
                await writer.write(ErrorResponse(id: request.id, error: "routing failed"))
            }

        default:
            await writer.write(ErrorResponse(id: request.id, error: "unknown op"))
        }
    }
}
