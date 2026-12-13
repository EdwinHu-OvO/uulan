//! Strided, locked CoreVideo NV12 inputs. Never retain pointers across the call.
use uulan_core::regions::{analyze, analyze_tiered, inline, pack, span, Nv12, Route, Update};

unsafe fn input<'a>(
    y: *const u8,
    ys: usize,
    uv: *const u8,
    uvs: usize,
    w: u16,
    h: u16,
) -> Option<Nv12<'a>> {
    if y.is_null() || uv.is_null() {
        return None;
    }
    Nv12::new(
        std::slice::from_raw_parts(y, span(w as usize, h as usize, ys)?),
        ys,
        std::slice::from_raw_parts(uv, span(w as usize, h as usize / 2, uvs)?),
        uvs,
        w,
        h,
    )
}

/// Input planes must span every visible row. Do not allocate an output
/// surface until a sized HEVC atlas has actually been selected.
#[no_mangle]
pub unsafe extern "C" fn uulan_region_prepare(
    py: *const u8,
    pys: usize,
    puv: *const u8,
    puvs: usize,
    cy: *const u8,
    cys: usize,
    cuv: *const u8,
    cuvs: usize,
    w: u16,
    h: u16,
    base: u32,
    tiered: bool,
    route: *mut u8,
    size: *mut u32,
    len: *mut usize,
) -> *mut u8 {
    if route.is_null() || size.is_null() || len.is_null() {
        return std::ptr::null_mut();
    }
    *route = 0;
    *size = 0;
    *len = 0;
    let run = || {
        let prev = input(py, pys, puv, puvs, w, h)?;
        let cur = input(cy, cys, cuv, cuvs, w, h)?;
        let plan = if tiered {
            analyze_tiered(prev, cur)?
        } else {
            analyze(prev, cur)?
        };
        if let Some(bytes) = inline(&plan, cur, base) {
            return Some((Route::Inline, bytes));
        }
        if plan.route == Route::Atlas {
            let (aw, ah) = plan.dimensions(w, h)?;
            *size = (aw as u32) << 16 | ah as u32;
        }
        let bytes = if matches!(plan.route, Route::Still | Route::Full) {
            Vec::new()
        } else {
            plan.header(base, w, h)
        };
        Some((plan.route, bytes))
    };
    let Some((kind, bytes)) = run() else {
        return std::ptr::null_mut();
    };
    *route = kind as u8;
    if bytes.is_empty() {
        return std::ptr::null_mut();
    }
    *len = bytes.len();
    Box::into_raw(bytes.into_boxed_slice()) as *mut u8
}

/// Output planes are disjoint from inputs, header and each other. Check the
/// actual CVPixelBuffer dimensions before constructing either writable slice.
#[no_mangle]
pub unsafe extern "C" fn uulan_region_pack(
    bytes: *const u8,
    len: usize,
    base: u32,
    cy: *const u8,
    cys: usize,
    cuv: *const u8,
    cuvs: usize,
    w: u16,
    h: u16,
    ay: *mut u8,
    ays: usize,
    auv: *mut u8,
    auvs: usize,
    aw: u16,
    ah: u16,
) -> bool {
    if bytes.is_null() || len > 18 + 8192 * 12 || ay.is_null() || auv.is_null() {
        return false;
    }
    let run = || {
        let plan = Update::atlas_header(std::slice::from_raw_parts(bytes, len), w, h, base)?;
        if plan.dimensions(w, h)? != (aw, ah) {
            return None;
        }
        let cur = input(cy, cys, cuv, cuvs, w, h)?;
        pack(
            &plan,
            cur,
            std::slice::from_raw_parts_mut(ay, span(aw as usize, ah as usize, ays)?),
            ays,
            std::slice::from_raw_parts_mut(auv, span(aw as usize, ah as usize / 2, auvs)?),
            auvs,
        )
    };
    run().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_selftest_transitions_across_the_ffi() {
        // Same surfaces and displacements as HEVCRegionSelfTest.swift.
        const W: usize = 3840;
        const H: usize = 2160;
        let image = |offset: usize, caret: bool, large: bool| {
            let mut y = vec![0u8; W * H];
            for i in 0..H {
                for j in 0..W {
                    y[i * W + j] = (32 + (j / 3 + i / 5) % 128) as u8;
                }
            }
            let mut s = 11u32;
            for i in 300 + offset..1380 + offset {
                for p in &mut y[i * W + 500 + offset..i * W + 2420 + offset] {
                    s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                    *p = (32 + (s >> 25)) as u8;
                }
            }
            if caret {
                y[8 * W + 5] = 220;
            }
            if large {
                for i in 0..1400 {
                    y[i * W..i * W + 2000].fill(200);
                }
            }
            y
        };
        let uv = vec![128; W * H / 2];
        for tiered in [false, true] {
            let mut prev = image(0, false, false);
            for (offset, caret, large, expected) in [
                (0, false, false, Route::Still),
                (0, true, false, Route::Inline),
                (24, false, false, Route::Atlas),
                (48, false, false, Route::Atlas),
                (72, false, false, Route::Atlas),
                (48, false, false, Route::Atlas),
                (
                    48,
                    false,
                    true,
                    if tiered { Route::Atlas } else { Route::Masked },
                ),
            ] {
                let cur = image(offset, caret, large);
                let (mut kind, mut len, mut size) = (0, 0, 0);
                unsafe {
                    let ptr = uulan_region_prepare(
                        prev.as_ptr(),
                        W,
                        uv.as_ptr(),
                        W,
                        cur.as_ptr(),
                        W,
                        uv.as_ptr(),
                        W,
                        W as u16,
                        H as u16,
                        10,
                        tiered,
                        &mut kind,
                        &mut size,
                        &mut len,
                    );
                    assert_eq!(kind, expected as u8);
                    if expected == Route::Atlas {
                        let (aw, ah) = ((size >> 16) as u16, size as u16);
                        if !tiered {
                            assert_eq!((aw, ah), (1024, 768));
                        } else if !large {
                            assert_eq!((aw, ah), (512, 384));
                        } else {
                            assert_eq!((aw, ah), (2048, 1536));
                        }
                        let mut y = vec![0u8; aw as usize * ah as usize];
                        let mut out_uv = vec![0u8; y.len() / 2];
                        for hh in [ah - 2, ah] {
                            assert_eq!(
                                uulan_region_pack(
                                    ptr,
                                    len,
                                    10,
                                    cur.as_ptr(),
                                    W,
                                    uv.as_ptr(),
                                    W,
                                    W as u16,
                                    H as u16,
                                    y.as_mut_ptr(),
                                    aw as usize,
                                    out_uv.as_mut_ptr(),
                                    aw as usize,
                                    aw,
                                    hh
                                ),
                                hh == ah
                            );
                        }
                    } else {
                        assert_eq!(size, 0);
                    }
                    if expected == Route::Still {
                        assert!(ptr.is_null());
                        continue;
                    }
                    assert!(!ptr.is_null());
                    let mut data = std::slice::from_raw_parts(ptr, len).to_vec();
                    crate::uulan_free_bytes(ptr, len);
                    if expected != Route::Inline {
                        data.extend_from_slice(&[0, 0, 1, 38, 1]);
                    }
                    let update = Update::decode(&data, (W as u32, H as u32), 11).unwrap();
                    assert_eq!(update.plan.tier.is_some(), tiered);
                    if expected == Route::Atlas && !large {
                        assert!(!update.plan.moves.is_empty());
                    }
                }
                prev = cur;
            }
        }
    }
}
