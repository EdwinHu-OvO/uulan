// swift-tools-version:5.9
import PackageDescription
import Foundation

let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent()
#if arch(arm64)
let ffmpegArch = "arm64"
#else
let ffmpegArch = "x86_64"
#endif
let ffmpeg = ProcessInfo.processInfo.environment["UULAN_FFMPEG_DIR"]
    ?? root.appendingPathComponent("local/ffmpeg-macos/\(ffmpegArch)-945159fc5b/sdk").path

// UulanAppleCore: cross-Apple (macOS + iOS/iPadOS) viewer protocol, video/audio pipeline,
// scancode/UI models and reconnect coordinator.
// UulanMac: the Mac host and viewer, as a static library for the Rust `uulan` app
// (client/, which links it from build.rs).
let package = Package(
    name: "UulanHost",
    platforms: [.macOS(.v14), .iOS(.v16)],
    products: [
        .library(name: "UulanAppleCore", targets: ["UulanAppleCore"]),
        .library(name: "UulanMac", type: .static, targets: ["UulanMac"]),
    ],
    targets: [
        // The C interface of the Rust functions Swift calls (crates/mobile-ffi, client/src/mac).
        .target(name: "CUulan", path: "Sources/CUulan"),
        .target(
            name: "CFFmpeg",
            path: "Sources/CFFmpeg",
            cSettings: [.unsafeFlags(["-I\(ffmpeg)/include"])],
            linkerSettings: [
                .unsafeFlags(["-L\(ffmpeg)/lib"]),
                .linkedLibrary("avcodec"), .linkedLibrary("avutil"),
            ]
        ),
        // CoreGraphics' private virtual display, for a Mac host with no display (VirtualScreen.swift).
        .target(
            name: "CVirtualDisplay",
            path: "Sources/CVirtualDisplay",
            linkerSettings: [.linkedFramework("CoreGraphics"), .linkedFramework("Foundation")]
        ),
        .target(
            name: "UulanAppleCore",
            dependencies: [
                .target(name: "CUulan", condition: .when(platforms: [.macOS])),
            ],
            path: "Sources/UulanAppleCore",
            linkerSettings: [
                .linkedFramework("AVFoundation"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("CoreImage"),
                .linkedFramework("VideoToolbox"),
            ]
        ),
        .target(
            name: "UulanMac",
            dependencies: ["CUulan", "CVirtualDisplay", "UulanAppleCore", "CFFmpeg"],
            path: "Sources/UulanMac",
            linkerSettings: [
                .linkedFramework("ScreenCaptureKit"),
                .linkedFramework("VideoToolbox"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("AppKit"),
                .linkedFramework("IOKit"),
                .linkedFramework("SystemConfiguration"),
            ]
        ),
    ]
)
