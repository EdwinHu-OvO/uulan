#include "uulan_ffmpeg.h"
#include "ffmpeg_config.h"
#include <libavutil/hwcontext.h>
#include <libavutil/opt.h>
#include <stdio.h>
#include <stdlib.h>

typedef struct UulanVTEncoder {
    AVCodecContext *codec;
    AVBufferRef *device;
    AVBufferRef *frames;
    AVFrame *frame;
    AVPacket *packet;
    int width, height, hevc, chroma444;
    char error[256];
} UulanVTEncoder;

static int fail(UulanVTEncoder *encoder, const char *operation, int code) {
    char detail[128];
    av_strerror(code, detail, sizeof(detail));
    snprintf(encoder->error, sizeof(encoder->error), "%s: %s (%d)", operation, detail, code);
    return code;
}

void uulan_vt_close(UulanVTEncoder *encoder) {
    if (!encoder) return;
    avcodec_free_context(&encoder->codec);
    av_frame_free(&encoder->frame);
    av_packet_free(&encoder->packet);
    av_buffer_unref(&encoder->frames);
    av_buffer_unref(&encoder->device);
    free(encoder);
}

int uulan_vt_update_rate(UulanVTEncoder *encoder, int fps, int kbps) {
    if (fps <= 0 || kbps <= 0) return fail(encoder, "invalid rate", AVERROR(EINVAL));
    const AVCodec *implementation = avcodec_find_encoder_by_name(
        encoder->hevc ? "hevc_videotoolbox" : "h264_videotoolbox");
    if (!implementation) return fail(encoder, "VideoToolbox encoder unavailable", AVERROR_ENCODER_NOT_FOUND);
    AVCodecContext *codec = avcodec_alloc_context3(implementation);
    if (!codec) return fail(encoder, "allocate codec", AVERROR(ENOMEM));
    uulan_ffmpeg_configure(codec, fps, kbps);
    // Let the hardware spend available LAN bandwidth on simpler realtime encoding.
    codec->rc_max_rate = 0;
    codec->rc_buffer_size = 0;
    codec->width = encoder->width;
    codec->height = encoder->height;
    codec->pix_fmt = AV_PIX_FMT_VIDEOTOOLBOX;
    codec->sw_pix_fmt = encoder->chroma444 ? AV_PIX_FMT_NV24 : AV_PIX_FMT_NV12;
    codec->hw_frames_ctx = av_buffer_ref(encoder->frames);
    codec->hw_device_ctx = av_buffer_ref(encoder->device);
    int status = AVERROR(ENOMEM);
    if (!codec->hw_frames_ctx || !codec->hw_device_ctx) goto failure;
    const char *profile = encoder->hevc ? (encoder->chroma444 ? "rext" : "main") : "high";
    const char *options[][2] = {
        {"allow_sw", "0"}, {"realtime", "1"}, {"prio_speed", "1"},
        {"constant_bit_rate", "0"}, {"low_latency_rate_control", "0"},
        {"spatial_aq", "0"}, {"profile", profile},
    };
    for (size_t i = 0; i < sizeof(options) / sizeof(options[0]); ++i) {
        status = av_opt_set(codec->priv_data, options[i][0], options[i][1], 0);
        if (status < 0) goto failure;
    }
    status = avcodec_open2(codec, implementation, NULL);
    if (status < 0) goto failure;
    avcodec_free_context(&encoder->codec);
    encoder->codec = codec;
    return 0;
failure:
    avcodec_free_context(&codec);
    return fail(encoder, "open VideoToolbox codec", status);
}

UulanVTEncoder *uulan_vt_create(int width, int height, int fps, int kbps,
                               int hevc, int chroma444, char *error, size_t error_size) {
    UulanVTEncoder *encoder = calloc(1, sizeof(*encoder));
    if (!encoder) {
        snprintf(error, error_size, "allocate FFmpeg encoder");
        return NULL;
    }
    encoder->width = width;
    encoder->height = height;
    encoder->hevc = hevc;
    encoder->chroma444 = hevc && chroma444;
    int status = AVERROR(EINVAL);
    if (width <= 0 || height <= 0 || (width & 1) || (height & 1)) goto failure;
    encoder->frame = av_frame_alloc();
    encoder->packet = av_packet_alloc();
    status = AVERROR(ENOMEM);
    if (!encoder->frame || !encoder->packet) goto failure;
    status = av_hwdevice_ctx_create(&encoder->device, AV_HWDEVICE_TYPE_VIDEOTOOLBOX, NULL, NULL, 0);
    if (status < 0) goto failure;
    encoder->frames = av_hwframe_ctx_alloc(encoder->device);
    status = AVERROR(ENOMEM);
    if (!encoder->frames) goto failure;
    AVHWFramesContext *frames = (AVHWFramesContext *)encoder->frames->data;
    frames->format = AV_PIX_FMT_VIDEOTOOLBOX;
    frames->sw_format = encoder->chroma444 ? AV_PIX_FMT_NV24 : AV_PIX_FMT_NV12;
    frames->width = width;
    frames->height = height;
    status = av_hwframe_ctx_init(encoder->frames);
    if (status < 0) goto failure;
    status = uulan_vt_update_rate(encoder, fps, kbps);
    if (status < 0) goto failure;
    return encoder;
failure:
    if (!encoder->error[0]) fail(encoder, "initialize VideoToolbox frames", status);
    snprintf(error, error_size, "%s", encoder->error);
    uulan_vt_close(encoder);
    return NULL;
}

static void release_pixel_buffer(void *opaque, uint8_t *data) {
    (void)data;
    CVPixelBufferRelease((CVPixelBufferRef)opaque);
}

int uulan_vt_encode(UulanVTEncoder *encoder, CVPixelBufferRef buffer, int64_t pts,
                    int force_key, const uint8_t **data, int *size, int *key) {
    *data = NULL;
    *size = 0;
    *key = 0;
    if (!buffer || CVPixelBufferGetWidth(buffer) != (size_t)encoder->width ||
        CVPixelBufferGetHeight(buffer) != (size_t)encoder->height)
        return fail(encoder, "invalid input dimensions", AVERROR(EINVAL));
    AVFrame *frame = encoder->frame;
    av_frame_unref(frame);
    av_packet_unref(encoder->packet);
    frame->format = AV_PIX_FMT_VIDEOTOOLBOX;
    frame->width = encoder->width;
    frame->height = encoder->height;
    frame->pts = pts;
    frame->pict_type = force_key ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    frame->color_range = encoder->codec->color_range;
    frame->colorspace = encoder->codec->colorspace;
    frame->color_primaries = encoder->codec->color_primaries;
    frame->color_trc = encoder->codec->color_trc;
    CVPixelBufferRetain(buffer);
    frame->buf[0] = av_buffer_create((uint8_t *)buffer, sizeof(buffer), release_pixel_buffer, buffer, 0);
    if (!frame->buf[0]) {
        CVPixelBufferRelease(buffer);
        return fail(encoder, "retain pixel buffer", AVERROR(ENOMEM));
    }
    frame->data[3] = (uint8_t *)buffer;
    frame->hw_frames_ctx = av_buffer_ref(encoder->frames);
    if (!frame->hw_frames_ctx) return fail(encoder, "reference hardware frames", AVERROR(ENOMEM));
    int status = avcodec_send_frame(encoder->codec, frame);
    av_frame_unref(frame);
    if (status < 0) return fail(encoder, "send frame", status);
    status = avcodec_receive_packet(encoder->codec, encoder->packet);
    if (status == AVERROR(EAGAIN)) return 0;
    if (status < 0) return fail(encoder, "receive packet", status);
    // Desktop references must describe the picture returned by this submission.
    if (encoder->packet->pts != pts)
        return fail(encoder, "unexpected output timestamp", AVERROR_INVALIDDATA);
    *data = encoder->packet->data;
    *size = encoder->packet->size;
    *key = !!(encoder->packet->flags & AV_PKT_FLAG_KEY);
    return 1;
}

const char *uulan_vt_error(const UulanVTEncoder *encoder) {
    return encoder->error;
}
