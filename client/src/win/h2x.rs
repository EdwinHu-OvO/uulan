//! H2X (Half-height 2x) receiver on Windows (D3D11VA + HLSL GPU unpack to NV12).
//!
//! Decodes `W x (H/2)` 8-bit `HEVC Main 4:4:4` access units (`DXGI_FORMAT_AYUV`) using the
//! GPU's fixed-function D3D11VA decoder, copies the decoded slice into a shader-readable `AYUV`
//! texture (viewed as `DXGI_FORMAT_R8G8B8A8_UNORM`: `.r = V/Cr`, `.g = U/Cb`, `.b = Y`), and
//! runs two fullscreen-triangle HLSL pixel-shader passes to reconstruct the full `W x H`
//! `DXGI_FORMAT_NV12` surface (`R8_UNORM` luma + `R8G8_UNORM` chroma).
//!
//! Because the output is a standard `DXGI_FORMAT_NV12` `Decoded` surface, both `Renderer::draw`
//! and `regions::Canvas` (HEVC 局部更新 UHR2/UHR3) work seamlessly on top of it, even on GPUs
//! whose VideoProcessor does not accept `DXGI_FORMAT_AYUV` directly.

use super::d3d11va::VaDecoder;
use super::decoder::{Decoded, Keep};
use anyhow::{anyhow, bail, Context, Result};
use std::sync::Arc;
use uulan_core::proto::{STREAM_CAP_H2X_HAAR, STREAM_CAP_H2X_INTERLEAVED};
use windows::core::{s, PCSTR};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// Negotiated H2X packing layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum H2XLayout {
    /// Mode 1: Y = Y_even, Cb = Y_odd, Cr = [U | V].
    Interleaved = 0,
    /// Vertical Haar: Y = (Y_even + Y_odd + 1) >> 1, Cb = 128 + ((Y_odd - Y_even) >> 1), Cr = [U | V].
    Haar = 1,
}

impl H2XLayout {
    pub fn from_stream_caps(caps: u32) -> Option<Self> {
        if caps & STREAM_CAP_H2X_HAAR != 0 {
            Some(Self::Haar)
        } else if caps & STREAM_CAP_H2X_INTERLEAVED != 0 {
            Some(Self::Interleaved)
        } else {
            None
        }
    }
}

const UNPACK_HLSL: &str = r#"
Texture2D<float4> src : register(t0);
cbuffer Params : register(b0) { int4 info; }; // x=w, y=h, z=w/2, w=layout (0=interleaved, 1=haar)

float4 vs_main(uint id : SV_VertexID) : SV_Position {
    float2 p = float2((id & 1) * 4.0 - 1.0, (id & 2) * 2.0 - 1.0);
    return float4(p, 0.0, 1.0);
}

float ps_luma(float4 pos : SV_Position) : SV_Target {
    int2 p = int2(pos.xy);
    int row = p.y >> 1;
    // DXGI_FORMAT_AYUV viewed as R8G8B8A8_UNORM: r=V (Cr=[U|V]), g=U (Cb=H/Yo), b=Y (L/Ye), a=A
    float4 s = src.Load(int3(p.x, row, 0));
    if (info.w == 0) {
        return ((p.y & 1) == 0) ? s.b : s.g;
    }
    float l = round(s.b * 255.0);
    float d = round(s.g * 255.0) - 128.0;
    float y_val = ((p.y & 1) == 0) ? (l - d) : (l + d);
    return saturate(y_val / 255.0);
}

float2 ps_chroma(float4 pos : SV_Position) : SV_Target {
    int2 p = int2(pos.xy);
    // U is in Cr (r) of left half [0..w/2), V is in Cr (r) of right half [w/2..w).
    float u = src.Load(int3(p.x, p.y, 0)).r;
    float v = src.Load(int3(p.x + info.z, p.y, 0)).r;
    return float2(u, v);
}
"#;

unsafe fn compile_shader(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let (mut code, mut errors) = (None, None);
    let r = D3DCompile(
        UNPACK_HLSL.as_ptr().cast(),
        UNPACK_HLSL.len(),
        PCSTR::null(),
        None,
        None,
        entry,
        target,
        0,
        0,
        &mut code,
        Some(&mut errors),
    );
    let bytes = |b: &ID3DBlob| {
        std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec()
    };
    if let Err(e) = r {
        let msg = errors.map(|b| String::from_utf8_lossy(&bytes(&b)).into_owned());
        return Err(anyhow!(
            "compiling H2X unpack shader: {e} {}",
            msg.unwrap_or_default()
        ));
    }
    Ok(bytes(&code.context("no H2X shader code")?))
}

struct OutputSlot {
    texture: ID3D11Texture2D,
    y_rtv: ID3D11RenderTargetView,
    uv_rtv: ID3D11RenderTargetView,
    hold: Arc<()>,
}

struct Surfaces {
    full_size: (u32, u32),
    staging_ayuv: ID3D11Texture2D,
    ayuv_srv: ID3D11ShaderResourceView,
    slots: Vec<OutputSlot>,
    next: usize,
}

/// GPU HLSL unpacker converting `W x (H/2)` `DXGI_FORMAT_AYUV` into `W x H` `DXGI_FORMAT_NV12`.
pub struct H2XUnpacker {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps_luma: ID3D11PixelShader,
    ps_chroma: ID3D11PixelShader,
    rasterizer: ID3D11RasterizerState,
    params: ID3D11Buffer,
    surfaces: Option<Surfaces>,
}

impl H2XUnpacker {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        unsafe {
            let ctx = device.GetImmediateContext()?;
            let (mut vs, mut ps_luma, mut ps_chroma, mut rasterizer, mut params) =
                (None, None, None, None, None);
            device
                .CreateVertexShader(&compile_shader(s!("vs_main"), s!("vs_4_0"))?, None, Some(&mut vs))
                .context("H2X vertex shader")?;
            device
                .CreatePixelShader(&compile_shader(s!("ps_luma"), s!("ps_4_0"))?, None, Some(&mut ps_luma))
                .context("H2X luma pixel shader")?;
            device
                .CreatePixelShader(&compile_shader(s!("ps_chroma"), s!("ps_4_0"))?, None, Some(&mut ps_chroma))
                .context("H2X chroma pixel shader")?;
            let rdesc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            device
                .CreateRasterizerState(&rdesc, Some(&mut rasterizer))
                .context("H2X rasterizer")?;
            let bdesc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            device
                .CreateBuffer(&bdesc, None, Some(&mut params))
                .context("H2X constant buffer")?;
            Ok(Self {
                device: device.clone(),
                ctx,
                vs: vs.unwrap(),
                ps_luma: ps_luma.unwrap(),
                ps_chroma: ps_chroma.unwrap(),
                rasterizer: rasterizer.unwrap(),
                params: params.unwrap(),
                surfaces: None,
            })
        }
    }

    /// Probes whether `device` supports creating an `R8G8B8A8_UNORM` SRV on a `DXGI_FORMAT_AYUV`
    /// texture and `R8_UNORM`/`R8G8_UNORM` RTVs on a `DXGI_FORMAT_NV12` texture.
    pub unsafe fn probe_views(device: &ID3D11Device) -> bool {
        let ayuv_desc = D3D11_TEXTURE2D_DESC {
            Width: 16,
            Height: 8,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_AYUV,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut ayuv = None;
        if device.CreateTexture2D(&ayuv_desc, None, Some(&mut ayuv)).is_err() {
            return false;
        }
        let ayuv = ayuv.unwrap();
        let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
            },
        };
        let mut srv = None;
        if device.CreateShaderResourceView(&ayuv, Some(&srv_desc), Some(&mut srv)).is_err() {
            return false;
        }

        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: 16,
            Height: 16,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let mut nv12 = None;
        if device.CreateTexture2D(&nv12_desc, None, Some(&mut nv12)).is_err() {
            return false;
        }
        let nv12 = nv12.unwrap();
        for fmt in [DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM] {
            let rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                },
            };
            let mut rtv = None;
            if device.CreateRenderTargetView(&nv12, Some(&rtv_desc), Some(&mut rtv)).is_err() {
                return false;
            }
        }
        true
    }

    fn ensure_surfaces(&mut self, full_size: (u32, u32)) -> Result<()> {
        if self.surfaces.as_ref().is_some_and(|s| s.full_size == full_size) {
            return Ok(());
        }
        let (w, h) = full_size;
        if w < 2 || h < 2 || w % 2 != 0 || h % 2 != 0 {
            bail!("invalid H2X output dimensions {w}x{h}");
        }
        unsafe {
            let ayuv_desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h / 2,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_AYUV,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let mut staging_ayuv = None;
            self.device
                .CreateTexture2D(&ayuv_desc, None, Some(&mut staging_ayuv))
                .context("H2X AYUV staging texture")?;
            let staging_ayuv = staging_ayuv.unwrap();
            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
                },
            };
            let mut ayuv_srv = None;
            self.device
                .CreateShaderResourceView(&staging_ayuv, Some(&srv_desc), Some(&mut ayuv_srv))
                .context("H2X AYUV R8G8B8A8_UNORM SRV")?;
            let ayuv_srv = ayuv_srv.unwrap();

            let nv12_desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ..Default::default()
            };
            let mut slots = Vec::with_capacity(3);
            for _ in 0..3 {
                let mut tex = None;
                self.device
                    .CreateTexture2D(&nv12_desc, None, Some(&mut tex))
                    .context("H2X NV12 output texture")?;
                let tex = tex.unwrap();
                let make_rtv = |fmt: DXGI_FORMAT| -> Result<ID3D11RenderTargetView> {
                    let rd = D3D11_RENDER_TARGET_VIEW_DESC {
                        Format: fmt,
                        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                        },
                    };
                    let mut rtv = None;
                    self.device
                        .CreateRenderTargetView(&tex, Some(&rd), Some(&mut rtv))
                        .context("H2X NV12 RTV")?;
                    Ok(rtv.unwrap())
                };
                slots.push(OutputSlot {
                    y_rtv: make_rtv(DXGI_FORMAT_R8_UNORM)?,
                    uv_rtv: make_rtv(DXGI_FORMAT_R8G8_UNORM)?,
                    texture: tex,
                    hold: Arc::new(()),
                });
            }
            self.surfaces = Some(Surfaces {
                full_size,
                staging_ayuv,
                ayuv_srv,
                slots,
                next: 0,
            });
        }
        Ok(())
    }

    pub fn unpack(
        &mut self,
        ayuv_tex: &ID3D11Texture2D,
        slice: u32,
        full_size: (u32, u32),
        layout: H2XLayout,
        sample_time: Option<i64>,
    ) -> Result<Decoded> {
        self.ensure_surfaces(full_size)?;
        let (w, h) = full_size;
        let s = self.surfaces.as_mut().unwrap();
        let n = s.slots.len();
        let idx = (0..n)
            .map(|k| (s.next + k) % n)
            .find(|&i| Arc::strong_count(&s.slots[i].hold) == 1)
            .unwrap_or(s.next % n);
        s.next = (idx + 1) % n;

        unsafe {
            let src_box = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: w,
                bottom: h / 2,
                back: 1,
            };
            self.ctx
                .CopySubresourceRegion(&s.staging_ayuv, 0, 0, 0, 0, ayuv_tex, slice, Some(&src_box));

            let constants: [i32; 4] = [w as i32, h as i32, (w / 2) as i32, layout as i32];
            self.ctx
                .UpdateSubresource(&self.params, 0, None, constants.as_ptr().cast(), 0, 0);

            self.ctx.IASetInputLayout(None);
            self.ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.ctx.VSSetShader(&self.vs, None);
            self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            self.ctx.PSSetShaderResources(0, Some(&[Some(s.ayuv_srv.clone())]));
            self.ctx.RSSetState(&self.rasterizer);
            self.ctx.OMSetBlendState(None, None, 0xffff_ffff);
            self.ctx.OMSetDepthStencilState(None, 0);

            let slot = &s.slots[idx];

            // Pass 1: full-res Y plane (W x H).
            self.ctx.OMSetRenderTargets(Some(&[Some(slot.y_rtv.clone())]), None);
            self.ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: w as f32,
                Height: h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            self.ctx.PSSetShader(&self.ps_luma, None);
            self.ctx.Draw(3, 0);

            // Pass 2: half-res UV plane (W/2 x H/2).
            self.ctx.OMSetRenderTargets(Some(&[Some(slot.uv_rtv.clone())]), None);
            self.ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: (w / 2) as f32,
                Height: (h / 2) as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            self.ctx.PSSetShader(&self.ps_chroma, None);
            self.ctx.Draw(3, 0);

            // Unbind RTVs and SRV before handing the NV12 surface to VideoProcessor / Canvas.
            self.ctx.OMSetRenderTargets(None, None);
            self.ctx.PSSetShaderResources(0, Some(&[None]));

            Ok(Decoded {
                _keep: Keep::Va(slot.hold.clone()),
                texture: slot.texture.clone(),
                index: 0,
                sample_time,
            })
        }
    }
}

/// Complete Windows H2X decoder (D3D11VA HEVC Main 4:4:4 + HLSL NV12 unpacker).
pub struct H2XDecoder {
    va: VaDecoder,
    unpacker: H2XUnpacker,
    layout: H2XLayout,
    pub name: &'static str,
    pub stream_changed: bool,
}

impl H2XDecoder {
    pub fn new(device: &ID3D11Device, full_size: (u32, u32), layout: H2XLayout) -> Result<Self> {
        let (w, h) = full_size;
        if w < 2 || h < 2 || w % 2 != 0 || h % 2 != 0 {
            bail!("unsupported H2X size {w}x{h}");
        }
        let va = VaDecoder::new_444(device, w, h / 2).context("H2X 硬件解码初始化失败")?;
        let unpacker = H2XUnpacker::new(device).context("H2X GPU 还原着色器初始化失败")?;
        let name = match layout {
            H2XLayout::Haar => "H2X·Haar (D3D11VA)",
            H2XLayout::Interleaved => "H2X (D3D11VA)",
        };
        Ok(Self {
            va,
            unpacker,
            layout,
            name,
            stream_changed: true,
        })
    }

    pub fn decode(&mut self, data: &[u8], full_size: (u32, u32), frame_id: u32) -> Result<Option<Decoded>> {
        let pic = self.va.decode(data)?;
        self.stream_changed |= std::mem::take(&mut self.va.stream_changed);
        let Some(pic) = pic else {
            return Ok(None);
        };
        let sample_time = Some((frame_id as i64) * 10_000);
        let unpacked = self
            .unpacker
            .unpack(&pic.texture, pic.index, full_size, self.layout, sample_time)?;
        Ok(Some(unpacked))
    }

    pub fn flush(&mut self) {
        self.va.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> Result<ID3D11Device> {
        let mut dev = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                None,
            )?;
        }
        dev.context("no D3D11 device")
    }

    /// Reference CPU packer matching `CH2X` byte-for-byte, writing `DXGI_FORMAT_AYUV`
    /// (`[V(Cr), U(Cb), Y, 255]` per pixel, little-endian).
    fn pack_nv12_to_ayuv(nv12: &[u8], w: usize, h: usize, layout: H2XLayout) -> Vec<u8> {
        let half_h = h / 2;
        let half_w = w / 2;
        let mut ayuv = vec![0u8; w * half_h * 4];
        for r in 0..half_h {
            let ye = &nv12[(2 * r) * w..(2 * r + 1) * w];
            let yo = &nv12[(2 * r + 1) * w..(2 * r + 2) * w];
            let uv = &nv12[w * h + r * w..w * h + (r + 1) * w];
            for k in 0..half_w {
                let u = uv[2 * k];
                let v = uv[2 * k + 1];
                let mut put = |x: usize, cr: u8| {
                    let (y_ch, cb_ch) = match layout {
                        H2XLayout::Interleaved => (ye[x], yo[x]),
                        H2XLayout::Haar => {
                            let l = ((ye[x] as i32 + yo[x] as i32 + 1) >> 1) as u8;
                            let diff = yo[x] as i32 - ye[x] as i32;
                            let h_val = (128 + (diff >> 1)).clamp(0, 255) as u8;
                            (l, h_val)
                        }
                    };
                    let off = (r * w + x) * 4;
                    ayuv[off] = cr; // V / Cr -> .r
                    ayuv[off + 1] = cb_ch; // U / Cb -> .g
                    ayuv[off + 2] = y_ch; // Y -> .b
                    ayuv[off + 3] = 255; // A -> .a
                };
                put(k, u);
                put(half_w + k, v);
            }
        }
        ayuv
    }

    unsafe fn read_nv12(device: &ID3D11Device, tex: &ID3D11Texture2D) -> Result<Vec<u8>> {
        let ctx = device.GetImmediateContext()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut desc);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        device.CreateTexture2D(&desc, None, Some(&mut staging))?;
        let staging = staging.unwrap();
        ctx.CopyResource(&staging, tex);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let (w, h) = (desc.Width as usize, desc.Height as usize);
        let mut out = Vec::with_capacity(w * h * 3 / 2);
        for row in 0..h + h / 2 {
            out.extend_from_slice(std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(row * mapped.RowPitch as usize),
                w,
            ));
        }
        ctx.Unmap(&staging, 0);
        Ok(out)
    }

    #[test]
    fn gpu_h2x_unpack_haar_and_interleaved() -> Result<()> {
        let Ok(dev) = device() else {
            return Ok(());
        };
        unsafe {
            assert!(
                H2XUnpacker::probe_views(&dev),
                "D3D11 GPU should support AYUV R8G8B8A8_UNORM SRV and NV12 RTVs"
            );
        }
        for (w, h) in [
            (640usize, 360usize),
            (1280usize, 720usize),
            (1282usize, 722usize),
            (1920usize, 1080usize),
            (2560usize, 1440usize),
            (3440usize, 1440usize),
            (1440usize, 2560usize),
            (3574usize, 2010usize),
            (3840usize, 2160usize),
        ] {
            let mut nv12 = vec![0u8; w * h * 3 / 2];
            for y in 0..h {
                for x in 0..w {
                    let edge = if (x / 16 + y) % 7 == 0 { 235 } else { 16 };
                    let grad = 16 + ((x * 5 + y * 3) % 220);
                    nv12[y * w + x] = if x % 32 < 4 { edge } else { grad as u8 };
                }
            }
            for y in 0..h / 2 {
                for x in (0..w).step_by(2) {
                    nv12[w * h + y * w + x] = (16 + ((x / 2 * 7 + y * 3) % 225)) as u8;
                    nv12[w * h + y * w + x + 1] = (16 + ((x / 2 * 5 + y * 11) % 225)) as u8;
                }
            }

            let mut unpacker = H2XUnpacker::new(&dev)?;
            let ctx = unsafe { dev.GetImmediateContext()? };

            for layout in [H2XLayout::Interleaved, H2XLayout::Haar] {
                let ayuv = pack_nv12_to_ayuv(&nv12, w, h, layout);
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w as u32,
                    Height: (h / 2) as u32,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_AYUV,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                let init = D3D11_SUBRESOURCE_DATA {
                    pSysMem: ayuv.as_ptr().cast(),
                    SysMemPitch: (w * 4) as u32,
                    SysMemSlicePitch: 0,
                };
                let mut src_tex = None;
                unsafe { dev.CreateTexture2D(&desc, Some(&init), Some(&mut src_tex))? };
                let src_tex = src_tex.unwrap();
                let decoded = unpacker.unpack(&src_tex, 0, (w as u32, h as u32), layout, Some(10_000))?;
                unsafe { ctx.Flush() };
                let got = unsafe { read_nv12(&dev, &decoded.texture)? };
                assert_eq!(got.len(), nv12.len());

                let max_y_err = nv12[..w * h]
                    .iter()
                    .zip(&got[..w * h])
                    .map(|(&a, &b)| a.abs_diff(b))
                    .max()
                    .unwrap_or(0);
                let max_uv_err = nv12[w * h..]
                    .iter()
                    .zip(&got[w * h..])
                    .map(|(&a, &b)| a.abs_diff(b))
                    .max()
                    .unwrap_or(0);
                assert_eq!(max_uv_err, 0, "UV must be bit-exact for {w}x{h} {layout:?}");
                match layout {
                    H2XLayout::Interleaved => assert_eq!(max_y_err, 0, "Interleaved Y must be bit-exact for {w}x{h}"),
                    H2XLayout::Haar => assert!(max_y_err <= 1, "Haar Y error must be <= 1 LSB for {w}x{h}, got {max_y_err}"),
                }
            }
        }
        Ok(())
    }
}
