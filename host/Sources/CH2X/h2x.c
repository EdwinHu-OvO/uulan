#include "h2x.h"

#include <stdlib.h>

#if defined(__aarch64__)
#include <arm_neon.h>
#endif

#if defined(__APPLE__)
#include <TargetConditionals.h>
#include <mach/mach_time.h>
#include <os/workgroup.h>
#include <os/workgroup_interval.h>
#if TARGET_OS_OSX
extern os_workgroup_interval_t AudioWorkIntervalCreate(
    const char *name,
    os_clockid_t clock,
    os_workgroup_attr_t attr);
#endif
#endif

static inline uint8_t clamp_u8_int(int v) {
    if (v < 0) return 0;
    if (v > 255) return 255;
    return (uint8_t)v;
}

/// Portable arithmetic right shift by 1 (matches ARM64 NEON `vshrq_n_s16(..., 1)`).
static inline int ashr1(int d) {
    return (d >= 0) ? (d >> 1) : -((-d + 1) >> 1);
}

static inline void pack_row_interleaved_scalar(
    const uint8_t *ye,
    const uint8_t *yo,
    const uint8_t *uv,
    uint8_t *dy,
    uint8_t *dc,
    int start_k,
    int half_w) {
    for (int k = start_k; k < half_w; k++) {
        uint8_t u = uv[2 * k];
        uint8_t v = uv[2 * k + 1];
        int rx = half_w + k;

        dy[k] = ye[k];
        dc[2 * k] = yo[k];
        dc[2 * k + 1] = u;

        dy[rx] = ye[rx];
        dc[2 * rx] = yo[rx];
        dc[2 * rx + 1] = v;
    }
}

static inline void pack_row_haar_scalar(
    const uint8_t *ye,
    const uint8_t *yo,
    const uint8_t *uv,
    uint8_t *dy,
    uint8_t *dc,
    int start_k,
    int half_w) {
    for (int k = start_k; k < half_w; k++) {
        uint8_t u = uv[2 * k];
        uint8_t v = uv[2 * k + 1];
        int rx = half_w + k;

        int ye_l = ye[k], yo_l = yo[k];
        dy[k] = (uint8_t)((ye_l + yo_l + 1) >> 1);
        dc[2 * k] = clamp_u8_int(128 + ashr1(yo_l - ye_l));
        dc[2 * k + 1] = u;

        int ye_r = ye[rx], yo_r = yo[rx];
        dy[rx] = (uint8_t)((ye_r + yo_r + 1) >> 1);
        dc[2 * rx] = clamp_u8_int(128 + ashr1(yo_r - ye_r));
        dc[2 * rx + 1] = v;
    }
}

static inline void unpack_row_interleaved_scalar(
    const uint8_t *sy,
    const uint8_t *sc,
    uint8_t *ye,
    uint8_t *yo,
    uint8_t *uv,
    int start_k,
    int half_w) {
    for (int k = start_k; k < half_w; k++) {
        int rx = half_w + k;
        ye[k] = sy[k];
        yo[k] = sc[2 * k];
        uv[2 * k] = sc[2 * k + 1];

        ye[rx] = sy[rx];
        yo[rx] = sc[2 * rx];
        uv[2 * k + 1] = sc[2 * rx + 1];
    }
}

static inline void unpack_row_haar_scalar(
    const uint8_t *sy,
    const uint8_t *sc,
    uint8_t *ye,
    uint8_t *yo,
    uint8_t *uv,
    int start_k,
    int half_w) {
    for (int k = start_k; k < half_w; k++) {
        int rx = half_w + k;

        int l_l = sy[k];
        int d_l = (int)sc[2 * k] - 128;
        ye[k] = clamp_u8_int(l_l - d_l);
        yo[k] = clamp_u8_int(l_l + d_l);
        uv[2 * k] = sc[2 * k + 1];

        int l_r = sy[rx];
        int d_r = (int)sc[2 * rx] - 128;
        ye[rx] = clamp_u8_int(l_r - d_r);
        yo[rx] = clamp_u8_int(l_r + d_r);
        uv[2 * k + 1] = sc[2 * rx + 1];
    }
}

#if defined(__aarch64__)
static inline uint8x16_t neon_haar_high(uint8x16_t ye, uint8x16_t yo, int16x8_t v128) {
    int16x8_t ye_lo = vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(ye)));
    int16x8_t yo_lo = vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(yo)));
    int16x8_t ye_hi = vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(ye)));
    int16x8_t yo_hi = vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(yo)));

    int16x8_t h_lo = vaddq_s16(v128, vshrq_n_s16(vsubq_s16(yo_lo, ye_lo), 1));
    int16x8_t h_hi = vaddq_s16(v128, vshrq_n_s16(vsubq_s16(yo_hi, ye_hi), 1));
    return vcombine_u8(vqmovun_s16(h_lo), vqmovun_s16(h_hi));
}

static inline void neon_haar_reconstruct(
    uint8x16_t l_vec,
    uint8x16_t h_vec,
    int16x8_t v128,
    uint8x16_t *ye_out,
    uint8x16_t *yo_out) {
    int16x8_t l_lo = vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(l_vec)));
    int16x8_t l_hi = vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(l_vec)));
    int16x8_t d_lo = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(h_vec))), v128);
    int16x8_t d_hi = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(h_vec))), v128);

    *ye_out = vcombine_u8(vqmovun_s16(vsubq_s16(l_lo, d_lo)), vqmovun_s16(vsubq_s16(l_hi, d_hi)));
    *yo_out = vcombine_u8(vqmovun_s16(vaddq_s16(l_lo, d_lo)), vqmovun_s16(vaddq_s16(l_hi, d_hi)));
}
#endif

static inline bool valid_planes_and_dims(
    const H2XNv12Planes *nv12,
    const H2XBiplanarPlanes *c444,
    int width,
    int height) {
    if (!nv12 || !c444) return false;
    if (!nv12->y || !nv12->uv || !c444->y || !c444->cbcr) return false;
    if (width < 2 || height < 2 || (width & 1) != 0 || (height & 1) != 0) return false;
    if (nv12->y_stride < (size_t)width || nv12->uv_stride < (size_t)width) return false;
    if (c444->y_stride < (size_t)width || c444->cbcr_stride < (size_t)(width * 2)) return false;
    return true;
}

bool h2x_pack_nv12_to_444v(
    const H2XNv12Planes *src,
    const H2XBiplanarPlanes *dst,
    int width,
    int height,
    H2XCLayout layout) {
    if (!valid_planes_and_dims(src, dst, width, height)) {
        return false;
    }
    const int half_h = height >> 1;
    const int half_w = width >> 1;

    if (layout == H2X_LAYOUT_INTERLEAVED) {
        for (int r = 0; r < half_h; r++) {
            const uint8_t *ye = src->y + (size_t)(2 * r) * src->y_stride;
            const uint8_t *yo = src->y + (size_t)(2 * r + 1) * src->y_stride;
            const uint8_t *uv = src->uv + (size_t)r * src->uv_stride;
            uint8_t *dy = dst->y + (size_t)r * dst->y_stride;
            uint8_t *dc = dst->cbcr + (size_t)r * dst->cbcr_stride;
            int k = 0;
#if defined(__aarch64__)
            for (; k + 16 <= half_w; k += 16) {
                uint8x16x2_t uv_pair = vld2q_u8(uv + (size_t)(2 * k));

                uint8x16_t ye_l = vld1q_u8(ye + k);
                uint8x16_t yo_l = vld1q_u8(yo + k);
                vst1q_u8(dy + k, ye_l);
                uint8x16x2_t cbcr_l = { { yo_l, uv_pair.val[0] } };
                vst2q_u8(dc + (size_t)(2 * k), cbcr_l);

                int rx = half_w + k;
                uint8x16_t ye_r = vld1q_u8(ye + rx);
                uint8x16_t yo_r = vld1q_u8(yo + rx);
                vst1q_u8(dy + rx, ye_r);
                uint8x16x2_t cbcr_r = { { yo_r, uv_pair.val[1] } };
                vst2q_u8(dc + (size_t)(2 * rx), cbcr_r);
            }
#endif
            if (k < half_w) {
                pack_row_interleaved_scalar(ye, yo, uv, dy, dc, k, half_w);
            }
        }
        return true;
    }

    if (layout == H2X_LAYOUT_HAAR) {
#if defined(__aarch64__)
        const int16x8_t v128 = vdupq_n_s16(128);
#endif
        for (int r = 0; r < half_h; r++) {
            const uint8_t *ye = src->y + (size_t)(2 * r) * src->y_stride;
            const uint8_t *yo = src->y + (size_t)(2 * r + 1) * src->y_stride;
            const uint8_t *uv = src->uv + (size_t)r * src->uv_stride;
            uint8_t *dy = dst->y + (size_t)r * dst->y_stride;
            uint8_t *dc = dst->cbcr + (size_t)r * dst->cbcr_stride;
            int k = 0;
#if defined(__aarch64__)
            for (; k + 16 <= half_w; k += 16) {
                uint8x16x2_t uv_pair = vld2q_u8(uv + (size_t)(2 * k));

                uint8x16_t ye_l = vld1q_u8(ye + k);
                uint8x16_t yo_l = vld1q_u8(yo + k);
                uint8x16_t l_l = vrhaddq_u8(ye_l, yo_l);
                uint8x16_t h_l = neon_haar_high(ye_l, yo_l, v128);
                vst1q_u8(dy + k, l_l);
                uint8x16x2_t cbcr_l = { { h_l, uv_pair.val[0] } };
                vst2q_u8(dc + (size_t)(2 * k), cbcr_l);

                int rx = half_w + k;
                uint8x16_t ye_r = vld1q_u8(ye + rx);
                uint8x16_t yo_r = vld1q_u8(yo + rx);
                uint8x16_t l_r = vrhaddq_u8(ye_r, yo_r);
                uint8x16_t h_r = neon_haar_high(ye_r, yo_r, v128);
                vst1q_u8(dy + rx, l_r);
                uint8x16x2_t cbcr_r = { { h_r, uv_pair.val[1] } };
                vst2q_u8(dc + (size_t)(2 * rx), cbcr_r);
            }
#endif
            if (k < half_w) {
                pack_row_haar_scalar(ye, yo, uv, dy, dc, k, half_w);
            }
        }
        return true;
    }

    return false;
}

bool h2x_unpack_444v_to_nv12(
    const H2XBiplanarPlanes *src,
    const H2XNv12Planes *dst,
    int width,
    int height,
    H2XCLayout layout) {
    if (!valid_planes_and_dims(dst, src, width, height)) {
        return false;
    }
    const int half_h = height >> 1;
    const int half_w = width >> 1;

    if (layout == H2X_LAYOUT_INTERLEAVED) {
        for (int r = 0; r < half_h; r++) {
            const uint8_t *sy = src->y + (size_t)r * src->y_stride;
            const uint8_t *sc = src->cbcr + (size_t)r * src->cbcr_stride;
            uint8_t *ye = dst->y + (size_t)(2 * r) * dst->y_stride;
            uint8_t *yo = dst->y + (size_t)(2 * r + 1) * dst->y_stride;
            uint8_t *uv = dst->uv + (size_t)r * dst->uv_stride;
            int k = 0;
#if defined(__aarch64__)
            for (; k + 16 <= half_w; k += 16) {
                int rx = half_w + k;
                uint8x16_t ye_l = vld1q_u8(sy + k);
                uint8x16x2_t cbcr_l = vld2q_u8(sc + (size_t)(2 * k));
                vst1q_u8(ye + k, ye_l);
                vst1q_u8(yo + k, cbcr_l.val[0]);

                uint8x16_t ye_r = vld1q_u8(sy + rx);
                uint8x16x2_t cbcr_r = vld2q_u8(sc + (size_t)(2 * rx));
                vst1q_u8(ye + rx, ye_r);
                vst1q_u8(yo + rx, cbcr_r.val[0]);

                uint8x16x2_t uv_pair = { { cbcr_l.val[1], cbcr_r.val[1] } };
                vst2q_u8(uv + (size_t)(2 * k), uv_pair);
            }
#endif
            if (k < half_w) {
                unpack_row_interleaved_scalar(sy, sc, ye, yo, uv, k, half_w);
            }
        }
        return true;
    }

    if (layout == H2X_LAYOUT_HAAR) {
#if defined(__aarch64__)
        const int16x8_t v128 = vdupq_n_s16(128);
#endif
        for (int r = 0; r < half_h; r++) {
            const uint8_t *sy = src->y + (size_t)r * src->y_stride;
            const uint8_t *sc = src->cbcr + (size_t)r * src->cbcr_stride;
            uint8_t *ye = dst->y + (size_t)(2 * r) * dst->y_stride;
            uint8_t *yo = dst->y + (size_t)(2 * r + 1) * dst->y_stride;
            uint8_t *uv = dst->uv + (size_t)r * dst->uv_stride;
            int k = 0;
#if defined(__aarch64__)
            for (; k + 16 <= half_w; k += 16) {
                int rx = half_w + k;
                uint8x16_t l_l = vld1q_u8(sy + k);
                uint8x16x2_t cbcr_l = vld2q_u8(sc + (size_t)(2 * k));
                uint8x16_t ye_l, yo_l;
                neon_haar_reconstruct(l_l, cbcr_l.val[0], v128, &ye_l, &yo_l);
                vst1q_u8(ye + k, ye_l);
                vst1q_u8(yo + k, yo_l);

                uint8x16_t l_r = vld1q_u8(sy + rx);
                uint8x16x2_t cbcr_r = vld2q_u8(sc + (size_t)(2 * rx));
                uint8x16_t ye_r, yo_r;
                neon_haar_reconstruct(l_r, cbcr_r.val[0], v128, &ye_r, &yo_r);
                vst1q_u8(ye + rx, ye_r);
                vst1q_u8(yo + rx, yo_r);

                uint8x16x2_t uv_pair = { { cbcr_l.val[1], cbcr_r.val[1] } };
                vst2q_u8(uv + (size_t)(2 * k), uv_pair);
            }
#endif
            if (k < half_w) {
                unpack_row_haar_scalar(sy, sc, ye, yo, uv, k, half_w);
            }
        }
        return true;
    }

    return false;
}

// ---- Apple Silicon CLPC Workgroup Interval (AudioWorkIntervalCreate) ----

#if defined(__APPLE__) && TARGET_OS_OSX
struct H2XWorkgroup {
    os_workgroup_interval_t wg;
    os_workgroup_join_token_s token;
    mach_timebase_info_data_t tb;
    bool active;
};

static inline uint64_t us_to_mach_ticks(uint64_t us, mach_timebase_info_data_t tb) {
    if (tb.numer == 0) return 0;
    return (uint64_t)(((__uint128_t)us * 1000ULL * tb.denom) / tb.numer);
}

H2XWorkgroup *h2x_workgroup_join(const char *name) {
    const char *label = (name && name[0]) ? name : "h2x.pack";
    os_workgroup_interval_t wg = AudioWorkIntervalCreate(label, OS_CLOCK_MACH_ABSOLUTE_TIME, NULL);
    if (!wg) {
        return NULL;
    }
    H2XWorkgroup *h = (H2XWorkgroup *)calloc(1, sizeof(H2XWorkgroup));
    if (!h) {
        os_release(wg);
        return NULL;
    }
    h->wg = wg;
    mach_timebase_info(&h->tb);
    if (os_workgroup_join(wg, &h->token) != 0) {
        os_release(wg);
        free(h);
        return NULL;
    }
    return h;
}

void h2x_workgroup_begin(H2XWorkgroup *wg, uint64_t budget_us) {
    if (!wg) return;
    if (wg->active) {
        (void)os_workgroup_interval_finish(wg->wg, NULL);
        wg->active = false;
    }
    uint64_t now = mach_absolute_time();
    uint64_t deadline = now + us_to_mach_ticks(budget_us, wg->tb);
    if (os_workgroup_interval_start(wg->wg, now, deadline, NULL) == 0) {
        wg->active = true;
    }
}

void h2x_workgroup_end(H2XWorkgroup *wg) {
    if (!wg || !wg->active) return;
    (void)os_workgroup_interval_finish(wg->wg, NULL);
    wg->active = false;
}

void h2x_workgroup_leave(H2XWorkgroup *wg) {
    if (!wg) return;
    if (wg->active) {
        (void)os_workgroup_interval_finish(wg->wg, NULL);
        wg->active = false;
    }
    os_workgroup_leave(wg->wg, &wg->token);
    os_release(wg->wg);
    free(wg);
}
#else
struct H2XWorkgroup {
    int unused;
};

H2XWorkgroup *h2x_workgroup_join(const char *name) {
    (void)name;
    return NULL;
}

void h2x_workgroup_begin(H2XWorkgroup *wg, uint64_t budget_us) {
    (void)wg;
    (void)budget_us;
}

void h2x_workgroup_end(H2XWorkgroup *wg) {
    (void)wg;
}

void h2x_workgroup_leave(H2XWorkgroup *wg) {
    (void)wg;
}
#endif
