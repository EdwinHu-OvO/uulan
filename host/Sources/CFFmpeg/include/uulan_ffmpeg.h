#ifndef UULAN_FFMPEG_H
#define UULAN_FFMPEG_H

#include <CoreVideo/CoreVideo.h>
#include <stddef.h>
#include <stdint.h>

typedef struct UulanVTEncoder UulanVTEncoder;

UulanVTEncoder *uulan_vt_create(int width, int height, int fps, int kbps,
                               int hevc, int chroma444, char *error, size_t error_size);
void uulan_vt_close(UulanVTEncoder *encoder);
int uulan_vt_update_rate(UulanVTEncoder *encoder, int fps, int kbps);
// Returns 1 for a packet, 0 for a dropped frame, or a negative FFmpeg error.
// Packet bytes remain valid until the next encode or close.
int uulan_vt_encode(UulanVTEncoder *encoder, CVPixelBufferRef buffer, int64_t pts,
                    int force_key, const uint8_t **data, int *size, int *key);
const char *uulan_vt_error(const UulanVTEncoder *encoder);

#endif
