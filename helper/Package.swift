// swift-tools-version:6.2
import PackageDescription

let package = Package(
    name: "updraft-helper",
    platforms: [.macOS(.v26)],
    targets: [
        .executableTarget(name: "seadive-speech", path: "Sources/seadive-speech"),
        .executableTarget(name: "updraft-screen", path: "Sources/updraft-screen"),
        .executableTarget(name: "updraft-ax", path: "Sources/updraft-ax"),
        .executableTarget(name: "updraft-router", path: "Sources/updraft-router"),
    ]
)
