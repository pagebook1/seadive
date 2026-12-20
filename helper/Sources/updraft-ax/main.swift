import ApplicationServices
import Foundation

let writer = StdoutWriter()
let trusted = AXIsProcessTrusted()
let readyError: String? = trusted ? nil : "Accessibility permission is off for Updraft."

writer.send(ReadyResponse(ready: trusted, error: readyError))

let engine = AXEngine(writer: writer, readyError: readyError)

while let line = readLine(strippingNewline: true) {
    if let request = RequestParser.parse(line: line) {
        engine.enqueue(request)
    } else {
        writer.send(ErrorResponse(id: 0, error: "bad request"), fallbackId: 0)
    }
}

engine.drain()
