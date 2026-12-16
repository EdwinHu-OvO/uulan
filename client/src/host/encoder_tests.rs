use super::*;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

/// No desktop capture needed: this also runs over SSH. On UHD 630 the HEVC request must reach
/// the Intel MFT, while H.264 should retain direct QSV. Run again with UULAN_FORCE_MFT=1 to
/// exercise the other selection path. The old policy returned H.264 for both requests.
#[test]
#[ignore = "requires a GPU with HEVC and H.264 hardware encoding"]
fn gpu_requested_codec_produces_matching_bitstream() -> Result<()> {
    let _com = crate::win::ComGuard::init();
    let _mf = crate::win::MfGuard::startup()?;
    unsafe {
        let mut device = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
        let device = device.context("no D3D11 device")?;
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        let adapter = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?;
        eprintln!("GPU {:04X}:{:04X}", adapter.VendorId, adapter.DeviceId);

        // Include the remote machine's actual 400 Mbit/s, 120 fps request. This is a startup /
        // bitstream check, not a throughput benchmark: only a few synthetic frames are sent.
        for (w, h, fps, kbps) in
            [(1280, 720, 60, 20_000), (2560, 1600, 120, 400_000), (3840, 2160, 120, 298_598), (1918, 1078, 60, 40_000)]
        {
            let mut nv12 = vec![128u8; (w * h * 3 / 2) as usize];
            for y in 0..h {
                for x in 0..w {
                    nv12[(y * w + x) as usize] = 16 + ((x / 32 + y / 32) % 2 * 180) as u8;
                }
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: nv12.as_ptr().cast(),
                SysMemPitch: w,
                SysMemSlicePitch: nv12.len() as u32,
            };
            let mut texture = None;
            device.CreateTexture2D(&desc, Some(&init), Some(&mut texture))?;
            let texture = texture.context("no input texture")?;
            for hevc in [true, false] {
                let (tx, rx) = mpsc::channel();
                let enc = Encoder::new(
                    &device,
                    adapter.VendorId,
                    w,
                    h,
                    fps,
                    kbps,
                    hevc,
                    false,
                    false,
                    Arc::new(AtomicU32::new(0)),
                    Arc::new(move |frame| {
                        let _ = tx.send(frame);
                    }),
                    Arc::new(EncStats::default()),
                )?;
                assert_eq!(enc.hevc, hevc, "codec request was overridden: {}", enc.name);
                assert!(!enc.software, "test requires hardware encoding");
                if !hevc && adapter.VendorId == 0x8086 && super::super::qsv::enabled() {
                    assert!(matches!(enc.backend, Backend::Qsv(_)), "H.264 lost direct QSV");
                }
                for n in 0..8 {
                    assert!(enc.wait_ready(Duration::from_secs(5)), "encoder did not request input");
                    enc.submit(&texture, 1_000_000 + n * 1_000_000 / fps as u64)?;
                }
                let mut types = Vec::new();
                let mut decoder = crate::win::Decoder::new(&device, hevc, w, h, fps)?;
                let mut decoded = 0;
                for n in 0..8 {
                    let frame = rx.recv_timeout(Duration::from_secs(5)).context("no encoded frame")?;
                    assert!(!frame.data.is_empty());
                    assert_eq!(frame.id, n);
                    types.extend(nal_types(&frame.data, hevc));
                    if let Some(picture) = decoder.decode(&frame.data, frame.id)? {
                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                        picture.texture.GetDesc(&mut desc);
                        desc.ArraySize = 1;
                        desc.Usage = D3D11_USAGE_STAGING;
                        desc.BindFlags = 0;
                        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                        desc.MiscFlags = 0;
                        let mut readback = None;
                        device.CreateTexture2D(&desc, None, Some(&mut readback))?;
                        let readback = readback.context("no decoder readback texture")?;
                        let ctx = device.GetImmediateContext()?;
                        ctx.CopySubresourceRegion(&readback, 0, 0, 0, 0, &picture.texture, picture.index, None);
                        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                        ctx.Map(&readback, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                        let mut max_error = 0;
                        for y in [8, 40, h - 8] {
                            for x in [8, 40, w - 8] {
                                let expected = 16 + ((x / 32 + y / 32) % 2 * 180) as i32;
                                let actual = *mapped.pData.cast::<u8>().add((y * mapped.RowPitch + x) as usize) as i32;
                                max_error = max_error.max((actual - expected).abs());
                            }
                        }
                        ctx.Unmap(&readback, 0);
                        assert!(max_error <= 8, "decoded luma differs from input: {max_error}");
                        decoded += 1;
                    }
                }
                assert!(decoded > 0, "no decoded picture");
                let (sps, pps, idrs): (u8, u8, &[u8]) = if hevc { (33, 34, &[19, 20]) } else { (7, 8, &[5]) };
                assert!(types.contains(&sps) && types.contains(&pps), "missing parameter sets: {types:?}");
                assert!(types.iter().any(|t| idrs.contains(t)), "missing IDR: {types:?}");
                eprintln!(
                    "PASS {} {w}x{h}@{fps} {kbps} kbps: 8 frames, SPS/PPS/IDR and decoded pixels verified",
                    enc.name
                );
            }
        }
    }
    Ok(())
}

/// A repeatable GPU-only workload: eight moving NV12 checkerboards, without desktop capture,
/// conversion, network or viewer pacing. Run explicitly on the target GPU to separate encoder
/// throughput from the rest of the stream. Each output must retain its input timestamp.
/// UULAN_BENCH_CAPTURE=1 uses a virtual-desktop snapshot plus the production video processor;
/// UULAN_BENCH_CASE selects h264/hevc-2k/4k and UULAN_BENCH_FPS sets an optional pacing limit.
/// Compare UULAN_QSV_COPY=1 with the default path using the same workload and pacing limit.
#[test]
#[ignore = "manual hardware throughput measurement"]
fn gpu_encoder_throughput() -> Result<()> {
    let _com = crate::win::ComGuard::init();
    let _mf = crate::win::MfGuard::startup()?;
    unsafe {
        let bench_case = std::env::var("UULAN_BENCH_CASE").unwrap_or_default();
        let pace_fps: u64 = std::env::var("UULAN_BENCH_FPS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut capture = if env_on("UULAN_BENCH_CAPTURE") {
            let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
            let display = super::super::displays::all()
                .into_iter()
                .find(|d| d.virt)
                .context("requires an active virtual display")?;
            let mut cap = super::super::capture::Capture::new(&display)?;
            cap.snapshot()?;
            Some(cap)
        } else {
            None
        };
        let device = if let Some(cap) = &capture {
            cap.device.clone()
        } else {
            let mut device = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
            device.context("no D3D11 device")?
        };
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        let adapter = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?;
        for (w, h, kbps) in [(2560u32, 1440u32, 132_710), (3840, 2160, 298_598)] {
            if !bench_case.is_empty() && !bench_case.ends_with(if w == 2560 { "2k" } else { "4k" }) {
                continue;
            }
            let mut textures = Vec::new();
            for phase in 0..if capture.is_some() { 0 } else { 8 } {
                let mut nv12 = vec![128u8; (w * h * 3 / 2) as usize];
                for y in 0..h {
                    for x in 0..w {
                        nv12[(y * w + x) as usize] = 32 + (((x + phase * 8) / 32 + y / 32) % 2 * 160) as u8;
                    }
                }
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    ..Default::default()
                };
                let init = D3D11_SUBRESOURCE_DATA {
                    pSysMem: nv12.as_ptr().cast(),
                    SysMemPitch: w,
                    SysMemSlicePitch: nv12.len() as u32,
                };
                let mut texture = None;
                device.CreateTexture2D(&desc, Some(&init), Some(&mut texture))?;
                textures.push(texture.context("no input texture")?);
            }
            for hevc in [false, true] {
                let case = format!("{}-{}k", if hevc { "hevc" } else { "h264" }, if w == 2560 { 2 } else { 4 });
                if !bench_case.is_empty() && case != bench_case {
                    continue;
                }
                let (tx, rx) = mpsc::channel();
                let stats = Arc::new(EncStats::default());
                let out: Output = Arc::new(move |f| {
                    let _ = tx.send((f.id, f.capture_us));
                });
                let enc = Encoder::new(
                    &device,
                    adapter.VendorId,
                    w,
                    h,
                    120,
                    kbps,
                    hevc,
                    false,
                    false,
                    Arc::new(AtomicU32::new(0)),
                    out,
                    stats.clone(),
                )?;
                assert_eq!(enc.hevc, hevc, "codec fallback: {}", enc.name);
                let started = Instant::now();
                let mut sent = 0u32;
                while started.elapsed() < Duration::from_secs(5) {
                    if pace_fps > 0 {
                        std::thread::sleep(
                            (started + Duration::from_micros(sent as u64 * 1_000_000 / pace_fps))
                                .saturating_duration_since(Instant::now()),
                        );
                    }
                    assert!(enc.wait_ready(Duration::from_secs(3)), "encoder stalled");
                    let tex = match &mut capture {
                        Some(cap) => cap.convert(w, h, false)?,
                        None => textures[sent as usize % textures.len()].clone(),
                    };
                    enc.submit(&tex, 1_000_000 + sent as u64 * 8_333)?;
                    sent += 1;
                }
                for id in 0..sent {
                    let frame = rx.recv_timeout(Duration::from_secs(3)).context("missing output")?;
                    assert_eq!(frame, (id, 1_000_000 + id as u64 * 8_333));
                }
                let seconds = started.elapsed().as_secs_f64();
                eprintln!(
                    "BENCH {} {w}x{h} {kbps}kbps: {sent} frames / {seconds:.3}s = {:.1}fps, residence {:.2}ms",
                    enc.name,
                    sent as f64 / seconds,
                    stats.encode_us_sum.load(Relaxed) as f64 / sent as f64 / 1000.
                );
            }
        }
    }
    Ok(())
}
