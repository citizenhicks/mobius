// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "MobiusNative",
    platforms: [.macOS(.v26)],
    products: [.library(name: "MobiusNative", type: .dynamic, targets: ["MobiusNative"])],
    dependencies: [
        .package(url: "https://github.com/sparkle-project/Sparkle", exact: "2.10.1"),
        .package(url: "https://github.com/migueldeicaza/SwiftTerm", exact: "1.99.4"),
    ],
    targets: [
        .binaryTarget(
            name: "LiveKitWebRTC",
            url:
                "https://github.com/livekit/webrtc-xcframework/releases/download/150.7871.09/LiveKitWebRTC.xcframework.zip",
            checksum: "4ce3ba4041b94128c8e8bf7b2bc0ad9371af61dc65588b8023f4562db5c3c653"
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
                "NativePanel.swift",
                "NativeTitles.swift", "NativeRecaps.swift", "OnDeviceWriters.swift", "NativeVoice.swift", "NativePaths.swift", "NativeCloud.swift",
                "NativeThumbnails.swift",
                "NativeCloudClient.swift", "NativeUpdates.swift", "NativeTerminal.swift", "NativeStatusItem.swift", "desktop",
            ]),
        .testTarget(name: "MobiusNativeTests", dependencies: ["MobiusNative"], path: "tests"),
    ]
)
