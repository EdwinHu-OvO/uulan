// swift-tools-version:5.9
import PackageDescription

// H2X: standalone zero-GPU Half-height 2x (W x H/2 HEVC Main 4:4:4) encoder/decoder module
// (ARM64 NEON packing + Apple Silicon HEVC_Main444_AutoLevel hardware VideoToolbox pipeline).
// UulanAppleCore: cross-Apple (macOS + iOS/iPadOS) viewer protocol, video/audio pipeline,
// scancode/UI models and reconnect coordinator.
// UulanMac: the Mac host and viewer, as a static library for the Rust `uulan` app
// (client/, which links it from build.rs).
let package = Package(
    name: "UulanHost",
    platforms: [.macOS(.v14), .iOS(.v16)],
    products: [
        .library(name: "H2X", targets: ["H2X"]),
        .library(name: "UulanAppleCore", targets: ["UulanAppleCore"]),
        .library(name: "UulanMac", type: .static, targets: ["UulanMac"]),
    ],
    targets: [
        // Pure C + ARM64 NEON packing/unpacking kernels and CLPC workgroup interval helper.
        .target(
            name: "CH2X",
            path: "Sources/CH2X",
            linkerSettings: [
                .linkedFramework("AudioToolbox", .when(platforms: [.macOS])),
            ]
        ),
        // Standalone H2X (Half-height 2x) encoder & decoder module.
        .target(
            name: "H2X",
            dependencies: ["CH2X"],
            path: "Sources/H2X",
            linkerSettings: [
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("VideoToolbox"),
                .linkedFramework("AudioToolbox", .when(platforms: [.macOS])),
            ]
        ),
        // The C interface of the Rust functions Swift calls (crates/mobile-ffi, client/src/mac).
        .target(name: "CUulan", path: "Sources/CUulan"),
        // CoreGraphics' private virtual display, for a Mac host with no display (VirtualScreen.swift).
        .target(
            name: "CVirtualDisplay",
            path: "Sources/CVirtualDisplay",
            linkerSettings: [.linkedFramework("CoreGraphics"), .linkedFramework("Foundation")]
        ),
        .target(
            name: "UulanAppleCore",
            dependencies: [
                "H2X",
                .target(name: "CUulan", condition: .when(platforms: [.macOS])),
            ],
            path: "Sources/UulanAppleCore",
            linkerSettings: [
                .linkedFramework("AVFoundation"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("VideoToolbox"),
            ]
        ),
        .target(
            name: "UulanMac",
            dependencies: ["CUulan", "CVirtualDisplay", "H2X", "UulanAppleCore"],
            path: "Sources/UulanMac",
            linkerSettings: [
                .linkedFramework("AudioToolbox"),
                .linkedFramework("ScreenCaptureKit"),
                .linkedFramework("VideoToolbox"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("AppKit"),
                .linkedFramework("IOKit"),
                .linkedFramework("SystemConfiguration"),
            ]
        ),
        .executableTarget(
            name: "H2XVerify",
            dependencies: ["H2X"],
            path: "Sources/H2XVerify"
        ),
    ]
)
