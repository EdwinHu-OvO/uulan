//! Lossless BGRA rectangle updates. Moves always read the previous surface, so overlapping
//! moves and swaps have the same result on CPU and GPU receivers.

use crate::proto::{Reader, Writer};
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const CAP_DESKTOP: u32 = 1;
pub const VIDEO_DESKTOP: u8 = 1 << 2;
pub const UPDATE_MAGIC: &[u8; 4] = b"UDR1";
pub const FRAME_BUDGET: Duration = Duration::from_nanos(1_000_000_000 / 144);
pub const MATCH_BUDGET: Duration = Duration::from_millis(4);
pub const MAX_RECTS: usize = 4096;
pub const MAX_PATCH_BYTES: usize = 512 * 1024;
const TILE: usize = 32;

#[derive(Default)]
struct Candidates {
    points: [(u16, u16); 4],
    len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub fn valid(self, width: u16, height: u16) -> bool {
        self.w > 0
            && self.h > 0
            && self.x as u32 + self.w as u32 <= width as u32
            && self.y as u32 + self.h as u32 <= height as u32
    }

    pub(crate) fn write(self, w: &mut Writer) {
        w.u16(self.x).u16(self.y).u16(self.w).u16(self.h);
    }

    pub(crate) fn read(r: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            x: r.u16()?,
            y: r.u16()?,
            w: r.u16()?,
            h: r.u16()?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Move {
    pub src_x: u16,
    pub src_y: u16,
    pub dst: Rect,
}

#[derive(Debug)]
pub struct Patch<'a> {
    pub rect: Rect,
    pub bgra: &'a [u8],
}

#[derive(Debug)]
pub struct Update<'a> {
    pub base: u32,
    pub width: u16,
    pub height: u16,
    pub moves: Vec<Move>,
    pub patches: Vec<Patch<'a>>,
}

impl<'a> Update<'a> {
    pub fn decode(data: &'a [u8]) -> Option<Self> {
        let mut r = Reader::new(data);
        if r.bytes(4)? != UPDATE_MAGIC {
            return None;
        }
        if r.u8()? != 1 {
            return None;
        }
        let (base, width, height) = (r.u32()?, r.u16()?, r.u16()?);
        let (nm, np) = (r.u16()? as usize, r.u16()? as usize);
        if width == 0
            || height == 0
            || nm + np > MAX_RECTS
            || data.len() > MAX_PATCH_BYTES + MAX_RECTS * 12 + 17
        {
            return None;
        }
        let mut moves = Vec::with_capacity(nm);
        for _ in 0..nm {
            let m = Move {
                src_x: r.u16()?,
                src_y: r.u16()?,
                dst: Rect::read(&mut r)?,
            };
            let src = Rect {
                x: m.src_x,
                y: m.src_y,
                ..m.dst
            };
            if !m.dst.valid(width, height) || !src.valid(width, height) {
                return None;
            }
            moves.push(m);
        }
        let mut patches = Vec::with_capacity(np);
        let mut bytes = 0usize;
        for _ in 0..np {
            let rect = Rect::read(&mut r)?;
            if !rect.valid(width, height) {
                return None;
            }
            let len = (rect.w as usize)
                .checked_mul(rect.h as usize)?
                .checked_mul(4)?;
            bytes = bytes.checked_add(len)?;
            if bytes > MAX_PATCH_BYTES {
                return None;
            }
            patches.push(Patch {
                rect,
                bgra: r.bytes(len)?,
            });
        }
        if !r.rest().is_empty() {
            return None;
        }
        Some(Self {
            base,
            width,
            height,
            moves,
            patches,
        })
    }
}

/// A plan borrows the current capture until it is serialized. No pixels are committed by
/// analysis. The sender commits its reference only after enqueueing this exact update.
pub struct Plan {
    pub moves: Vec<Move>,
    pub dirty: Vec<Rect>,
}

impl Plan {
    fn push_move(&mut self, m: Move) {
        if let Some(last) = self.moves.last_mut().filter(|last| {
            last.dst.y == m.dst.y
                && last.dst.h == m.dst.h
                && last.dst.x as u32 + last.dst.w as u32 == m.dst.x as u32
                && last.src_y == m.src_y
                && last.src_x as u32 + last.dst.w as u32 == m.src_x as u32
        }) {
            last.dst.w += m.dst.w;
        } else {
            self.moves.push(m);
        }
    }

    fn push_dirty(&mut self, r: Rect) {
        if let Some(last) = self.dirty.last_mut().filter(|last| {
            last.y == r.y && last.h == r.h && last.x as u32 + last.w as u32 == r.x as u32
        }) {
            last.w += r.w;
        } else {
            self.dirty.push(r);
        }
    }

    fn push_gaps(&mut self, outer: Rect, inner: Rect) -> usize {
        let mut bytes = 0;
        for gap in [
            Rect {
                h: inner.y - outer.y,
                ..outer
            },
            Rect {
                y: inner.y + inner.h,
                h: outer.y + outer.h - inner.y - inner.h,
                ..outer
            },
            Rect {
                x: outer.x,
                y: inner.y,
                w: inner.x - outer.x,
                h: inner.h,
            },
            Rect {
                x: inner.x + inner.w,
                y: inner.y,
                w: outer.x + outer.w - inner.x - inner.w,
                h: inner.h,
            },
        ]
        .into_iter()
        .filter(|gap| gap.w > 0 && gap.h > 0)
        {
            bytes += gap.w as usize * gap.h as usize * 4;
            self.push_dirty(gap);
        }
        bytes
    }

    pub fn unchanged(&self) -> bool {
        self.moves.is_empty() && self.dirty.is_empty()
    }

    pub fn encode(&self, base: u32, width: u16, height: u16, bgra: &[u8]) -> Vec<u8> {
        let mut w = Writer::with_capacity(
            17 + self.moves.len() * 12
                + self
                    .dirty
                    .iter()
                    .map(|r| 8 + r.w as usize * r.h as usize * 4)
                    .sum::<usize>(),
        );
        w.bytes(UPDATE_MAGIC)
            .u8(1)
            .u32(base)
            .u16(width)
            .u16(height)
            .u16(self.moves.len() as u16)
            .u16(self.dirty.len() as u16);
        for m in &self.moves {
            w.u16(m.src_x).u16(m.src_y);
            m.dst.write(&mut w);
        }
        for &r in &self.dirty {
            r.write(&mut w);
            for y in r.y as usize..r.y as usize + r.h as usize {
                let start = (y * width as usize + r.x as usize) * 4;
                w.bytes(&bgra[start..start + r.w as usize * 4]);
            }
        }
        w.0
    }
}

/// Sample hashes select candidates only. Every retained region is compared byte for byte.
fn signature(p: &[u8], width: usize, r: Rect) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for (x, y) in [
        (0, 0),
        (r.w as usize / 2, 0),
        (0, r.h as usize / 2),
        (r.w as usize - 1, r.h as usize - 1),
    ] {
        let i = ((r.y as usize + y) * width + r.x as usize + x) * 4;
        hash = (hash ^ u32::from_le_bytes(p[i..i + 4].try_into().unwrap()) as u64)
            .wrapping_mul(0x100000001b3);
    }
    hash ^ ((r.w as u64) << 48) ^ ((r.h as u64) << 32)
}

fn equal(a: &[u8], b: &[u8], width: usize, dst: Rect, sx: usize, sy: usize) -> bool {
    (0..dst.h as usize).all(|y| {
        let ai = ((dst.y as usize + y) * width + dst.x as usize) * 4;
        let bi = ((sy + y) * width + sx) * 4;
        a[ai..ai + dst.w as usize * 4] == b[bi..bi + dst.w as usize * 4]
    })
}

// A scroll can expose only part of a boundary tile. Keep the in-bounds portion as a move.
fn clipped_move(
    previous: &[u8],
    current: &[u8],
    width: usize,
    height: usize,
    r: Rect,
    dx: i32,
    dy: i32,
) -> Option<Move> {
    let (dx, dy) = (dx as i64, dy as i64);
    let x = (r.x as i64).max(-dx);
    let y = (r.y as i64).max(-dy);
    let right = (r.x as i64 + r.w as i64).min(width as i64 - dx);
    let bottom = (r.y as i64 + r.h as i64).min(height as i64 - dy);
    if right <= x || bottom <= y {
        return None;
    }
    let dst = Rect {
        x: x as u16,
        y: y as u16,
        w: (right - x) as u16,
        h: (bottom - y) as u16,
    };
    if dst == r
        || !equal(
            current,
            previous,
            width,
            dst,
            (x + dx) as usize,
            (y + dy) as usize,
        )
    {
        return None;
    }
    Some(Move {
        src_x: (x + dx) as u16,
        src_y: (y + dy) as u16,
        dst,
    })
}

// Discover small horizontal/vertical scrolling even when capture metadata has been coalesced.
fn scroll_source(
    previous: &[u8],
    current: &[u8],
    width: usize,
    height: usize,
    r: Rect,
    deadline: Instant,
) -> Option<(u16, u16)> {
    let hash = signature(current, width, r);
    for distance in 1..=128i32 {
        if Instant::now() >= deadline {
            return None;
        }
        for (dx, dy) in [(0, distance), (0, -distance), (distance, 0), (-distance, 0)] {
            let (x, y) = (r.x as i32 + dx, r.y as i32 + dy);
            if x < 0
                || y < 0
                || x as usize + r.w as usize > width
                || y as usize + r.h as usize > height
            {
                continue;
            }
            let src = Rect {
                x: x as u16,
                y: y as u16,
                ..r
            };
            if signature(previous, width, src) == hash
                && equal(current, previous, width, r, x as usize, y as usize)
            {
                return Some((x as u16, y as u16));
            }
        }
    }
    None
}

/// Bounded tile matching plus capture-provided displacement candidates (including non-tile
/// aligned window moves and scrolling). Returning None asks the sender to encode a full frame.
pub fn analyze(
    previous: &[u8],
    current: &[u8],
    width: u16,
    height: u16,
    hints: &[(i32, i32)],
    deadline: Instant,
) -> Option<Plan> {
    let (w, h) = (width as usize, height as usize);
    let bytes = w.checked_mul(h)?.checked_mul(4)?;
    if w == 0 || h == 0 || previous.len() != bytes || current.len() != previous.len() {
        return None;
    }
    // Whole-screen scrolling is checked in contiguous scanlines to avoid thousands of small
    // strided comparisons. Capture hints are candidates and still require exact verification.
    for &(dx, dy) in hints.iter().take(4) {
        if (dx, dy) == (0, 0) {
            continue;
        }
        let (dx, dy) = (dx as i64, dy as i64);
        let (x, y) = (0.max(-dx), 0.max(-dy));
        let (right, bottom) = ((w as i64).min(w as i64 - dx), (h as i64).min(h as i64 - dy));
        if right <= x || bottom <= y {
            continue;
        }
        let center = Rect {
            x: x as u16,
            y: y as u16,
            w: (right - x) as u16,
            h: (bottom - y) as u16,
        };
        if (w * h - center.w as usize * center.h as usize) * 4 > MAX_PATCH_BYTES {
            continue;
        }
        let mut matches = true;
        for row in y..bottom {
            if Instant::now() >= deadline {
                return None;
            }
            let dst = Rect {
                y: row as u16,
                h: 1,
                ..center
            };
            if !equal(
                current,
                previous,
                w,
                dst,
                (x + dx) as usize,
                (row + dy) as usize,
            ) {
                matches = false;
                break;
            }
        }
        if matches {
            let mut plan = Plan {
                moves: vec![Move {
                    src_x: (x + dx) as u16,
                    src_y: (y + dy) as u16,
                    dst: center,
                }],
                dirty: Vec::new(),
            };
            plan.push_gaps(
                Rect {
                    x: 0,
                    y: 0,
                    w: width,
                    h: height,
                },
                center,
            );
            return Some(plan);
        }
    }
    let mut index: HashMap<u64, Candidates> =
        HashMap::with_capacity(w.div_ceil(TILE) * h.div_ceil(TILE));
    for y in (0..h).step_by(TILE) {
        if Instant::now() >= deadline {
            return None;
        }
        for x in (0..w).step_by(TILE) {
            let r = Rect {
                x: x as u16,
                y: y as u16,
                w: TILE.min(w - x) as u16,
                h: TILE.min(h - y) as u16,
            };
            let bucket = index.entry(signature(previous, w, r)).or_default();
            if bucket.len < bucket.points.len() {
                bucket.points[bucket.len] = (r.x, r.y);
                bucket.len += 1;
            }
        }
    }
    let mut plan = Plan {
        moves: Vec::new(),
        dirty: Vec::new(),
    };
    let mut patch_bytes = 0;
    let mut displacement = None;
    let mut searches = 0;
    for y in (0..h).step_by(TILE) {
        let band_start = y * w * 4;
        let band_end = (y + TILE.min(h - y)) * w * 4;
        if Instant::now() >= deadline {
            return None;
        }
        if current[band_start..band_end] == previous[band_start..band_end] {
            continue;
        }
        let mut searched_row = false;
        for x in (0..w).step_by(TILE) {
            if Instant::now() >= deadline {
                return None;
            }
            let r = Rect {
                x: x as u16,
                y: y as u16,
                w: TILE.min(w - x) as u16,
                h: TILE.min(h - y) as u16,
            };
            if equal(current, previous, w, r, x, y) {
                continue;
            }
            let shifted = displacement
                .into_iter()
                .chain(hints.iter().copied().take(16))
                .find_map(|(dx, dy)| {
                    let (sx, sy) = (x as i64 + dx as i64, y as i64 + dy as i64);
                    (sx >= 0
                        && sy >= 0
                        && sx as usize + r.w as usize <= w
                        && sy as usize + r.h as usize <= h
                        && equal(current, previous, w, r, sx as usize, sy as usize))
                    .then_some((sx as u16, sy as u16))
                });
            let source = shifted
                .or_else(|| {
                    let candidates = index.get(&signature(current, w, r))?;
                    candidates.points[..candidates.len]
                        .iter()
                        .copied()
                        .find(|&(sx, sy)| {
                            sx as usize + r.w as usize <= w
                                && sy as usize + r.h as usize <= h
                                && equal(current, previous, w, r, sx as usize, sy as usize)
                        })
                })
                .or_else(|| {
                    if displacement.is_some()
                        || searched_row
                        || searches >= 4
                        || (x == 0 && w > TILE)
                        || (y == 0 && h > TILE)
                    {
                        return None;
                    }
                    searched_row = true;
                    searches += 1;
                    scroll_source(previous, current, w, h, r, deadline)
                });
            if let Some((sx, sy)) = source {
                displacement = Some((sx as i32 - x as i32, sy as i32 - y as i32));
                plan.push_move(Move {
                    src_x: sx,
                    src_y: sy,
                    dst: r,
                });
            } else if let Some(m) = displacement
                .into_iter()
                .chain(hints.iter().copied().take(16))
                .find_map(|(dx, dy)| clipped_move(previous, current, w, h, r, dx, dy))
            {
                let center = m.dst;
                plan.push_move(m);
                patch_bytes += plan.push_gaps(r, center);
            } else {
                patch_bytes += r.w as usize * r.h as usize * 4;
                plan.push_dirty(r);
            }
            if patch_bytes > MAX_PATCH_BYTES || plan.moves.len() + plan.dirty.len() > MAX_RECTS {
                return None;
            }
        }
    }
    Some(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u16, height: u16) -> Vec<u8> {
        let mut seed = 17u32;
        (0..width as usize * height as usize * 4)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            })
            .collect()
    }

    fn copy_rect(source: &[u8], target: &mut [u8], width: u16, m: Move) {
        let stride = width as usize * 4;
        let bytes = m.dst.w as usize * 4;
        for y in 0..m.dst.h as usize {
            let from = (m.src_y as usize + y) * stride + m.src_x as usize * 4;
            let to = (m.dst.y as usize + y) * stride + m.dst.x as usize * 4;
            target[to..to + bytes].copy_from_slice(&source[from..from + bytes]);
        }
    }

    fn reconstruct(previous: &[u8], update: &Update<'_>) -> Vec<u8> {
        let mut output = previous.to_vec();
        for &m in &update.moves {
            copy_rect(previous, &mut output, update.width, m);
        }
        for p in &update.patches {
            for y in 0..p.rect.h as usize {
                let row = p.rect.w as usize * 4;
                let to = ((p.rect.y as usize + y) * update.width as usize + p.rect.x as usize) * 4;
                output[to..to + row].copy_from_slice(&p.bgra[y * row..(y + 1) * row]);
            }
        }
        output
    }

    fn round_trip(
        previous: &[u8],
        current: &[u8],
        width: u16,
        height: u16,
        hints: &[(i32, i32)],
    ) -> Plan {
        let plan = analyze(
            previous,
            current,
            width,
            height,
            hints,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        let payload = plan.encode(42, width, height, current);
        let update = Update::decode(&payload).unwrap();
        assert_eq!(update.base, 42);
        assert_eq!(reconstruct(previous, &update), current);
        plan
    }

    #[test]
    fn unchanged_and_partial_edge_tiles() {
        let previous = image(97, 71);
        assert!(round_trip(&previous, &previous, 97, 71, &[]).unchanged());
        let mut current = previous.clone();
        *current.last_mut().unwrap() ^= 1;
        let plan = round_trip(&previous, &current, 97, 71, &[]);
        assert_eq!(
            plan.dirty,
            [Rect {
                x: 96,
                y: 64,
                w: 1,
                h: 7
            }]
        );
    }

    #[test]
    fn overlapping_scroll_and_dirty_exposure() {
        let previous = image(192, 128);
        let mut current = previous.clone();
        copy_rect(
            &previous,
            &mut current,
            192,
            Move {
                src_x: 0,
                src_y: 17,
                dst: Rect {
                    x: 0,
                    y: 0,
                    w: 192,
                    h: 111,
                },
            },
        );
        current[192 * 111 * 4..].fill(0xff);
        let plan = round_trip(&previous, &current, 192, 128, &[(0, 17)]);
        assert!(!plan.moves.is_empty());
        assert!(
            plan.dirty
                .iter()
                .map(|r| r.w as usize * r.h as usize)
                .sum::<usize>()
                <= 192 * 17
        );
    }

    #[test]
    fn nonaligned_scrolling_is_discovered_without_metadata() {
        for (dx, dy) in [(0, 17), (0, -17), (17, 0), (-17, 0)] {
            let previous = image(192, 128);
            let mut current = vec![0xff; previous.len()];
            let x = 0.max(-dx) as u16;
            let y = 0.max(-dy) as u16;
            let right = 192.min(192 - dx) as u16;
            let bottom = 128.min(128 - dy) as u16;
            copy_rect(
                &previous,
                &mut current,
                192,
                Move {
                    src_x: (x as i32 + dx) as u16,
                    src_y: (y as i32 + dy) as u16,
                    dst: Rect {
                        x,
                        y,
                        w: right - x,
                        h: bottom - y,
                    },
                },
            );
            let plan = round_trip(&previous, &current, 192, 128, &[]);
            assert!(!plan.moves.is_empty(), "displacement {dx},{dy}");
        }
    }

    #[test]
    fn clipped_diagonal_moves_reconstruct_all_exposed_edges() {
        for (dx, dy) in [(17, 11), (-17, 11), (17, -11), (-17, -11)] {
            let previous = image(97, 71);
            let mut current = vec![0xff; previous.len()];
            let x = 0.max(-dx) as u16;
            let y = 0.max(-dy) as u16;
            let right = 97.min(97 - dx) as u16;
            let bottom = 71.min(71 - dy) as u16;
            copy_rect(
                &previous,
                &mut current,
                97,
                Move {
                    src_x: (x as i32 + dx) as u16,
                    src_y: (y as i32 + dy) as u16,
                    dst: Rect {
                        x,
                        y,
                        w: right - x,
                        h: bottom - y,
                    },
                },
            );
            let plan = round_trip(
                &previous,
                &current,
                97,
                71,
                &[(i32::MAX, i32::MIN), (dx, dy)],
            );
            assert!(!plan.moves.is_empty());
        }
    }

    #[test]
    fn tile_search_finds_moves_without_capture_hints() {
        let previous = image(256, 128);
        let mut current = previous.clone();
        copy_rect(
            &previous,
            &mut current,
            256,
            Move {
                src_x: 32,
                src_y: 0,
                dst: Rect {
                    x: 64,
                    y: 64,
                    w: 128,
                    h: 64,
                },
            },
        );
        let plan = round_trip(&previous, &current, 256, 128, &[]);
        assert!(plan.dirty.is_empty());
        assert_eq!(plan.moves.len(), 2);
    }

    #[test]
    fn moves_read_a_snapshot_during_swaps() {
        let previous = image(128, 64);
        let mut current = previous.clone();
        for (src_x, x) in [(0, 64), (64, 0)] {
            copy_rect(
                &previous,
                &mut current,
                128,
                Move {
                    src_x,
                    src_y: 0,
                    dst: Rect {
                        x,
                        y: 0,
                        w: 64,
                        h: 64,
                    },
                },
            );
        }
        let plan = round_trip(&previous, &current, 128, 64, &[]);
        assert!(!plan.moves.is_empty());
        assert!(plan.dirty.is_empty());
    }

    #[test]
    fn sampled_hash_collision_still_compares_every_pixel() {
        let previous = vec![0; 64 * 32 * 4];
        let mut current = previous.clone();
        current[(5 * 64 + 38) * 4] = 1;
        let plan = round_trip(&previous, &current, 64, 32, &[]);
        assert_eq!(
            plan.dirty,
            [Rect {
                x: 32,
                y: 0,
                w: 32,
                h: 32
            }]
        );
    }

    #[test]
    fn malformed_updates_are_rejected() {
        let previous = image(64, 64);
        let mut current = previous.clone();
        current[0] ^= 1;
        let plan = round_trip(&previous, &current, 64, 64, &[]);
        let payload = plan.encode(1, 64, 64, &current);
        for end in 0..payload.len() {
            assert!(Update::decode(&payload[..end]).is_none());
        }
        let mut invalid = payload.clone();
        invalid.push(0);
        assert!(Update::decode(&invalid).is_none());
        for (offset, bytes) in [
            (4, vec![2]),
            (9, vec![0, 0]),
            (13, vec![0xff, 0xff]),
            (17, vec![64, 0]),
        ] {
            let mut invalid = payload.clone();
            invalid[offset..offset + bytes.len()].copy_from_slice(&bytes);
            assert!(Update::decode(&invalid).is_none());
        }
        let plan = Plan {
            moves: vec![Move {
                src_x: 64,
                src_y: 0,
                dst: Rect {
                    x: 0,
                    y: 0,
                    w: 32,
                    h: 32,
                },
            }],
            dirty: vec![],
        };
        assert!(Update::decode(&plan.encode(1, 64, 64, &current)).is_none());
    }

    #[test]
    fn deadline_size_and_patch_limits_fall_back() {
        let previous = image(512, 512);
        let current = vec![0xff; previous.len()];
        assert!(analyze(&previous, &current, 512, 512, &[], Instant::now()).is_none());
        assert!(analyze(
            &previous,
            &current,
            512,
            512,
            &[],
            Instant::now() + Duration::from_secs(1)
        )
        .is_none());
        assert!(analyze(
            &previous[..10],
            &current,
            512,
            512,
            &[],
            Instant::now() + Duration::from_secs(1)
        )
        .is_none());
        assert!(analyze(&[], &[], 0, 0, &[], Instant::now() + Duration::from_secs(1)).is_none());
    }

    #[test]
    #[ignore = "release-mode latency benchmark"]
    fn latency_benchmark() {
        for (width, height) in [(1920, 1080), (2560, 1440), (3840, 2160)] {
            let previous = image(width, height);
            let mut scroll = previous.clone();
            copy_rect(
                &previous,
                &mut scroll,
                width,
                Move {
                    src_x: 0,
                    src_y: 17,
                    dst: Rect {
                        x: 0,
                        y: 0,
                        w: width,
                        h: height - 17,
                    },
                },
            );
            scroll[width as usize * (height as usize - 17) * 4..].fill(0);
            let mut dirty = previous.clone();
            dirty[..128 * 4].fill(0);
            let changed = vec![0; previous.len()];
            for (name, current, hints) in [
                ("static", &previous, &[][..]),
                ("dirty", &dirty, &[][..]),
                ("scroll", &scroll, &[(0, 17)][..]),
                ("full-change", &changed, &[][..]),
            ] {
                let mut timings = Vec::new();
                let mut fallbacks = 0;
                let mut bytes = 0;
                for _ in 0..120 {
                    let start = Instant::now();
                    let plan = analyze(
                        std::hint::black_box(&previous),
                        std::hint::black_box(current),
                        width,
                        height,
                        hints,
                        start + MATCH_BUDGET,
                    );
                    if let Some(plan) = plan {
                        bytes = std::hint::black_box(plan.encode(1, width, height, current)).len();
                    } else {
                        fallbacks += 1;
                    }
                    timings.push(start.elapsed().as_secs_f64() * 1000.0);
                }
                timings.sort_by(f64::total_cmp);
                println!("{width}x{height} {name}: p50={:.3}ms p95={:.3}ms max={:.3}ms fallback={fallbacks}/120 bytes={bytes}", timings[60], timings[114], timings[119]);
            }
        }
    }
}
