//! GPU composition surface independent of the video decoder's reference pictures.
use super::decoder::{Backend, Decoded, Decoder, Keep};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use uulan_core::desktop::Update;
use uulan_core::regions::{self, Route};
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

struct Surface {
    size: (u32, u32),
    front: ID3D11Texture2D,
    back: ID3D11Texture2D,
}

struct Processor {
    input_size: (u32, u32),
    format: DXGI_FORMAT,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    inputs: HashMap<(usize, u32), ID3D11VideoProcessorInputView>,
    outputs: HashMap<usize, ID3D11VideoProcessorOutputView>,
}

pub struct Desktop {
    conversion_only: bool,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    surface: Option<Surface>,
    processor: Option<Processor>,
    id: Option<u32>,
}

impl Desktop {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        unsafe {
            Ok(Self {
                conversion_only: false,
                device: device.clone(),
                ctx: device.GetImmediateContext()?,
                vdev: device.cast()?,
                vctx: device.GetImmediateContext()?.cast()?,
                surface: None,
                processor: None,
                id: None,
            })
        }
    }

    pub fn invalidate(&mut self) {
        self.id = None;
        if let Some(processor) = &mut self.processor {
            processor.inputs.clear();
        }
    }

    fn picture(&self) -> Decoded {
        Decoded {
            texture: self.surface.as_ref().unwrap().front.clone(),
            index: 0,
            sample_time: None,
            _keep: Keep::Surface,
        }
    }

    fn ensure_surface(&mut self, size: (u32, u32)) -> Result<()> {
        if self.surface.as_ref().is_some_and(|s| s.size == size) {
            return Ok(());
        }
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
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
            let (mut front, mut back) = (None, None);
            self.device
                .CreateTexture2D(&desc, None, Some(&mut front))
                .context("desktop front texture")?;
            if self.conversion_only {
                back = front.clone();
            } else {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut back))
                    .context("desktop back texture")?;
            }
            self.surface = Some(Surface {
                size,
                front: front.unwrap(),
                back: back.unwrap(),
            });
            self.processor = None;
            self.id = None;
        }
        Ok(())
    }

    fn ensure_processor(&mut self, input_size: (u32, u32), format: DXGI_FORMAT) -> Result<()> {
        if self
            .processor
            .as_ref()
            .is_some_and(|p| p.input_size == input_size && p.format == format)
        {
            return Ok(());
        }
        let size = self.surface.as_ref().unwrap().size;
        unsafe {
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 144,
                    Denominator: 1,
                },
                InputWidth: input_size.0,
                InputHeight: input_size.1,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 144,
                    Denominator: 1,
                },
                OutputWidth: size.0,
                OutputHeight: size.1,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let en = self
                .vdev
                .CreateVideoProcessorEnumerator(&desc)
                .context("desktop video enumerator")?;
            let vp = self
                .vdev
                .CreateVideoProcessor(&en, 0)
                .context("desktop video processor")?;
            let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut outputs = HashMap::new();
            let surface = self.surface.as_ref().unwrap();
            for texture in [&surface.front, &surface.back] {
                if outputs.contains_key(&(texture.as_raw() as usize)) {
                    continue;
                }
                let mut output = None;
                self.vdev
                    .CreateVideoProcessorOutputView(texture, &en, &ovd, Some(&mut output))
                    .context("desktop video output view")?;
                outputs.insert(texture.as_raw() as usize, output.unwrap());
            }
            self.vctx.VideoProcessorSetStreamFrameFormat(
                &vp,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.vctx
                .VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            let rect = RECT {
                left: 0,
                top: 0,
                right: size.0 as i32,
                bottom: size.1 as i32,
            };
            self.vctx
                .VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&rect));
            self.vctx
                .VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&rect));
            if let Ok(v1) = self.vctx.cast::<ID3D11VideoContext1>() {
                v1.VideoProcessorSetStreamColorSpace1(
                    &vp,
                    0,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
                v1.VideoProcessorSetOutputColorSpace1(&vp, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            } else {
                self.vctx.VideoProcessorSetStreamColorSpace(
                    &vp,
                    0,
                    &D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                        _bitfield: (1 << 2) | (1 << 4),
                    },
                );
                self.vctx.VideoProcessorSetOutputColorSpace(
                    &vp,
                    &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 },
                );
            }
            self.processor = Some(Processor {
                input_size,
                format,
                enumerator: en,
                processor: vp,
                inputs: HashMap::new(),
                outputs,
            });
        }
        Ok(())
    }

    pub fn video(&mut self, decoded: &Decoded, size: (u32, u32), id: u32) -> Result<Decoded> {
        self.ensure_surface(size)?;
        unsafe {
            let mut td = D3D11_TEXTURE2D_DESC::default();
            decoded.texture.GetDesc(&mut td);
            if td.Width < size.0 || td.Height < size.1 {
                bail!("decoded surface is too small");
            }
            self.ensure_processor((td.Width, td.Height), td.Format)?;
            let processor = self.processor.as_mut().unwrap();
            let key = (decoded.texture.as_raw() as usize, decoded.index);
            if !processor.inputs.contains_key(&key) {
                if processor.inputs.len() >= 64 {
                    processor.inputs.clear();
                }
                let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: decoded.index,
                        },
                    },
                    ..Default::default()
                };
                let mut input = None;
                self.vdev
                    .CreateVideoProcessorInputView(
                        &decoded.texture,
                        &processor.enumerator,
                        &desc,
                        Some(&mut input),
                    )
                    .context("desktop video input view")?;
                processor.inputs.insert(key, input.unwrap());
            }
            let output =
                &processor.outputs[&(self.surface.as_ref().unwrap().front.as_raw() as usize)];
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(processor.inputs[&key].clone())),
                ..Default::default()
            };
            let result = self.vctx.VideoProcessorBlt(
                &processor.processor,
                output,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result.context("desktop video composition")?;
        }
        self.id = Some(id);
        Ok(self.picture())
    }

    pub fn update(&mut self, update: &Update<'_>, id: u32) -> Result<Decoded> {
        debug_assert!(!self.conversion_only);
        let size = (update.width as u32, update.height as u32);
        if self.id != Some(update.base) || !self.surface.as_ref().is_some_and(|s| s.size == size) {
            bail!("desktop update reference is unavailable");
        }
        let s = self.surface.as_mut().unwrap();
        unsafe {
            self.ctx.CopyResource(&s.back, &s.front);
            for m in &update.moves {
                let r = D3D11_BOX {
                    left: m.src_x as u32,
                    top: m.src_y as u32,
                    front: 0,
                    right: m.src_x as u32 + m.dst.w as u32,
                    bottom: m.src_y as u32 + m.dst.h as u32,
                    back: 1,
                };
                self.ctx.CopySubresourceRegion(
                    &s.back,
                    0,
                    m.dst.x as u32,
                    m.dst.y as u32,
                    0,
                    &s.front,
                    0,
                    Some(&r),
                );
            }
            for p in &update.patches {
                let r = p.rect;
                let region = D3D11_BOX {
                    left: r.x as u32,
                    top: r.y as u32,
                    front: 0,
                    right: r.x as u32 + r.w as u32,
                    bottom: r.y as u32 + r.h as u32,
                    back: 1,
                };
                self.ctx.UpdateSubresource(
                    &s.back,
                    0,
                    Some(&region),
                    p.bgra.as_ptr().cast(),
                    r.w as u32 * 4,
                    0,
                );
            }
            std::mem::swap(&mut s.front, &mut s.back);
        }
        self.id = Some(id);
        Ok(self.picture())
    }
}

// Both peers retain the three most recently submitted atlas dimensions.
// Independent HEVC reference pictures must never cross a tier switch.
struct AtlasTrack {
    size: (u32, u32),
    decoder: Decoder,
    convert: Desktop,
    ready: bool,
}

pub struct Regions {
    tracks: Vec<AtlasTrack>,
    fps: u32,
    large: Desktop,
    inline: Desktop,
    upload: Option<ID3D11Texture2D>,
    size: (u32, u32),
}

impl Regions {
    pub fn new(device: &ID3D11Device, size: (u32, u32), fps: u32) -> Result<Self> {
        let mut large = Desktop::new(device)?;
        let mut inline = Desktop::new(device)?;
        inline.conversion_only = true;
        large.conversion_only = true;
        Ok(Self {
            tracks: Vec::new(),
            fps,
            large,
            inline,
            upload: None,
            size,
        })
    }

    pub fn invalidate(&mut self) {
        for track in &mut self.tracks {
            track.decoder.flush();
            track.convert.invalidate();
            track.ready = false;
        }
        self.large.invalidate();
    }

    fn atlas(&mut self, size: (u32, u32), intra: bool) -> Result<&mut AtlasTrack> {
        if let Some(i) = self.tracks.iter().position(|t| t.size == size) {
            if !intra && !self.tracks[i].ready {
                bail!("missing atlas keyframe");
            }
            self.tracks[i..].rotate_left(1);
        } else {
            if !intra {
                bail!("missing first keyframe for atlas size");
            }
            if self.tracks.len() >= 3 {
                self.tracks.remove(0);
            }
            let device = &self.large.device;
            let decoder = Decoder::open(device, true, size.0, size.1, self.fps, Backend::D3d11va)?;
            let mut convert = Desktop::new(device)?;
            convert.conversion_only = true;
            self.tracks.push(AtlasTrack {
                size,
                decoder,
                convert,
                ready: false,
            });
        }
        Ok(self.tracks.last_mut().unwrap())
    }

    fn upload_inline(&mut self, data: &[u8], id: u32) -> Result<Decoded> {
        let (w, h) = (self.size.0 as u16, self.size.1 as u16);
        let row = regions::unpack_inline(data, w, h).context("invalid inline NV12 block")?;
        let stride = regions::atlas_size(w, h).0 as u32;
        unsafe {
            if self.upload.is_none() {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: stride,
                    Height: 32,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    ..Default::default()
                };
                self.inline
                    .device
                    .CreateTexture2D(&desc, None, Some(&mut self.upload))
                    .context("inline NV12 input")?;
            }
            let texture = self.upload.as_ref().unwrap();
            self.inline
                .ctx
                .UpdateSubresource(texture, 0, None, row.as_ptr().cast(), stride, 0);
            let d = Decoded {
                texture: texture.clone(),
                index: 0,
                sample_time: None,
                _keep: Keep::Surface,
            };
            self.inline.video(&d, (stride, 32), id)
        }
    }

    pub fn apply(
        &mut self,
        canvas: &mut Desktop,
        full: &mut Decoder,
        bytes: &[u8],
        id: u32,
    ) -> Result<Decoded> {
        let update =
            regions::Update::decode(bytes, self.size, id).context("invalid HEVC region update")?;
        if canvas.id != Some(update.base)
            || canvas.surface.as_ref().map(|s| s.size) != Some(self.size)
        {
            bail!("HEVC region reference is unavailable");
        }
        let patch = match update.plan.route {
            Route::Moves => None,
            Route::Inline => Some(self.upload_inline(update.data, id)?),
            Route::Atlas => {
                let (w, h) = update
                    .plan
                    .dimensions(self.size.0 as u16, self.size.1 as u16)
                    .context("invalid atlas size")?;
                let track = self.atlas((w as u32, h as u32), update.intra)?;
                let d = track
                    .decoder
                    .decode(update.data, id)?
                    .context("missing HEVC atlas picture")?;
                let converted = track.convert.video(&d, track.size, id)?;
                track.ready = true;
                Some(converted)
            }
            Route::Masked => {
                let d = full
                    .decode(update.data, id)?
                    .context("missing masked HEVC picture")?;
                Some(self.large.video(&d, self.size, id)?)
            }
            _ => bail!("invalid HEVC region route"),
        };
        canvas.compose_regions(&update.plan, patch.as_ref(), id)
    }
}

impl Desktop {
    fn compose_regions(
        &mut self,
        plan: &regions::Plan,
        patch: Option<&Decoded>,
        id: u32,
    ) -> Result<Decoded> {
        let s = self.surface.as_mut().context("missing region canvas")?;
        if self.conversion_only || patch.is_none() != plan.copies.is_empty() {
            bail!("invalid HEVC region sources");
        }
        // Only moves require a snapshot. When applying new pixels alone we can
        // update the visible surface in place, ordered after the last present.
        unsafe {
            if !plan.moves.is_empty() {
                self.ctx.CopyResource(&s.back, &s.front);
            }
            let target = if plan.moves.is_empty() {
                &s.front
            } else {
                &s.back
            };
            for (runs, source) in [
                (&plan.moves, Some(&s.front)),
                (&plan.copies, patch.map(|d| &d.texture)),
            ] {
                let Some(source) = source else { continue };
                for m in runs {
                    let r = D3D11_BOX {
                        left: m.src_x as u32,
                        top: m.src_y as u32,
                        front: 0,
                        right: m.src_x as u32 + m.dst.w as u32,
                        bottom: m.src_y as u32 + m.dst.h as u32,
                        back: 1,
                    };
                    self.ctx.CopySubresourceRegion(
                        target,
                        0,
                        m.dst.x as u32,
                        m.dst.y as u32,
                        0,
                        source,
                        0,
                        Some(&r),
                    );
                }
            }
            if !plan.moves.is_empty() {
                std::mem::swap(&mut s.front, &mut s.back);
            }
        }
        self.id = Some(id);
        Ok(self.picture())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uulan_core::desktop::{Move, Patch, Rect};
    use windows::Win32::Graphics::Direct3D::*;

    unsafe fn read_pixels(desktop: &Desktop) -> Result<Vec<u8>> {
        let source = &desktop.surface.as_ref().unwrap().front;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        source.GetDesc(&mut desc);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        desktop
            .device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .context("test readback texture")?;
        let staging = staging.unwrap();
        desktop.ctx.CopyResource(&staging, source);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        desktop
            .ctx
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .context("test readback map")?;
        let stride = desc.Width as usize * 4;
        let mut pixels = vec![0; stride * desc.Height as usize];
        for (y, row) in pixels.chunks_exact_mut(stride).enumerate() {
            row.copy_from_slice(std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                stride,
            ));
        }
        desktop.ctx.Unmap(&staging, 0);
        Ok(pixels)
    }

    // Generates two independent HEVC GOPs without a screen capture or a Mac.
    #[test]
    #[ignore = "needs D3D11VA and UULAN_TEST_FFMPEG with libx265"]
    fn gpu_hevc_regions_preserve_canvas_and_recover() -> Result<()> {
        use super::super::decode_test::access_units;
        use std::os::windows::process::CommandExt;
        let generate = |color: &str, size: &str| -> Result<Vec<u8>> {
            let out = std::process::Command::new(
                std::env::var_os("UULAN_TEST_FFMPEG").context("UULAN_TEST_FFMPEG")?,
            )
            .creation_flags(0x08000000)
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("color=c={color}:s={size}:r=60"),
                "-frames:v",
                "2",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx265",
                "-preset",
                "ultrafast",
                "-x265-params",
                "log-level=error:bframes=0:pools=1:aud=1",
                "-f",
                "hevc",
                "pipe:1",
            ])
            .output()?;
            if !out.status.success() {
                bail!("{}", String::from_utf8_lossy(&out.stderr));
            }
            Ok(out.stdout)
        };
        let main = generate("black", "1280x720")?;
        let small = generate("white", "320x192")?;
        let tiny = generate("red", "256x192")?;
        let tiny = access_units(&tiny);
        let (main, small) = (access_units(&main), access_units(&small));
        assert_eq!((main.len(), small.len()), (2, 2));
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
            let device = device.unwrap();
            let size = (1280, 720);
            let mut canvas = Desktop::new(&device)?;
            let mut regions = Regions::new(&device, size, 60)?;
            let mut full = Decoder::open(&device, true, 1280, 720, 60, Backend::D3d11va)?;
            let first = full.decode(main[0], 1)?.unwrap();
            canvas.video(&first, size, 1)?;
            let black = read_pixels(&canvas)?;
            let square = |sx: u16, x: u16| Move {
                src_x: sx,
                src_y: 0,
                dst: Rect {
                    x,
                    y: 0,
                    w: 32,
                    h: 32,
                },
            };
            let send = |base: u32, plan: regions::Plan, key: bool, data: &[u8]| {
                let mut bytes = plan.header(base, 1280, 720);
                bytes[17] |= key as u8;
                bytes.extend_from_slice(data);
                bytes
            };
            let atlas = |x| regions::Plan {
                tier: None,
                route: Route::Atlas,
                moves: vec![],
                copies: vec![square(0, x)],
            };
            let new = send(1, atlas(64), true, small[0]);
            regions.apply(&mut canvas, &mut full, &new, 2)?;
            let original = read_pixels(&canvas)?;
            assert!(original[64 * 4] > 245);
            assert_eq!(&original[96 * 4..1280 * 4], &black[96 * 4..1280 * 4]);
            assert!(regions.apply(&mut canvas, &mut full, &new, 2).is_err());
            let moves = regions::Plan {
                tier: None,
                route: Route::Moves,
                moves: vec![square(64, 0), square(0, 64)],
                copies: vec![],
            };
            regions.apply(&mut canvas, &mut full, &send(2, moves, false, &[]), 3)?;
            let moved = read_pixels(&canvas)?;
            assert!(moved[0] > 245 && moved[64 * 4] < 10);
            regions.apply(
                &mut canvas,
                &mut full,
                &send(3, atlas(96), false, small[1]),
                4,
            )?;
            let masked = regions::Plan {
                tier: None,
                route: Route::Masked,
                moves: vec![],
                copies: vec![square(0, 0)],
            };
            regions.apply(&mut canvas, &mut full, &send(4, masked, false, main[1]), 5)?;
            let result = read_pixels(&canvas)?;
            assert!(result[0] < 10 && result[96 * 4] > 245);
            let y = vec![145; 1280 * 720];
            let uv = vec![128; 1280 * 360];
            let src = regions::Nv12::new(&y, 1280, &uv, 1280, 1280, 720).unwrap();
            let inline = regions::inline(&atlas(192), src, 5).unwrap();
            regions.apply(&mut canvas, &mut full, &inline, 6)?;
            let finish = read_pixels(&canvas)?;
            assert!((140..=160).contains(&finish[192 * 4]));
            for row in 0..720 {
                for x in 0..1280 {
                    if row < 32 && ((96..128).contains(&x) || (192..224).contains(&x)) {
                        continue;
                    }
                    let i = (row * 1280 + x) * 4;
                    // The black square at x=64 was copied from x=0. Even
                    // flat black can have spatial dithering after the GPU blit.
                    let source = if row < 32 && (64..96).contains(&x) {
                        i - 64 * 4
                    } else {
                        i
                    };
                    assert_eq!(
                        &finish[i..i + 4],
                        &black[source..source + 4],
                        "x={x} y={row}"
                    );
                }
            }
            regions.invalidate();
            let missing = send(6, atlas(160), false, small[1]);
            assert!(regions.apply(&mut canvas, &mut full, &missing, 7).is_err());
            assert_eq!(read_pixels(&canvas)?, finish);
            canvas.invalidate();
            full.flush();
            let key = full.decode(main[0], 8)?.unwrap();
            canvas.video(&key, size, 8)?;
            assert_eq!(read_pixels(&canvas)?, black);
            regions.apply(
                &mut canvas,
                &mut full,
                &send(8, atlas(128), true, small[0]),
                9,
            )?;
            assert!(read_pixels(&canvas)?[128 * 4] > 245);
            // Switch DPBs at an 8px offset and return to the first P chain.
            let tier = |x| regions::Plan {
                tier: Some(1),
                ..atlas(x)
            };
            assert!(regions
                .apply(
                    &mut canvas,
                    &mut full,
                    &send(9, tier(168), false, tiny[1]),
                    10
                )
                .is_err());
            regions.apply(
                &mut canvas,
                &mut full,
                &send(9, tier(168), true, tiny[0]),
                10,
            )?;
            regions.apply(
                &mut canvas,
                &mut full,
                &send(10, atlas(224), false, small[1]),
                11,
            )?;
            regions.apply(
                &mut canvas,
                &mut full,
                &send(11, tier(264), false, tiny[1]),
                12,
            )?;
            let result = read_pixels(&canvas)?;
            assert!(result[168 * 4] < 10 && result[168 * 4 + 2] > 230);
            assert!(result[224 * 4] > 245 && result[264 * 4 + 2] > 230);
            regions.invalidate();
            assert!(regions
                .apply(
                    &mut canvas,
                    &mut full,
                    &send(12, tier(304), false, tiny[1]),
                    13
                )
                .is_err());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a D3D11 hardware video processor"]
    fn gpu_moves_patches_and_video_recovery() -> Result<()> {
        unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("test D3D11 device")?;
            let mut desktop = Desktop::new(&device.unwrap()).context("test compositor")?;
            desktop.ensure_surface((96, 64)).context("test surfaces")?;
            let original: Vec<u8> = (0..96 * 64 * 4).map(|i| (i * 37 + i / 96) as u8).collect();
            desktop.ctx.UpdateSubresource(
                &desktop.surface.as_ref().unwrap().front,
                0,
                None,
                original.as_ptr().cast(),
                96 * 4,
                0,
            );
            desktop.id = Some(1);
            let patch = vec![0x71; 7 * 9 * 4];
            let mut update = Update {
                base: 1,
                width: 96,
                height: 64,
                moves: vec![
                    Move {
                        src_x: 0,
                        src_y: 0,
                        dst: Rect {
                            x: 32,
                            y: 0,
                            w: 64,
                            h: 64,
                        },
                    },
                    Move {
                        src_x: 64,
                        src_y: 0,
                        dst: Rect {
                            x: 0,
                            y: 0,
                            w: 32,
                            h: 64,
                        },
                    },
                ],
                patches: vec![Patch {
                    rect: Rect {
                        x: 17,
                        y: 11,
                        w: 7,
                        h: 9,
                    },
                    bgra: &patch,
                }],
            };
            desktop.update(&update, 2).context("test moves and patch")?;
            let mut expected = original.clone();
            for m in &update.moves {
                for y in 0..m.dst.h as usize {
                    let from = ((m.src_y as usize + y) * 96 + m.src_x as usize) * 4;
                    let to = ((m.dst.y as usize + y) * 96 + m.dst.x as usize) * 4;
                    let count = m.dst.w as usize * 4;
                    expected[to..to + count].copy_from_slice(&original[from..from + count]);
                }
            }
            for y in 11..20 {
                expected[(y * 96 + 17) * 4..(y * 96 + 24) * 4].fill(0x71);
            }
            assert_eq!(read_pixels(&desktop)?, expected);
            assert!(desktop.update(&update, 3).is_err());
            update.base = 2;
            update.width = 95;
            assert!(desktop.update(&update, 3).is_err());
            update.width = 96;
            desktop.invalidate();
            assert!(desktop.update(&update, 3).is_err());

            let nv12 = vec![128u8; 96 * 64 * 3 / 2];
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 96,
                Height: 64,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let initial = D3D11_SUBRESOURCE_DATA {
                pSysMem: nv12.as_ptr().cast(),
                SysMemPitch: 96,
                ..Default::default()
            };
            let mut texture = None;
            desktop
                .device
                .CreateTexture2D(&desc, Some(&initial), Some(&mut texture))
                .context("test NV12 input")?;
            let decoded = Decoded {
                texture: texture.unwrap(),
                index: 0,
                sample_time: None,
                _keep: Keep::Surface,
            };
            desktop.video(&decoded, (96, 64), 4)?;
            let recovered = read_pixels(&desktop)?;
            assert!(recovered
                .chunks_exact(4)
                .all(|p| p[..3].iter().all(|&v| (125..=135).contains(&v))));
            desktop.video(&decoded, (96, 64), 5)?;
            assert_eq!(read_pixels(&desktop)?, recovered);
            update.base = 5;
            desktop.update(&update, 6)?;
            assert_eq!(desktop.id, Some(6));
            desktop.video(&decoded, (96, 64), 7)?;
            assert_eq!(read_pixels(&desktop)?, recovered);
            Ok(())
        }
    }
}
