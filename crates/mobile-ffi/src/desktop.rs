//! Strided CoreVideo surfaces bridged to the shared desktop protocol.
use std::borrow::Cow;
use std::time::{Duration, Instant};
use uulan_core::desktop::{self, Update};

fn layout(stride: usize, width: u16, height: u16) -> Option<(usize, usize)> {
    let row = width as usize * 4;
    if row == 0 || height == 0 || stride < row {
        return None;
    }
    let span = stride.checked_mul(height as usize - 1)?.checked_add(row)?;
    (span <= isize::MAX as usize).then_some((row, span))
}

fn packed(
    pixels: &[u8],
    stride: usize,
    row: usize,
    height: usize,
    deadline: Instant,
) -> Option<Cow<'_, [u8]>> {
    if stride == row {
        return Some(Cow::Borrowed(pixels));
    }
    let mut result = Vec::with_capacity(row * height);
    for y in 0..height {
        if Instant::now() >= deadline {
            return None;
        }
        result.extend_from_slice(&pixels[y * stride..y * stride + row]);
    }
    Some(Cow::Owned(result))
}

/// Inputs must remain readable for `stride * (height - 1) + width * 4` bytes.
/// Status 0 requests video fallback, 1 means unchanged, 2 returns an update.
/// Free the returned allocation with uulan_free_bytes.
#[no_mangle]
pub unsafe extern "C" fn uulan_desktop_analyze(
    previous: *const u8,
    previous_stride: usize,
    current: *const u8,
    current_stride: usize,
    width: u16,
    height: u16,
    base: u32,
    budget_us: u32,
    status: *mut u8,
    len: *mut usize,
) -> *mut u8 {
    if status.is_null() || len.is_null() {
        return std::ptr::null_mut();
    }
    *status = 0;
    *len = 0;
    let analyze = || {
        if previous.is_null() || current.is_null() || budget_us == 0 {
            return None;
        }
        let deadline =
            Instant::now() + Duration::from_micros(budget_us as u64).min(desktop::MATCH_BUDGET);
        let (row, previous_len) = layout(previous_stride, width, height)?;
        let (_, current_len) = layout(current_stride, width, height)?;
        let previous = packed(
            std::slice::from_raw_parts(previous, previous_len),
            previous_stride,
            row,
            height as usize,
            deadline,
        )?;
        let current = packed(
            std::slice::from_raw_parts(current, current_len),
            current_stride,
            row,
            height as usize,
            deadline,
        )?;
        let plan = desktop::analyze(&previous, &current, width, height, &[], deadline)?;
        if Instant::now() >= deadline {
            return None;
        }
        if plan.unchanged() {
            *status = 1;
            return None;
        }
        let bytes = plan.encode(base, width, height, &current);
        if Instant::now() >= deadline {
            return None;
        }
        Some(bytes.into_boxed_slice())
    };
    match analyze() {
        Some(bytes) => {
            *status = 2;
            *len = bytes.len();
            Box::into_raw(bytes) as *mut u8
        }
        None => std::ptr::null_mut(),
    }
}

/// Distinct source/destination allocations must be valid for their strided spans.
/// Validation finishes before writing. All moves read the immutable previous surface.
#[no_mangle]
pub unsafe extern "C" fn uulan_desktop_apply(
    data: *const u8,
    len: usize,
    previous: *const u8,
    previous_stride: usize,
    destination: *mut u8,
    destination_stride: usize,
    width: u16,
    height: u16,
    base: u32,
) -> bool {
    let apply = || {
        if data.is_null()
            || previous.is_null()
            || destination.is_null()
            || len > isize::MAX as usize
        {
            return None;
        }
        let update = Update::decode(std::slice::from_raw_parts(data, len))?;
        if (update.base, update.width, update.height) != (base, width, height) {
            return None;
        }
        let (row, source_len) = layout(previous_stride, width, height)?;
        let (_, destination_len) = layout(destination_stride, width, height)?;
        let source_start = previous as usize;
        let destination_start = destination as usize;
        let source_end = source_start.checked_add(source_len)?;
        let destination_end = destination_start.checked_add(destination_len)?;
        let data_start = data as usize;
        let data_end = data_start.checked_add(len)?;
        if (source_start < destination_end && destination_start < source_end)
            || (data_start < destination_end && destination_start < data_end)
        {
            return None;
        }
        let source = std::slice::from_raw_parts(previous, source_len);
        let destination = std::slice::from_raw_parts_mut(destination, destination_len);
        for y in 0..height as usize {
            destination[y * destination_stride..y * destination_stride + row]
                .copy_from_slice(&source[y * previous_stride..y * previous_stride + row]);
        }
        for movement in update.moves {
            let bytes = movement.dst.w as usize * 4;
            for y in 0..movement.dst.h as usize {
                let from =
                    (movement.src_y as usize + y) * previous_stride + movement.src_x as usize * 4;
                let to = (movement.dst.y as usize + y) * destination_stride
                    + movement.dst.x as usize * 4;
                destination[to..to + bytes].copy_from_slice(&source[from..from + bytes]);
            }
        }
        for patch in update.patches {
            let bytes = patch.rect.w as usize * 4;
            for y in 0..patch.rect.h as usize {
                let to =
                    (patch.rect.y as usize + y) * destination_stride + patch.rect.x as usize * 4;
                destination[to..to + bytes]
                    .copy_from_slice(&patch.bgra[y * bytes..(y + 1) * bytes]);
            }
        }
        Some(())
    };
    apply().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use desktop::{Move, Plan, Rect};

    #[test]
    fn padded_surfaces_preserve_move_sources_and_apply_patches() {
        let previous = [
            1u8, 2, 3, 4, 5, 6, 7, 8, 90, 90, 9, 10, 11, 12, 13, 14, 15, 16,
        ];
        let current = [5u8, 6, 7, 8, 1, 2, 3, 4, 9, 10, 11, 12, 30, 31, 32, 33];
        let plan = Plan {
            moves: vec![
                Move {
                    src_x: 1,
                    src_y: 0,
                    dst: Rect {
                        x: 0,
                        y: 0,
                        w: 1,
                        h: 1,
                    },
                },
                Move {
                    src_x: 0,
                    src_y: 0,
                    dst: Rect {
                        x: 1,
                        y: 0,
                        w: 1,
                        h: 1,
                    },
                },
            ],
            dirty: vec![Rect {
                x: 1,
                y: 1,
                w: 1,
                h: 1,
            }],
        };
        let update = plan.encode(7, 2, 2, &current);
        let mut destination = [99u8; 20];
        let apply = |base, output: &mut [u8]| unsafe {
            uulan_desktop_apply(
                update.as_ptr(),
                update.len(),
                previous.as_ptr(),
                10,
                output.as_mut_ptr(),
                12,
                2,
                2,
                base,
            )
        };
        assert!(!apply(6, &mut destination));
        assert_eq!(destination, [99; 20]);
        assert!(apply(7, &mut destination));
        assert_eq!(&destination[..8], &current[..8]);
        assert_eq!(&destination[12..], &current[8..]);
        assert_eq!(&destination[8..12], &[99; 4]);
        assert!(!unsafe {
            uulan_desktop_apply(
                update.as_ptr(),
                update.len(),
                destination.as_ptr(),
                12,
                destination.as_mut_ptr(),
                12,
                2,
                2,
                7,
            )
        });
    }

    #[test]
    fn matched_moves_and_patches_roundtrip_through_ffi() {
        let width = 64usize;
        let height = 64usize;
        let source_stride = width * 4 + 16;
        let target_stride = width * 4 + 32;
        let mut previous = vec![0u8; source_stride * height];
        for y in 0..height {
            for x in 0..width {
                let offset = y * source_stride + x * 4;
                previous[offset..offset + 4].copy_from_slice(&[x as u8, y as u8, 73, 255]);
            }
        }
        let mut current = previous.clone();
        for y in 0..32 {
            let offset = y * source_stride;
            current[offset..offset + 128].copy_from_slice(&previous[offset + 128..offset + 256]);
        }
        current[63 * source_stride + 63 * 4] = 254;
        let mut status = 0;
        let mut len = 0;
        let bytes = unsafe {
            uulan_desktop_analyze(
                previous.as_ptr(),
                source_stride,
                current.as_ptr(),
                source_stride,
                width as u16,
                height as u16,
                42,
                4_000,
                &mut status,
                &mut len,
            )
        };
        assert_eq!(status, 2);
        assert!(!bytes.is_null());
        let encoded = unsafe { std::slice::from_raw_parts(bytes, len) };
        let update = Update::decode(encoded).unwrap();
        assert!(!update.moves.is_empty());
        assert!(!update.patches.is_empty());
        let mut result = vec![99u8; target_stride * height];
        assert!(unsafe {
            uulan_desktop_apply(
                bytes,
                len,
                previous.as_ptr(),
                source_stride,
                result.as_mut_ptr(),
                target_stride,
                width as u16,
                height as u16,
                42,
            )
        });
        unsafe { crate::uulan_free_bytes(bytes, len) };
        for y in 0..height {
            assert_eq!(
                &result[y * target_stride..y * target_stride + width * 4],
                &current[y * source_stride..y * source_stride + width * 4]
            );
            assert!(
                result[y * target_stride + width * 4..(y + 1) * target_stride]
                    .iter()
                    .all(|&b| b == 99)
            );
        }
    }

    #[test]
    fn matching_handles_padding_deadlines_and_invalid_layout() {
        let previous = [1u8; 32 * 32 * 4];
        let padded = [1u8; 32 * (32 * 4 + 8)];
        let mut status = 255;
        let mut len = 99;
        for (stride, budget, expected) in [(136, 4_000, 1), (136, 0, 0), (127, 4_000, 0)] {
            let result = unsafe {
                uulan_desktop_analyze(
                    previous.as_ptr(),
                    128,
                    padded.as_ptr(),
                    stride,
                    32,
                    32,
                    1,
                    budget,
                    &mut status,
                    &mut len,
                )
            };
            assert!(result.is_null());
            assert_eq!(status, expected);
            assert_eq!(len, 0);
        }
    }
}
