//! Hardware benchmark. Run only this ignored test in an optimized test build.
//! Synthetic source generation and upload finish before each measured frame.
//! Readback, rectangle matching, serialization, NV12 conversion and real encoder output use
//! the production implementations. Transport admission assumes an empty 750 Mbps queue.

use super::super::encoder::{EncStats, Encoded, Encoder, Output};
use super::*;
use anyhow::{bail, ensure};
use serde::Serialize;
use std::sync::atomic::AtomicU32;
use std::sync::{mpsc, Arc};
use uulan_core::desktop::{analyze, FRAME_BUDGET, MATCH_BUDGET};

const FPS: u32 = 144;
const KBPS: u32 = 100_000;

#[derive(Serialize)]
struct Sample {
    path: &'static str,
    preprocess_us: f64,
    encode_us: Option<f64>,
    total_us: f64,
    delivery_us: u64,
    bytes: usize,
    moves: usize,
    patches: usize,
    readback_failed: bool,
}

#[derive(Serialize)]
struct Case {
    backend: String,
    encoder: String,
    width: u32,
    height: u32,
    repeat: usize,
    scene: &'static str,
    encoder_open_us: f64,
    first_output_us: f64,
    elapsed_us: f64,
    samples: Vec<Sample>,
}

#[derive(Serialize)]
struct Report {
    adapter: String,
    fps: u32,
    kbps: u32,
    frame_budget_us: f64,
    source: &'static str,
    paced: bool,
    cases: Vec<Case>,
}

fn us(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000_000.0
}

fn delivery_us(bytes: usize) -> u64 {
    let wire_bytes = bytes as u64 + bytes.div_ceil(crate::proto::MAX_PAYLOAD) as u64 * 52;
    wire_bytes * 8 / uulan_host_core::udp::DEFAULT_PACE_MBPS
}

fn percentile(values: impl Iterator<Item = f64>, fraction: f64) -> f64 {
    let mut values: Vec<_> = values.collect();
    values.sort_by(f64::total_cmp);
    values[((values.len() as f64 * fraction).ceil() as usize).saturating_sub(1)]
}

/// This source uses the selected display adapter but does not acquire the live desktop.
fn synthetic_capture(width: u32, height: u32) -> Result<Capture> {
    let list = displays::all();
    let display = displays::choose(&list, 0).context("benchmark display adapter")?;
    unsafe {
        let (adapter, output) = displays::open(&display).context("benchmark DXGI output")?;
        let desc = adapter.GetDesc1()?;
        let (device, ctx) = create_device(&adapter, true)?;
        let video = Some((
            device.cast::<ID3D11VideoDevice>()?,
            ctx.cast::<ID3D11VideoContext>()?,
        ));
        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let mut texture = None;
        device.CreateTexture2D(&texture_desc, None, Some(&mut texture))?;
        Ok(Capture {
            device,
            ctx,
            video,
            software: false,
            output,
            dup: None,
            retry_at: None,
            rotation: DXGI_MODE_ROTATION_IDENTITY,
            src: Some((texture.context("benchmark BGRA surface")?, width, height)),
            src_format: DXGI_FORMAT_B8G8R8A8_UNORM,
            origin: (0, 0),
            cursor_in_video: false,
            pointer: Pointer::default(),
            staging: None,
            nv12: Vec::new(),
            src_rotated: true,
            vp: None,
            desktop_vp: None,
            motion_hints: Vec::new(),
            vendor: desc.VendorId,
            adapter: String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .into(),
            native: (width, height),
            qpc_freq: 1,
            lost_logged: false,
            secure_desktop: false,
            gdi_name: String::new(),
            updates: 0,
            tonemap: None,
            setup: "benchmark synthetic source".into(),
        })
    }
}

fn upload(capture: &Capture, pixels: &[u8], query: &ID3D11Query) -> Result<()> {
    unsafe {
        capture.ctx.UpdateSubresource(
            &capture.src.as_ref().unwrap().0,
            0,
            None,
            pixels.as_ptr().cast(),
            capture.native.0 * 4,
            0,
        );
        capture.ctx.End(query);
        capture.ctx.Flush();
        let started = Instant::now();
        let mut done = windows::Win32::Foundation::BOOL(0);
        while !done.as_bool() {
            capture.ctx.GetData(
                query,
                Some((&mut done as *mut windows::Win32::Foundation::BOOL).cast()),
                4,
                0,
            )?;
            ensure!(
                started.elapsed() < Duration::from_secs(2),
                "source upload timed out"
            );
            std::thread::yield_now();
        }
    }
    Ok(())
}

fn background(width: usize, height: usize) -> Vec<u8> {
    let mut pixels = vec![0; width * height * 4];
    for y in 0..height {
        for x in 0..width {
            let p = &mut pixels[(y * width + x) * 4..][..4];
            let window = (x / 360 + y / 240) % 3;
            let text = y % 24 < 12 && x % 9 < 5 && ((x / 9) * 13 + y / 24) % 7 < 4;
            p.copy_from_slice(&[
                (32 + (x / 4 + y / 3) % 160) as u8,
                (40 + window * 40 + y % 40) as u8,
                if text { 220 } else { (50 + x % 80) as u8 },
                255,
            ]);
        }
    }
    pixels
}

fn frame(
    base: &[u8],
    width: usize,
    height: usize,
    scene: &str,
    index: usize,
) -> (Vec<u8>, Vec<(i32, i32)>) {
    let mut pixels = base.to_vec();
    match scene {
        "static" => {}
        "dirty" => {
            let left = 64 + index * 7 % (width - 256);
            for y in 64..128 {
                for x in left..left + 128 {
                    pixels[(y * width + x) * 4..][..4].copy_from_slice(&[
                        220,
                        160,
                        index as u8,
                        255,
                    ]);
                }
            }
        }
        "scroll" => {
            let offset = (index + 1) * 8 % height;
            let split = offset * width * 4;
            let tail = base.len() - split;
            pixels[..tail].copy_from_slice(&base[split..]);
            pixels[tail..].copy_from_slice(&base[..split]);
            return (pixels, vec![(0, 8)]);
        }
        "motion" => {
            for p in pixels.chunks_exact_mut(4) {
                p[0] = p[0].wrapping_add((index * 17 + 13) as u8);
                p[1] = p[1].wrapping_add((index * 11 + 7) as u8);
                p[2] = p[2].wrapping_add((index * 7 + 3) as u8);
            }
        }
        _ => unreachable!(),
    }
    (pixels, Vec::new())
}

fn make_encoder(capture: &Capture, backend: &str, output: Output) -> Result<Encoder> {
    // The test runs alone in its process, with --test-threads=1.
    std::env::set_var("UULAN_FORCE_MFT", if backend == "mft" { "1" } else { "0" });
    std::env::remove_var("UULAN_NVENC");
    std::env::remove_var("UULAN_SOFTWARE_ENCODE");
    let encoder = Encoder::new(
        &capture.device,
        capture.vendor,
        "output",
        capture.native.0,
        capture.native.1,
        FPS,
        KBPS,
        true,
        false,
        false,
        Arc::new(AtomicU32::new(1)),
        output,
        Arc::new(EncStats::default()),
    )?;
    ensure!(
        encoder.hevc && !encoder.software && !encoder.chroma_444,
        "benchmark needs hardware HEVC 4:2:0"
    );
    ensure!(
        encoder.name.starts_with("FFmpeg") == (backend == "ffmpeg"),
        "unexpected backend {}",
        encoder.name
    );
    Ok(encoder)
}

fn encode(
    capture: &mut Capture,
    encoder: &Encoder,
    receiver: &mpsc::Receiver<(Encoded, Instant)>,
    timestamp: u64,
) -> Result<(Encoded, Instant, Instant)> {
    ensure!(
        encoder.wait_ready(Duration::from_secs(2)),
        "encoder never became ready"
    );
    let texture = capture.convert(capture.native.0, capture.native.1, false)?;
    let submitted = Instant::now();
    encoder.submit(&texture, timestamp)?;
    let (packet, finished) = receiver
        .recv_timeout(Duration::from_secs(2))
        .context("single-frame output timed out (rectangle reference cannot be committed)")?;
    ensure!(
        packet.capture_us == timestamp,
        "encoder changed the frame timestamp"
    );
    Ok((packet, submitted, finished))
}

fn run(
    capture: &mut Capture,
    backend: &str,
    repeat: usize,
    count: usize,
    paced: bool,
) -> Result<Vec<Case>> {
    let (sender, receiver) = mpsc::channel();
    let output: Output = Arc::new(move |packet| {
        let _ = sender.send((packet, Instant::now()));
    });
    let opened = Instant::now();
    let encoder = make_encoder(capture, backend, output)?;
    let encoder_open_us = us(opened.elapsed());
    let (width, height) = capture.native;
    let base = background(width as usize, height as usize);
    let mut query = None;
    unsafe {
        capture.device.CreateQuery(
            &D3D11_QUERY_DESC {
                Query: D3D11_QUERY_EVENT,
                MiscFlags: 0,
            },
            Some(&mut query),
        )?;
    }
    let query = query.context("GPU source fence")?;
    let mut timestamp = 1_000_000u64;
    let mut first_output_us = 0.0;
    for index in 0..24 {
        let (pixels, _) = frame(&base, width as usize, height as usize, "motion", index);
        upload(capture, &pixels, &query)?;
        let started = Instant::now();
        let (_, _, finished) = encode(capture, &encoder, &receiver, timestamp)?;
        if index == 0 {
            first_output_us = us(finished.duration_since(started));
        }
        timestamp += 6944;
    }
    let mut cases = Vec::new();
    for scene in ["static", "dirty", "scroll", "motion", "mixed"] {
        upload(capture, &base, &query)?;
        encode(capture, &encoder, &receiver, timestamp)?;
        timestamp += 6944;
        // Prime the reusable readback surface outside measurement.
        let mut previous =
            capture.desktop_pixels(width, height, Instant::now() + Duration::from_secs(1))?;
        let mut samples = Vec::new();
        let case_started = Instant::now();
        let mut next_due = case_started;
        for index in 0..count {
            let action = if scene == "mixed" {
                ["dirty", "scroll", "motion"][(index % 60) / 20]
            } else {
                scene
            };
            let (pixels, hints) = frame(&base, width as usize, height as usize, action, index);
            upload(capture, &pixels, &query)?;
            if paced {
                if let Some(wait) = next_due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait.saturating_sub(Duration::from_micros(200)));
                    while Instant::now() < next_due {
                        std::hint::spin_loop();
                    }
                }
            }
            ensure!(
                encoder.wait_ready(Duration::from_secs(2)),
                "encoder never became ready"
            );
            let started = Instant::now();
            let current = capture.desktop_pixels(width, height, started + FRAME_BUDGET)?;
            let mut sample = Sample {
                path: "video",
                preprocess_us: 0.0,
                encode_us: None,
                total_us: 0.0,
                delivery_us: 0,
                bytes: 0,
                moves: 0,
                patches: 0,
                readback_failed: current.is_none(),
            };
            if let (Some(previous), Some(current)) = (&previous, &current) {
                if let Some(plan) = analyze(
                    previous,
                    current,
                    width as u16,
                    height as u16,
                    &hints,
                    (started + FRAME_BUDGET).min(Instant::now() + MATCH_BUDGET),
                ) {
                    if plan.unchanged() {
                        sample.path = "skip";
                    } else {
                        let data = plan.encode(index as u32, width as u16, height as u16, current);
                        let delivery = delivery_us(data.len());
                        if started.elapsed() + Duration::from_micros(delivery) < FRAME_BUDGET {
                            sample.path = "delta";
                            sample.bytes = data.len();
                            sample.delivery_us = delivery;
                            sample.moves = plan.moves.len();
                            sample.patches = plan.dirty.len();
                        }
                    }
                }
            }
            if sample.path == "video" {
                let (packet, submitted, finished) =
                    encode(capture, &encoder, &receiver, timestamp)?;
                sample.preprocess_us = us(submitted.duration_since(started));
                sample.encode_us = Some(us(finished.duration_since(submitted)));
                sample.total_us = us(finished.duration_since(started));
                sample.bytes = packet.data.len();
                sample.delivery_us = delivery_us(sample.bytes);
            } else {
                sample.preprocess_us = us(started.elapsed());
                sample.total_us = sample.preprocess_us;
            }
            timestamp += 6944;
            if sample.path != "skip" {
                previous = current;
            }
            samples.push(sample);
            // Once a frame runs late, continue from the current time without a catch-up burst.
            next_due = (next_due + FRAME_BUDGET).max(Instant::now());
        }
        let case = Case {
            backend: backend.into(),
            encoder: encoder.name.clone(),
            width,
            height,
            repeat,
            scene,
            encoder_open_us,
            first_output_us,
            elapsed_us: us(case_started.elapsed()),
            samples,
        };
        let video = case.samples.iter().filter(|s| s.path == "video").count();
        let delta = case.samples.iter().filter(|s| s.path == "delta").count();
        println!("BENCH {backend} {width}x{height} r{repeat} {scene} video={video}/{count} delta={delta} p50={:.3}ms p95={:.3}ms",
            percentile(case.samples.iter().map(|s| s.total_us), 0.50) / 1000.0,
            percentile(case.samples.iter().map(|s| s.total_us), 0.95) / 1000.0);
        cases.push(case);
    }
    Ok(cases)
}

#[test]
#[ignore = "requires real D3D11 HEVC hardware and the FFmpeg SDK, run this test alone in release mode"]
fn compare_encoders() -> Result<()> {
    let _com = crate::win::ComGuard::init();
    let _mf = crate::win::MfGuard::startup()?;
    unsafe {
        windows::Win32::Media::timeBeginPeriod(1);
    }
    let count = std::env::var("UULAN_BENCH_FRAMES")
        .unwrap_or_else(|_| "144".into())
        .parse::<usize>()?;
    let repeats = std::env::var("UULAN_BENCH_REPEATS")
        .unwrap_or_else(|_| "3".into())
        .parse::<usize>()?;
    ensure!(
        count > 0 && repeats > 0,
        "frame and repeat counts must be positive"
    );
    let sizes = std::env::var("UULAN_BENCH_SIZES")
        .unwrap_or_else(|_| "1920x1080,2560x1440,3840x2160".into());
    let paced = std::env::var("UULAN_BENCH_PACED").unwrap_or_else(|_| "1".into()) != "0";
    let mut report = Report {
        adapter: String::new(), fps: FPS, kbps: KBPS, frame_budget_us: us(FRAME_BUDGET),
        source: "synthetic BGRA on the display GPU, source upload synchronized outside timing, empty 750 Mbps transport queue",
        paced, cases: Vec::new(),
    };
    for size in sizes.split(',') {
        let (width, height) = size.split_once('x').context("expected WIDTHxHEIGHT")?;
        let mut capture = synthetic_capture(width.parse()?, height.parse()?)?;
        report.adapter = capture.adapter.clone();
        println!(
            "BENCH GPU {} HEVC NV12 {size}@{FPS} {KBPS}kbps",
            capture.adapter
        );
        for repeat in 0..repeats {
            let order = if repeat % 2 == 0 {
                ["mft", "ffmpeg"]
            } else {
                ["ffmpeg", "mft"]
            };
            for backend in order {
                match run(&mut capture, backend, repeat, count, paced) {
                    Ok(cases) => report.cases.extend(cases),
                    Err(error) => bail!("{backend} {size} failed: {error:#}"),
                }
            }
        }
    }
    let path = std::env::var("UULAN_BENCH_OUTPUT")
        .unwrap_or_else(|_| "../target/encoder-comparison.json".into());
    std::fs::write(&path, serde_json::to_vec_pretty(&report)?)?;
    unsafe {
        windows::Win32::Media::timeEndPeriod(1);
    }
    println!("BENCH report {path}");
    Ok(())
}
