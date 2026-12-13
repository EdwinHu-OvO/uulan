use super::*;

const W: usize = 1920;
const H: usize = 1080;

struct Image {
    y: Vec<u8>,
    uv: Vec<u8>,
}

impl Image {
    fn new() -> Self {
        let y = (0..W * H).map(|i| (32 + (i % W / 3 + i / W / 5) % 128) as u8).collect();
        Image { y, uv: vec![128; W * H / 2] }
    }

    /// Noise (nothing to predict, nothing that moved) in a `w`×`h` box at (`x`, `y`).
    fn noise(&mut self, x: usize, y: usize, w: usize, h: usize, seed: u32) {
        let mut s = seed;
        for row in y..y + h {
            for col in x..x + w {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                self.y[row * W + col] = 32 + (s >> 25) as u8;
            }
        }
    }

    fn view(&self) -> Nv12<'_> {
        Nv12::new(&self.y, W, &self.uv, W, W as u16, H as u16).unwrap()
    }
}

fn encode(step: Step) -> Job {
    match step {
        Step::Encode(j) => j,
        other => panic!("expected an encode, got {other:?}"),
    }
}

#[test]
fn starts_with_a_full_idr_and_then_sends_only_changes() {
    let mut c = RegionCoder::new(W as u16, H as u16, true);
    let a = Image::new();
    let job = encode(c.plan(None, a.view(), false, 80_000, 0));
    assert_eq!((job.atlas, job.key, job.kbps), (None, true, 80_000));
    // An IDR was due: a P picture doesn't do.
    assert!(c.finish(job, &[0, 0, 1, 2], false).is_none());
    let job = encode(c.plan(None, a.view(), false, 80_000, 0));
    let p = c.finish(job, &[0, 0, 1, 2], true).unwrap();
    assert_eq!(p, Packet { data: vec![0, 0, 1, 2], key: true, region: false });
    c.commit(1);

    assert_eq!(c.plan(Some(a.view()), a.view(), false, 80_000, 0), Step::Still);

    let mut b = Image::new();
    b.noise(300, 200, 400, 300, 7);
    let job = encode(c.plan(Some(a.view()), b.view(), false, 80_000, 0));
    let size = job.atlas.expect("an atlas picture");
    assert!(job.key && job.close.is_empty());
    assert!(job.kbps >= ATLAS_MIN_KBPS && job.kbps < 80_000);
    let (aw, ah) = (size.0 as usize, size.1 as usize);
    let (mut y, mut uv) = (vec![0; aw * ah], vec![0; aw * ah / 2]);
    assert!(c.pack(&job, b.view(), &mut y, aw, &mut uv, aw));
    // The changed pixels are in the atlas.
    assert!(y.windows(16).any(|w| w == &b.y[200 * W + 300..200 * W + 316]));
    let Packet { data, key, region } = c.finish(job, &[0, 0, 0, 1, 9], true).unwrap();
    assert!(!key && region);
    assert_eq!(&data[..4], b"UHR2");
    assert_eq!(u32::from_le_bytes(data[4..8].try_into().unwrap()), 1);
    assert_eq!((data[16], data[17] & 1), (Route::Atlas as u8, 1));
    assert!(data.ends_with(&[0, 0, 0, 1, 9]));
    let update = regions::Update::decode(&data, (W as u32, H as u32), 2).unwrap();
    assert!(update.intra && update.plan.route == Route::Atlas);
    c.commit(2);

    // The same atlas size again: no IDR.
    let mut d = Image::new();
    d.noise(300, 200, 400, 300, 8);
    let job = encode(c.plan(Some(b.view()), d.view(), false, 80_000, 0));
    assert_eq!((job.atlas, job.key), (Some(size), false));
    let s = c.take_stats();
    assert_eq!((s.packets[Route::Full as usize], s.packets[Route::Still as usize], s.packets[Route::Atlas as usize]), (1, 1, 1));
    assert!(s.summary().starts_with("full 1/1KB still 1 moves 0 atlas 1/"), "{}", s.summary());
}

#[test]
fn a_keyframe_request_and_a_failed_encoder_start_over() {
    let mut c = RegionCoder::new(W as u16, H as u16, true);
    let a = Image::new();
    let job = encode(c.plan(None, a.view(), false, 80_000, 0));
    c.finish(job, &[0, 0, 1], true).unwrap();
    c.commit(1);
    let mut b = Image::new();
    b.noise(0, 0, 400, 300, 1);
    let job = encode(c.plan(Some(a.view()), b.view(), true, 80_000, 0));
    assert_eq!((job.atlas, job.key, job.plan.is_none()), (None, true, true));
    c.finish(job, &[0, 0, 1], true).unwrap();
    c.commit(2);

    // Atlas encoder failed: its next picture is an IDR again.
    let job = encode(c.plan(Some(a.view()), b.view(), false, 80_000, 0));
    let size = job.atlas.unwrap();
    c.failed(&job);
    let job = encode(c.plan(Some(a.view()), b.view(), false, 80_000, 0));
    assert_eq!((job.atlas, job.key), (Some(size), true));
}

#[test]
fn an_atlas_that_cannot_open_goes_masked_and_waits() {
    let mut c = RegionCoder::new(W as u16, H as u16, true);
    let a = Image::new();
    let job = encode(c.plan(None, a.view(), false, 80_000, 0));
    c.finish(job, &[0, 0, 1], true).unwrap();
    c.commit(1);
    let mut b = Image::new();
    b.noise(64, 64, 500, 400, 3);
    let mut job = encode(c.plan(Some(a.view()), b.view(), false, 80_000, 10));
    assert!(job.atlas.is_some());
    c.unavailable(&mut job, 10);
    assert_eq!((job.atlas, job.key, job.kbps), (None, false, 80_000));
    let Packet { data, key, region } = c.finish(job, &[0, 0, 1, 5], false).unwrap();
    assert!(!key && region);
    let update = regions::Update::decode(&data, (W as u32, H as u32), 2).unwrap();
    assert_eq!(update.plan.route, Route::Masked);
    assert!(update.plan.copies.iter().all(|m| (m.src_x, m.src_y) == (m.dst.x, m.dst.y)));
    // Still waiting: masked again, without trying the encoder.
    let job = encode(c.plan(Some(a.view()), b.view(), false, 80_000, 1_000_000));
    assert_eq!(job.atlas, None);
    let job = encode(c.plan(Some(a.view()), b.view(), false, 80_000, 10 + RETRY_US + 1));
    assert!(job.atlas.is_some());
}

#[test]
fn at_most_three_atlas_encoders_least_recently_used_closed() {
    let mut c = RegionCoder::new(W as u16, H as u16, true);
    let a = Image::new();
    let job = encode(c.plan(None, a.view(), false, 80_000, 0));
    c.finish(job, &[0, 0, 1], true).unwrap();
    c.commit(1);
    let mut sizes = Vec::new();
    for (i, (w, h)) in [(200, 150), (400, 300), (700, 450), (1000, 700)].into_iter().enumerate() {
        let mut b = Image::new();
        b.noise(0, 0, w, h, i as u32);
        let job = encode(c.plan(Some(a.view()), b.view(), false, 80_000, 0));
        let size = job.atlas.unwrap();
        assert!(!sizes.contains(&size));
        if i == 3 {
            assert_eq!(job.close, vec![sizes[0]]);
        } else {
            assert!(job.close.is_empty());
        }
        sizes.push(size);
        c.finish(job, &[0, 0, 1], true).unwrap();
    }
}

#[test]
fn atlas_bitrate_follows_its_area() {
    assert_eq!(atlas_kbps(80_000, (256, 192), (3840, 2160)), ATLAS_MIN_KBPS);
    assert_eq!(atlas_kbps(80_000, (1024, 768), (3840, 2160)), (80_000u64 * 1024 * 768 * 2 / (3840 * 2160)) as u32);
    assert_eq!(atlas_kbps(3_000, (2560, 2048), (3840, 2160)), 3_000);
}

/// A coder past its first IDR (base frame 1), and the atlas size `b` needs against `a` there.
fn started(a: &Image) -> RegionCoder {
    let mut c = RegionCoder::new(W as u16, H as u16, true);
    let job = encode(c.plan(None, a.view(), false, 80_000, 0));
    c.finish(job, &[0, 0, 1], true).unwrap();
    c.commit(1);
    c
}

fn needs(a: &Image, b: &Image) -> (u16, u16) {
    encode(started(a).plan(Some(a.view()), b.view(), false, 80_000, 0)).atlas.unwrap()
}

#[test]
fn an_open_atlas_one_size_up_takes_a_smaller_picture() {
    let a = Image::new();
    let change = |w, h, seed| {
        let mut b = Image::new();
        b.noise(0, 0, w, h, seed);
        b
    };
    let (big, mid, small) = (change(1000, 700, 1), change(700, 450, 2), change(400, 300, 3));
    let (bs, ms, ss) = (needs(&a, &big), needs(&a, &mid), needs(&a, &small));
    assert!(bs.0 > ms.0 && ms.0 > ss.0);
    // Two sizes up is too big a picture: the small change opens its own encoder.
    let mut c = started(&a);
    let job = encode(c.plan(Some(a.view()), big.view(), false, 80_000, 0));
    c.finish(job, &[0, 0, 1], true).unwrap();
    let job = encode(c.plan(Some(a.view()), small.view(), false, 80_000, 0));
    assert_eq!((job.atlas, job.key), (Some(ss), true));
    // One size up is open (and the small one isn't): the small change goes there, no IDR.
    let mut c = started(&a);
    let job = encode(c.plan(Some(a.view()), mid.view(), false, 80_000, 0));
    c.finish(job, &[0, 0, 1], true).unwrap();
    let job = encode(c.plan(Some(a.view()), small.view(), false, 80_000, 0));
    assert_eq!((job.atlas, job.key), (Some(ms), false));
    let (aw, ah) = (ms.0 as usize, ms.1 as usize);
    let (mut y, mut uv) = (vec![0; aw * ah], vec![0; aw * ah / 2]);
    assert!(c.pack(&job, small.view(), &mut y, aw, &mut uv, aw));
    let p = c.finish(job, &[0, 0, 0, 1, 9], false).unwrap();
    let update = regions::Update::decode(&p.data, (W as u32, H as u32), 2).unwrap();
    assert_eq!(update.plan.dimensions(W as u16, H as u16), Some(ms));
}

/// The viewer's side, lossless: moves from the canvas before, copies from the atlas (or the
/// full picture, or the inline row).
fn apply(canvas: &mut Image, data: &[u8], id: u32, atlas: Option<(&[u8], &[u8], usize)>, full: &Image) {
    let u = regions::Update::decode(data, (W as u32, H as u32), id).expect("a valid packet");
    let before = Image { y: canvas.y.clone(), uv: canvas.uv.clone() };
    let inline = (u.plan.route == Route::Inline).then(|| regions::unpack_inline(u.data, W as u16, H as u16).unwrap());
    let stride = regions::atlas_size(W as u16, H as u16).0 as usize;
    for (i, m) in u.plan.moves.iter().chain(&u.plan.copies).enumerate() {
        let (sy_plane, suv_plane, ss): (&[u8], &[u8], usize) = if i < u.plan.moves.len() {
            (&before.y, &before.uv, W)
        } else {
            match u.plan.route {
                Route::Atlas => atlas.unwrap(),
                Route::Masked => (&full.y, &full.uv, W),
                Route::Inline => {
                    let row = inline.as_ref().unwrap();
                    (&row[..stride * 32], &row[stride * 32..], stride)
                }
                r => panic!("copies in a {r:?} packet"),
            }
        };
        let r = m.dst;
        let (x, y, w, h) = (r.x as usize, r.y as usize, r.w as usize, r.h as usize);
        let (sx, sy) = (m.src_x as usize, m.src_y as usize);
        for row in 0..h {
            canvas.y[(y + row) * W + x..][..w].copy_from_slice(&sy_plane[(sy + row) * ss + sx..][..w]);
        }
        for row in 0..h / 2 {
            canvas.uv[(y / 2 + row) * W + x..][..w].copy_from_slice(&suv_plane[(sy / 2 + row) * ss + (sx & !1)..][..w]);
        }
    }
}

#[test]
fn a_moving_window_keeps_the_canvas_exact() {
    // A window of repeated text-like rows (the same strings on many lines, as in code or a
    // table) bouncing over a textured desktop, a counter in its corner, typing now and then.
    let desktop = Image::new();
    let (ww, wh) = (900usize, 600usize);
    let mut window = vec![0u8; ww * wh];
    for (i, px) in window.iter_mut().enumerate() {
        let (x, y) = (i % ww, i / ww);
        let line = y / 18;
        let glyph = ((x + (line % 3) * 40) / 9) % 7;
        *px = if y % 18 < 12 && (x / 3 + glyph) % 4 != 0 { 40 + (glyph * 25) as u8 } else { 230 };
    }
    let frame = |t: usize, (px, py): (usize, usize)| {
        let mut img = Image { y: desktop.y.clone(), uv: desktop.uv.clone() };
        for row in 0..wh {
            img.y[(py + row) * W + px..][..ww].copy_from_slice(&window[row * ww..][..ww]);
            for col in 0..ww / 2 {
                img.uv[((py + row) / 2) * W + px + col * 2] = 90 + (row / 18 % 5) as u8 * 10;
            }
        }
        // The counter and, every 7th picture, a typed glyph: small changes for the inline route.
        img.noise(px + 10, py + 10, 40, 16, t as u32);
        if t % 7 == 0 {
            img.noise(1500, 900 + t % 100, 8, 14, 99 + t as u32);
        }
        img
    };
    let mut c = RegionCoder::new(W as u16, H as u16, true);
    let (mut pos, mut vel) = ((100i32, 80i32), (8i32, 4i32));
    let mut prev: Option<Image> = None;
    let mut canvas = Image { y: vec![0; W * H], uv: vec![0; W * H / 2] };
    let (mut id, mut routes) = (0u32, [0u32; 6]);
    for t in 0..240 {
        if t == 120 {
            vel = (vel.0 * 2, -vel.1 * 3); // faster, and up: other vectors, a second capture's worth
        }
        pos = (pos.0 + vel.0, pos.1 + vel.1);
        if pos.0 < 0 || pos.0 as usize + ww > W {
            vel.0 = -vel.0;
            pos.0 += 2 * vel.0;
        }
        if pos.1 < 0 || pos.1 as usize + wh > H {
            vel.1 = -vel.1;
            pos.1 += 2 * vel.1;
        }
        let cur = frame(t, (pos.0 as usize, pos.1 as usize));
        let now = t as u64 * 8_333;
        id += 1;
        match c.plan(prev.as_ref().map(|p| p.view()), cur.view(), false, 80_000, now) {
            Step::Still => {
                id -= 1;
                continue;
            }
            Step::Packet(data) => {
                routes[data[16] as usize] += 1;
                apply(&mut canvas, &data, id, None, &cur);
            }
            Step::Encode(job) => match job.atlas {
                Some((aw, ah)) => {
                    let (aw, ah) = (aw as usize, ah as usize);
                    let (mut y, mut uv) = (vec![0; aw * ah], vec![0; aw * ah / 2]);
                    assert!(c.pack(&job, cur.view(), &mut y, aw, &mut uv, aw));
                    let key = job.key;
                    let p = c.finish(job, &[0, 0, 0, 1, 2], key).unwrap();
                    routes[p.data[16] as usize] += 1;
                    apply(&mut canvas, &p.data, id, Some((&y, &uv, aw)), &cur);
                }
                None => {
                    let key = job.key;
                    let p = c.finish(job, &[0, 0, 0, 1, 2], key).unwrap();
                    if p.region {
                        routes[p.data[16] as usize] += 1;
                        apply(&mut canvas, &p.data, id, None, &cur);
                    } else {
                        routes[0] += 1;
                        canvas = Image { y: cur.y.clone(), uv: cur.uv.clone() };
                    }
                }
            },
        }
        c.commit(id);
        assert!(canvas.y == cur.y && canvas.uv == cur.uv, "canvas differs after picture {t} (routes so far {routes:?})");
        prev = Some(cur);
    }
    // Most pictures moved the window instead of sending it again.
    assert_eq!(routes[Route::Full as usize], 1, "{routes:?}");
    assert!(routes[Route::Atlas as usize] + routes[Route::Inline as usize] + routes[Route::Moves as usize] >= 230, "{routes:?}");
}

#[test]
fn the_atlas_qp_follows_the_stream_rate() {
    let mut c = RegionCoder::new(W as u16, H as u16, true);
    let a = Image::new();
    let job = encode(c.plan(None, a.view(), false, 8_000, 0));
    c.finish(job, &[0; 10], true).unwrap();
    c.commit(1);
    let mut b = Image::new();
    b.noise(0, 0, 300, 200, 1);
    let mut now = 0;
    // 1 MB every 50 ms (160 Mbit/s) against an 8 Mbit/s stream: up to the most.
    for _ in 0..40 {
        now += 50_000;
        let job = encode(c.plan(Some(a.view()), b.view(), false, 8_000, now));
        assert_eq!(job.qp, c.qp());
        assert!(job.atlas.is_some() && job.qp >= ATLAS_QP_MIN);
        let key = job.key;
        c.finish(job, &vec![0; 1 << 20], key).unwrap();
    }
    assert_eq!(c.qp(), ATLAS_QP_MAX);
    // Then little: back down to the best.
    for _ in 0..100 {
        now += 50_000;
        let job = encode(c.plan(Some(a.view()), b.view(), false, 8_000, now));
        let key = job.key;
        c.finish(job, &[0; 100], key).unwrap();
    }
    assert_eq!(c.qp(), ATLAS_QP_MIN);
    // The full-size encoder keeps its rate control.
    let job = encode(c.plan(Some(a.view()), b.view(), true, 8_000, now));
    assert_eq!((job.atlas, job.qp), (None, 0));
}
