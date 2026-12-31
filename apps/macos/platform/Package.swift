// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "MobiusNative",
    platforms: [.macOS("27.0")],
    products: [.library(name: "MobiusNative", type: .dynamic, targets: ["MobiusNative"])],
    dependencies: [
        .package(url: "https://github.com/sparkle-project/Sparkle", exact: "2.11.2"),
        .package(url: "https://github.com/migueldeicaza/SwiftTerm", exact: "1.99.7"),
    ],
    targets: [
        .binaryTarget(
            name: "LiveKitWebRTC",
            url:
                "https://github.com/livekit/webrtc-xcframework/releases/download/150.7871.10/LiveKitWebRTC.xcframework.zip",
            checksum: "8a521ec9ce843b143310c92260077717d3ddb4df82c21f3d99da92c455b7dd60"
        ),
        .target(
            name: "MobiusNative",
            dependencies: [
                "LiveKitWebRTC", .product(name: "Sparkle", package: "Sparkle"),
                .product(name: "SwiftTerm", package: "SwiftTerm"),
            ], path: ".",
            exclude: ["tests", "resources", "Info.plist", "Mobius.entitlements"],
            sources: [
                "NativeBridge.swift", "NativeBrowser.swift", "NativeDictation.swift", "RemoteDictation.swift", "DictationFrames.swift",
                "NativePanel.swift", "ChannelRing.swift",
                "NativeTitles.swift", "NativeRecaps.swift", "OnDeviceWriters.swift", "NativeVoice.swift", "NativePaths.swift", "NativeCloud.swift",
                "NativeThumbnails.swift",
                "NativeCloudClient.swift", "NativeCloudHTTP.swift", "NativeUpdates.swift", "NativeTerminal.swift", "NativeStatusItem.swift", "desktop",
            ]),
        .testTarget(name: "MobiusNativeTests", dependencies: ["MobiusNative"], path: "tests"),
    ]
)
