#ifndef UULAN_FFMPEG_CONFIG_H
#define UULAN_FFMPEG_CONFIG_H

#include <libavcodec/avcodec.h>

// Shared by the Windows D3D11 and macOS VideoToolbox hardware backends.
static inline void uulan_ffmpeg_configure(AVCodecContext *codec, int fps, int kbps) {
    codec->time_base = (AVRational){1, 1000000};
    codec->framerate = (AVRational){fps, 1};
    codec->bit_rate = (int64_t)kbps * 1000;
    codec->rc_max_rate = codec->bit_rate;
    codec->rc_buffer_size = 2000000;
    codec->gop_size = 120;
    codec->max_b_frames = 0;
    codec->flags |= AV_CODEC_FLAG_LOW_DELAY;
    codec->color_range = AVCOL_RANGE_MPEG;
    codec->colorspace = AVCOL_SPC_BT709;
    codec->color_primaries = AVCOL_PRI_BT709;
    codec->color_trc = AVCOL_TRC_BT709;
    codec->sample_aspect_ratio = (AVRational){1, 1};
}

#endif
