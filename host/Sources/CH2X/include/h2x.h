#ifndef H2X_H
#define H2X_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/// Packing layout for H2X (Half-height 2x: `W x H/2` HEVC Main 4:4:4).
typedef enum H2XCLayout {
    /// Mode 1 (Interleaved):
    ///   Plane 0 (Y, W x H/2):           Y_even[r, x]
    ///   Plane 1 (CbCr, 2W x H/2):       Cb = Y_odd[r, x], Cr[0..W/2) = U, Cr[W/2..W) = V
    H2X_LAYOUT_INTERLEAVED = 0,
    /// Vertical Haar (default, ~40-60% lower bitrate on desktop, ~16-24% on games):
    ///   Plane 0 (Y, W x H/2):           L = (Y_even + Y_odd + 1) >> 1
    ///   Plane 1 (CbCr, 2W x H/2):       Cb = clamp(128 + ((Y_odd - Y_even) >> 1)),
    ///                                   Cr[0..W/2) = U, Cr[W/2..W) = V
    H2X_LAYOUT_HAAR = 1,
} H2XCLayout;

/// Bi-planar 4:2:0 NV12 (`420v` / `420f`) full-resolution picture planes (`W x H`).
typedef struct H2XNv12Planes {
    uint8_t *y;
    size_t y_stride;
    uint8_t *uv;
    size_t uv_stride;
} H2XNv12Planes;

/// Bi-planar 4:4:4 (`444v` / `444f`) half-height H2X picture planes (`W x H/2`).
/// Plane 0: Y (1 byte/pixel), Plane 1: interleaved CbCr (2 bytes/pixel).
typedef struct H2XBiplanarPlanes {
    uint8_t *y;
    size_t y_stride;
    uint8_t *cbcr;
    size_t cbcr_stride;
} H2XBiplanarPlanes;

/// Packs full-resolution NV12 (`width x height`) into half-height `444v` (`width x height/2`)
/// using single-thread ARM64 NEON (with scalar fallback on non-ARM64) and 0% GPU.
/// Requires `width >= 2`, `height >= 2`, `(width % 2) == 0`, `(height % 2) == 0`.
/// Returns true on success.
bool h2x_pack_nv12_to_444v(
    const H2XNv12Planes *src,
    const H2XBiplanarPlanes *dst,
    int width,
    int height,
    H2XCLayout layout);

/// Unpacks half-height `444v` (`width x height/2`) back into full-resolution NV12 (`width x height`)
/// using single-thread ARM64 NEON (with scalar fallback on non-ARM64).
/// Requires `width >= 2`, `height >= 2`, `(width % 2) == 0`, `(height % 2) == 0`.
/// Returns true on success.
bool h2x_unpack_444v_to_nv12(
    const H2XBiplanarPlanes *src,
    const H2XNv12Planes *dst,
    int width,
    int height,
    H2XCLayout layout);

/// Opaque real-time workgroup interval handle (macOS `AudioWorkIntervalCreate` +
/// `os_workgroup_interval_*`) that prevents Apple Silicon CLPC from downclocking P-cores
/// and memory bandwidth between short paced packing bursts.
typedef struct H2XWorkgroup H2XWorkgroup;

/// Joins a workgroup interval on the calling thread. Must be used and left on that same thread.
/// Returns NULL if unavailable on the host OS.
H2XWorkgroup *h2x_workgroup_join(const char *name);

/// Marks the start of a burst that must finish within `budget_us` microseconds.
void h2x_workgroup_begin(H2XWorkgroup *wg, uint64_t budget_us);

/// Marks the end of the burst started with `h2x_workgroup_begin`.
void h2x_workgroup_end(H2XWorkgroup *wg);

/// Leaves the workgroup and frees `wg` (NULL-safe). Must be called on the joining thread.
void h2x_workgroup_leave(H2XWorkgroup *wg);

#ifdef __cplusplus
}
#endif

#endif // H2X_H
