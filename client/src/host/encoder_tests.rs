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
        for (w, h, fps, kbps) in [(1280, 720, 60, 20_000), (2560, 1600, 120, 400_000)] {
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
                    Arc::new(move |frame| { let _ = tx.send(frame); }),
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
                for n in 0..8 {
                    let frame = rx.recv_timeout(Duration::from_secs(5)).context("no encoded frame")?;
                    assert!(!frame.data.is_empty());
                    assert_eq!(frame.id, n);
                    types.extend(nal_types(&frame.data, hevc));
                }
                let (sps, pps, idrs): (u8, u8, &[u8]) = if hevc { (33, 34, &[19, 20]) } else { (7, 8, &[5]) };
                assert!(types.contains(&sps) && types.contains(&pps), "missing parameter sets: {types:?}");
                assert!(types.iter().any(|t| idrs.contains(t)), "missing IDR: {types:?}");
                eprintln!("PASS {} {w}x{h}@{fps} {kbps} kbps: 8 frames, SPS/PPS/IDR verified", enc.name);
            }
        }
    }
    Ok(())
}
