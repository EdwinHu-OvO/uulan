//! macOS: builds the Swift package in ../host (the Mac host and viewer) as a static library and
//! links it, plus the Swift runtime. Windows: builds the FFmpeg D3D11 encoder bridge.

use std::path::PathBuf;
use std::process::Command;

#[path = "build/macos_ffmpeg.rs"]
mod macos_ffmpeg;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build/macos_ffmpeg.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "windows" {
        build_ffmpeg();
        // 16 MiB, whichever linker: MSVC's default is 1 MiB, and the builds tested so far (linked by
        // zig) had 16 MiB.
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rustc-link-arg-bins=/STACK:16777216");
        } else {
            println!("cargo:rustc-link-arg-bins=-Wl,--stack,16777216");
        }
        return;
    }
    if os != "macos" {
        return;
    }
    let pkg = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("../host");
    println!("cargo:rerun-if-changed={}", pkg.join("Package.swift").display());
    println!("cargo:rerun-if-changed={}", pkg.join("Sources").display());

    let ffmpeg = macos_ffmpeg::prepare(&pkg);

    // Optimize capture, region packing and encoding even in a debug Rust build.
    let status = Command::new("swift")
        .args(["build", "-c", "release", "--product", "UulanMac", "--package-path"])
        .arg(&pkg)
        .env("UULAN_FFMPEG_DIR", &ffmpeg)
        // cargo's own variables confuse swift's clang invocations.
        .env_remove("CC")
        .env_remove("CFLAGS")
        .env_remove("SDKROOT")
        .status()
        .expect("running `swift build` (Xcode or the Command Line Tools must be installed)");
    assert!(status.success(), "swift build failed");
    println!("cargo:rustc-link-search=native={}", pkg.join(".build/release").display());
    println!("cargo:rustc-link-lib=static=UulanMac");

    // The Swift runtime: system copies in /usr/lib/swift, toolchain back-deploy libs next to them.
    let info = Command::new("swift").arg("-print-target-info").output().expect("swift -print-target-info");
    let info: serde_json::Value = serde_json::from_slice(&info.stdout).expect("target info JSON");
    if let Some(paths) = info["paths"]["runtimeLibraryPaths"].as_array() {
        for p in paths.iter().filter_map(|p| p.as_str()) {
            println!("cargo:rustc-link-search=native={p}");
        }
    }
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    for f in [
        "AppKit",
        "AVFoundation",
        "CoreMedia",
        "CoreVideo",
        "CoreImage",
        "IOKit",
        "Metal",
        "ScreenCaptureKit",
        "ServiceManagement",
        "SystemConfiguration",
        "VideoToolbox",
    ] {
        println!("cargo:rustc-link-lib=framework={f}");
    }
}

fn build_ffmpeg() {
    use std::fs;
    println!("cargo:rerun-if-env-changed=UULAN_FFMPEG_DIR");
    println!("cargo:rerun-if-changed=src/host/ffmpeg_bridge.c");
    println!("cargo:rerun-if-changed=../host/Sources/CFFmpeg/ffmpeg_config.h");
    println!("cargo:rerun-if-changed=../tools/ffmpeg-NOTICE.txt");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let sdk = std::env::var_os("UULAN_FFMPEG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| prepare_ffmpeg(&out.join("ffmpeg")));
    assert!(sdk.join("include/libavcodec/avcodec.h").is_file(), "invalid UULAN_FFMPEG_DIR: {}", sdk.display());
    cc::Build::new()
        .file("src/host/ffmpeg_bridge.c")
        .include(sdk.join("include"))
        .flag_if_supported("/utf-8")
        .warnings(true)
        .compile("uulan_ffmpeg");
    println!("cargo:rustc-link-search=native={}", sdk.join("lib").display());
    println!("cargo:rustc-link-lib=avcodec");
    println!("cargo:rustc-link-lib=avutil");
    println!("cargo:rustc-link-lib=dxguid");

    // Cargo has used both build/<crate>-<hash>/out and build/<crate>/<hash>/out.
    let build = out.ancestors().find(|path| path.ends_with("build")).expect("Cargo build directory");
    let profile = build.parent().expect("Cargo profile directory");
    for dir in [profile.to_path_buf(), profile.join("deps"), out.clone()] {
        fs::create_dir_all(&dir).unwrap();
        for name in ["avcodec-62.dll", "avutil-60.dll", "swresample-6.dll"] {
            fs::copy(sdk.join("bin").join(name), dir.join(name)).expect("stage FFmpeg runtime");
        }
    }
    fs::copy(sdk.join("LICENSE.txt"), profile.join("FFmpeg-LICENSE.txt")).expect("stage FFmpeg license");
    fs::copy("../tools/ffmpeg-NOTICE.txt", profile.join("FFmpeg-NOTICE.txt")).expect("stage FFmpeg notice");
}

fn prepare_ffmpeg(cache: &std::path::Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    use std::fs;

    // Use the archived month-end LGPL build, which includes headers and MSVC import libraries.
    const VERSION: &str = "ffmpeg-n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1";
    const RELEASE: &str = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45";
    const SHA256: &str = "ee25bbe9f737686b2184ff119cada3f3db3371e73d9a5839c63feaee84537d4e";
    let sdk = cache.join(VERSION);
    let ready = sdk.join(".uulan-sdk-ready");
    if ready.is_file() {
        return sdk;
    }
    fs::create_dir_all(cache).expect("create FFmpeg SDK cache");
    let archive = cache.join(format!("{VERSION}.zip"));
    let verified = || {
        fs::read(&archive).is_ok_and(|zip| {
            let digest = Sha256::digest(zip).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
            digest == SHA256
        })
    };
    if !verified() {
        let status = Command::new("curl.exe")
            .args(["--fail", "--location", "--silent", "--show-error", "--retry", "2", "--output"])
            .arg(&archive)
            .arg(format!("{RELEASE}/{VERSION}.zip"))
            .status()
            .expect("download FFmpeg SDK with Windows curl.exe");
        assert!(status.success(), "FFmpeg SDK download failed");
        assert!(verified(), "FFmpeg SDK SHA-256 mismatch");
    }
    let status = Command::new("tar.exe")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(cache)
        .status()
        .expect("extract FFmpeg SDK with Windows tar.exe");
    assert!(status.success(), "FFmpeg SDK extraction failed");
    fs::write(ready, b"").expect("mark the FFmpeg SDK ready");
    sdk
}
