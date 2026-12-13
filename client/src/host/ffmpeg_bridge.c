// A small ABI boundary keeps FFmpeg's versioned public structures out of Rust.
#define COBJMACROS
#include <d3d11.h>
#include <d3d11_4.h>
#include <dxgi.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include <libavutil/opt.h>
#include "../../../host/Sources/CFFmpeg/ffmpeg_config.h"

typedef struct UulanFFEncoder {
    AVCodecContext *codec;
    AVBufferRef *device;
    AVBufferRef *frames;
    AVFrame *frame;
    AVPacket *packet;
    const AVCodec *implementation;
    ID3D11DeviceContext *capture_context;
    ID3D11DeviceContext *encode_context;
    ID3D11Texture2D *staging;
    ID3D11Texture2D *upload;
    int width, height, amd;
    char error[256];
} UulanFFEncoder;

static int fail(UulanFFEncoder *e, const char *operation, int code) {
    char detail[128];
    av_strerror(code, detail, sizeof(detail));
    snprintf(e->error, sizeof(e->error), "%s: %s (%d)", operation, detail, code);
    return code;
}

void uulan_ff_close(UulanFFEncoder *e) {
    if (!e) return;
    avcodec_free_context(&e->codec);
    av_packet_free(&e->packet);
    av_frame_free(&e->frame);
    av_buffer_unref(&e->frames);
    av_buffer_unref(&e->device);
    if (e->upload) ID3D11Texture2D_Release(e->upload);
    if (e->staging) ID3D11Texture2D_Release(e->staging);
    if (e->encode_context) ID3D11DeviceContext_Release(e->encode_context);
    if (e->capture_context) ID3D11DeviceContext_Release(e->capture_context);
    free(e);
}

// Select by DXGI adapter index, or by vendor when index is -1. The matching adapter's device
// owns every surface passed to the encoder. Output adapter -1 keeps the capture device.
static int select_device(UulanFFEncoder *e, ID3D11Device *capture, int index,
                         unsigned *vendor, ID3D11Device **selected, char *name, size_t name_size) {
    IDXGIFactory1 *factory = NULL;
    IDXGIAdapter1 *adapter = NULL;
    HRESULT hr = CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&factory);
    if (FAILED(hr)) return fail(e, "CreateDXGIFactory1", AVERROR_EXTERNAL);
    for (UINT i = 0; ; ++i) {
        hr = IDXGIFactory1_EnumAdapters1(factory, i, &adapter);
        if (hr == DXGI_ERROR_NOT_FOUND) break;
        if (FAILED(hr)) {
            IDXGIFactory1_Release(factory);
            return fail(e, "enumerate encoding adapters", AVERROR_EXTERNAL);
        }
        DXGI_ADAPTER_DESC1 desc;
        hr = IDXGIAdapter1_GetDesc1(adapter, &desc);
        if (SUCCEEDED(hr) && !(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) &&
            (index >= 0 ? i == (UINT)index : desc.VendorId == *vendor)) {
            *vendor = desc.VendorId;
            WideCharToMultiByte(CP_UTF8, 0, desc.Description, -1, name, (int)name_size, NULL, NULL);
            hr = D3D11CreateDevice((IDXGIAdapter *)adapter, D3D_DRIVER_TYPE_UNKNOWN, NULL,
                                   D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                                   NULL, 0, D3D11_SDK_VERSION, selected, NULL, &e->encode_context);
            IDXGIAdapter1_Release(adapter);
            IDXGIFactory1_Release(factory);
            if (FAILED(hr)) return fail(e, "create encoding D3D11 device", AVERROR_EXTERNAL);
            ID3D11Multithread *mt = NULL;
            if (SUCCEEDED(ID3D11Device_QueryInterface(*selected, &IID_ID3D11Multithread, (void **)&mt))) {
                ID3D11Multithread_SetMultithreadProtected(mt, TRUE);
                ID3D11Multithread_Release(mt);
            }
            ID3D11Device_GetImmediateContext(capture, &e->capture_context);
            D3D11_TEXTURE2D_DESC tex = {0};
            tex.Width = e->width; tex.Height = e->height;
            tex.MipLevels = 1; tex.ArraySize = 1; tex.Format = DXGI_FORMAT_NV12;
            tex.SampleDesc.Count = 1; tex.Usage = D3D11_USAGE_STAGING;
            tex.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            hr = ID3D11Device_CreateTexture2D(capture, &tex, NULL, &e->staging);
            if (FAILED(hr)) return fail(e, "create cross-adapter readback texture", AVERROR_EXTERNAL);
            tex.Usage = D3D11_USAGE_DEFAULT; tex.CPUAccessFlags = 0;
            hr = ID3D11Device_CreateTexture2D(*selected, &tex, NULL, &e->upload);
            if (FAILED(hr)) return fail(e, "create cross-adapter encoder texture", AVERROR_EXTERNAL);
            return 0;
        }
        IDXGIAdapter1_Release(adapter);
        adapter = NULL;
    }
    IDXGIFactory1_Release(factory);
    snprintf(e->error, sizeof(e->error), "requested encoder adapter was not found");
    return AVERROR(ENODEV);
}

static int open_codec(UulanFFEncoder *e, int fps, int kbps) {
    AVCodecContext *c = avcodec_alloc_context3(e->implementation);
    if (!c) return fail(e, "avcodec_alloc_context3", AVERROR(ENOMEM));
    c->width = e->width;
    c->height = e->height;
    c->pix_fmt = AV_PIX_FMT_D3D11;
    uulan_ffmpeg_configure(c, fps, kbps);
    c->hw_frames_ctx = av_buffer_ref(e->frames);
    c->hw_device_ctx = av_buffer_ref(e->device);
    if (!c->hw_frames_ctx || !c->hw_device_ctx) {
        avcodec_free_context(&c);
        return fail(e, "hardware context reference", AVERROR(ENOMEM));
    }
    // Reject misspelled/removed private options instead of silently changing the tuning.
    const char *amf[][2] = {
        {"usage", "ultralowlatency"}, {"quality", "speed"}, {"latency", "1"},
        {"rc", "cbr"}, {"profile_tier", "high"}, {"async_depth", "1"},
        {"preanalysis", "0"}, {"preencode", "0"}, {"vbaq", "0"},
        {"skip_frame", "0"}, {"enforce_hrd", "0"}, {"filler_data", "0"},
        {"header_insertion_mode", "idr"}, {"forced_idr", "1"},
        {"level", e->width <= 3840 && e->height <= 2160 && fps <= 120 && kbps <= 240000 ? "5.2" : "auto"},
    };
    const char *nvenc[][2] = {
        {"preset", "p1"}, {"tune", "ull"}, {"rc", "cbr"},
        {"rc-lookahead", "0"}, {"spatial-aq", "0"}, {"temporal-aq", "0"},
        {"zerolatency", "1"}, {"forced-idr", "1"}, {"delay", "0"},
    };
    const char *(*options)[2] = e->amd ? amf : nvenc;
    size_t count = e->amd ? sizeof(amf) / sizeof(amf[0]) : sizeof(nvenc) / sizeof(nvenc[0]);
    int ctus = ((e->width + 63) / 64) * ((e->height + 63) / 64);
    c->slices = e->amd ? (ctus < 64 ? ctus : 64) : 1;
    for (size_t i = 0; i < count; ++i) {
        int r = av_opt_set(c->priv_data, options[i][0], options[i][1], 0);
        if (r < 0) {
            avcodec_free_context(&c);
            return fail(e, options[i][0], r);
        }
    }
    int r = avcodec_open2(c, e->implementation, NULL);
    if (r < 0) {
        avcodec_free_context(&c);
        return fail(e, "avcodec_open2", r);
    }
    e->codec = c;
    return 0;
}

UulanFFEncoder *uulan_ff_open(void *device, unsigned vendor, int width, int height,
                             int fps, int kbps, int adapter, unsigned *actual_vendor, char *name, size_t name_size,
                             char *error, size_t error_size) {
    UulanFFEncoder *e = calloc(1, sizeof(*e));
    if (!e) { snprintf(error, error_size, "allocate FFmpeg encoder"); return NULL; }
    e->width = width;
    e->height = height;
    ID3D11Device *encoder_device = device;
    if (adapter != -2) {
        encoder_device = NULL;
        if (select_device(e, device, adapter, &vendor, &encoder_device, name, name_size) < 0) {
            if (encoder_device) ID3D11Device_Release(encoder_device);
            goto error;
        }
    }
    if (vendor != 0x1002 && vendor != 0x10de) {
        snprintf(e->error, sizeof(e->error), "selected adapter has no FFmpeg HEVC backend (vendor %04x)", vendor);
        if (adapter != -2) ID3D11Device_Release(encoder_device);
        goto error;
    }
    e->amd = vendor == 0x1002;
    *actual_vendor = vendor;
    e->implementation = avcodec_find_encoder_by_name(e->amd ? "hevc_amf" : "hevc_nvenc");
    if (!e->implementation) { fail(e, "HEVC encoder unavailable", AVERROR_ENCODER_NOT_FOUND); if (adapter != -2) ID3D11Device_Release(encoder_device); goto error; }
    e->device = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA);
    e->frame = av_frame_alloc();
    e->packet = av_packet_alloc();
    if (!e->device || !e->frame || !e->packet) { fail(e, "allocate FFmpeg buffers", AVERROR(ENOMEM)); if (adapter != -2) ID3D11Device_Release(encoder_device); goto error; }
    AVHWDeviceContext *hw = (AVHWDeviceContext *)e->device->data;
    AVD3D11VADeviceContext *d3d = hw->hwctx;
    d3d->device = encoder_device;
    if (adapter == -2) ID3D11Device_AddRef(d3d->device);
    int r = av_hwdevice_ctx_init(e->device);
    if (r < 0) { fail(e, "initialize capture D3D11 device", r); goto error; }
    e->frames = av_hwframe_ctx_alloc(e->device);
    if (!e->frames) { fail(e, "allocate hardware frames", AVERROR(ENOMEM)); goto error; }
    AVHWFramesContext *frames = (AVHWFramesContext *)e->frames->data;
    frames->format = AV_PIX_FMT_D3D11;
    frames->sw_format = AV_PIX_FMT_NV12;
    frames->width = width;
    frames->height = height;
    r = av_hwframe_ctx_init(e->frames);
    if (r < 0) { fail(e, "initialize NV12 frames", r); goto error; }
    if (open_codec(e, fps, kbps) < 0) goto error;
    return e;
error:
    snprintf(error, error_size, "%s", e->error);
    uulan_ff_close(e);
    return NULL;
}

const char *uulan_ff_error(UulanFFEncoder *e) { return e->error; }

int uulan_ff_set_rate(UulanFFEncoder *e, int fps, int kbps) {
    // Called between frames. A fresh session guarantees new bitrate/framerate on every backend.
    avcodec_free_context(&e->codec);
    return open_codec(e, fps, kbps);
}

static void release_texture(void *opaque, uint8_t *data) {
    (void)data;
    ID3D11Texture2D_Release((ID3D11Texture2D *)opaque);
}

int uulan_ff_send(UulanFFEncoder *e, void *texture, int64_t pts, int key) {
    AVFrame *f = e->frame;
    ID3D11Texture2D *tex = texture;
    if (e->staging) {
        D3D11_MAPPED_SUBRESOURCE mapped;
        ID3D11DeviceContext_CopyResource(e->capture_context, (ID3D11Resource *)e->staging, (ID3D11Resource *)tex);
        HRESULT hr = ID3D11DeviceContext_Map(e->capture_context, (ID3D11Resource *)e->staging, 0, D3D11_MAP_READ, 0, &mapped);
        if (FAILED(hr)) return fail(e, "cross-adapter NV12 readback", AVERROR_EXTERNAL);
        ID3D11DeviceContext_UpdateSubresource(e->encode_context, (ID3D11Resource *)e->upload, 0, NULL,
                                              mapped.pData, mapped.RowPitch, 0);
        ID3D11DeviceContext_Unmap(e->capture_context, (ID3D11Resource *)e->staging, 0);
        tex = e->upload;
    }
    av_frame_unref(f);
    f->format = AV_PIX_FMT_D3D11;
    f->width = e->width;
    f->height = e->height;
    f->pts = pts;
    f->pict_type = key ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    f->color_range = AVCOL_RANGE_MPEG;
    f->colorspace = AVCOL_SPC_BT709;
    f->color_primaries = AVCOL_PRI_BT709;
    f->color_trc = AVCOL_TRC_BT709;
    f->hw_frames_ctx = av_buffer_ref(e->frames);
    ID3D11Texture2D_AddRef(tex);
    f->buf[0] = av_buffer_create((uint8_t *)tex, 0, release_texture, tex, 0);
    if (!f->buf[0]) ID3D11Texture2D_Release(tex);
    if (!f->hw_frames_ctx || !f->buf[0]) {
        av_frame_unref(f);
        return fail(e, "reference input texture", AVERROR(ENOMEM));
    }
    f->data[0] = (uint8_t *)tex;
    f->data[1] = NULL; // Independent texture, array slice zero.
    int r = avcodec_send_frame(e->codec, f);
    av_frame_unref(f);
    return r < 0 ? fail(e, "avcodec_send_frame", r) : 0;
}

// Returns 1 for one complete Annex B access unit, 0 while the hardware is busy, <0 on error.
// The returned pointer remains valid until the next receive or close.
int uulan_ff_receive(UulanFFEncoder *e, const uint8_t **data, int *size, int64_t *pts, int *key) {
    av_packet_unref(e->packet);
    int r = avcodec_receive_packet(e->codec, e->packet);
    if (r == AVERROR(EAGAIN)) return 0;
    if (r < 0) return fail(e, "avcodec_receive_packet", r);
    *data = e->packet->data;
    *size = e->packet->size;
    *pts = e->packet->pts;
    *key = !!(e->packet->flags & AV_PKT_FLAG_KEY);
    return 1;
}
