use std::path::PathBuf;
use std::process::Command;

pub fn prepare(pkg: &std::path::Path) -> PathBuf {
    use std::fs;
    println!("cargo:rerun-if-env-changed=UULAN_FFMPEG_DIR");
    for name in [
        "build-ffmpeg-mac.sh",
        "ffmpeg-videotoolbox.patch",
        "ffmpeg-NOTICE.txt",
    ] {
        println!(
            "cargo:rerun-if-changed={}",
            pkg.join("../tools").join(name).display()
        );
    }
    let output = Command::new("sh")
        .arg(pkg.join("../tools/build-ffmpeg-mac.sh"))
        .stderr(std::process::Stdio::inherit())
        .env_remove("CC")
        .env_remove("CFLAGS")
        .env_remove("SDKROOT")
        .output()
        .expect("build macOS FFmpeg SDK");
    assert!(output.status.success(), "macOS FFmpeg build failed");
    let sdk = PathBuf::from(
        String::from_utf8(output.stdout)
            .expect("FFmpeg SDK path")
            .trim(),
    );
    assert!(
        sdk.join("include/libavcodec/avcodec.h").is_file(),
        "invalid FFmpeg SDK: {}",
        sdk.display()
    );
    println!(
        "cargo:rustc-link-search=native={}",
        sdk.join("lib").display()
    );
    println!("cargo:rustc-link-lib=avcodec");
    println!("cargo:rustc-link-lib=avutil");
    println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path");
    println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/../Frameworks");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let build = out
        .ancestors()
        .find(|path| path.ends_with("build"))
        .expect("Cargo build directory");
    let profile = build.parent().expect("Cargo profile directory");
    for dir in [profile.to_path_buf(), profile.join("deps")] {
        fs::create_dir_all(&dir).unwrap();
        for name in ["libavcodec.62.dylib", "libavutil.60.dylib"] {
            fs::copy(sdk.join("lib").join(name), dir.join(name)).expect("stage FFmpeg runtime");
        }
    }
    fs::copy(
        sdk.join("FFmpeg-LICENSE.txt"),
        profile.join("FFmpeg-LICENSE.txt"),
    )
    .expect("stage FFmpeg license");
    fs::copy(
        pkg.join("../tools/ffmpeg-NOTICE.txt"),
        profile.join("FFmpeg-NOTICE.txt"),
    )
    .expect("stage FFmpeg notice");
    sdk
}
