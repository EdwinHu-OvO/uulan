//! The host half of HEVC region updates (`uulan_core::regions`): for each capture, which route it
//! takes, which encoder gets it, when an encoder must start with an IDR, and the bit rate of an
//! atlas encoder. The platform keeps the captures and the hardware encoders and does as told:
//!
//! 1. [`RegionCoder::plan`] with the capture sent last and this one,
//! 2. for [`Step::Encode`]: close the encoders in `close`, open the atlas encoder if it has none
//!    of that size ([`RegionCoder::unavailable`] if that fails), [`RegionCoder::pack`] the atlas,
//!    encode, then [`RegionCoder::finish`] ([`RegionCoder::failed`] if encoding failed),
//! 3. send the packet and [`RegionCoder::commit`] its frame id: this capture is the next base.
//!
//! The full-size encoder is one long stream: plain frames (the viewer decodes them and replaces its
//! canvas) and masked ones (it pastes only the changed blocks). Each atlas size has its own
//! stream; at most [`MAX_ATLAS`] are open, least recently used closed first, as the viewer does.
//!
//! The platform may keep two jobs in flight. After a region job, compare against its capture
//! and use [`RegionCoder::decide_after`] with that job. Only the second header uses a provisional
//! base. Publish in submission order, including ready moves/inline packets, and discard the tail on
//! failure. A plain picture may reset all atlas references, so wait for it before planning a
//! dependent update. Refinement always reads the committed canvas.
//!
//! Region updates must never cost more than plain video would. Some content defeats them (scrolling
//! text the block search can't follow, video, gradients: every changed block is sent as new, where
//! plain HEVC predicts it from the previous picture), so the coder measures what it sends and
//! switches to plain pictures ([`Mode::Plain`]) when they are cheaper; see [`Chooser`].
//!
//! A whole 4K picture takes the encoder over 10 ms however little of it changed, a region update a
//! few. So among plain pictures too, a change on a quiet screen (a key typed, a button under the
//! mouse, a menu) goes as a region update when that costs no more than the whole picture: see
//! [`Quick`].
//!
//! A block is sent once, when it changes: in an atlas picture at a QP of 24 or more (and up to 40
//! while the link is short), in a masked picture at whatever the rate control gave it, or in a
//! whole picture (the IDR at the start: the stream's rate for a whole screen at once). Plain video
//! sharpens what stays the same with every picture after; here nothing sends it again, and icons
//! or text stay blurred. So the coder keeps what the viewer's canvas has (per 8 px block, the QP
//! it was sent at) and, once a blurred block has stopped changing, sends it again sharp:
//! [`RegionCoder::refine`], on the platform's timer ([`RegionCoder::refine_due`]).

use uulan_core::regions::{self, Nv12, Plan, Rect, Route};

/// Atlas encoders open at once (the viewer keeps as many decoders).
pub const MAX_ATLAS: usize = 3;
/// An atlas size whose encoder couldn't be opened isn't tried again for this long.
const RETRY_US: u64 = 5_000_000;
/// The least an atlas encoder gets (kbit/s): a few glyphs at a time still need a sharp picture.
const ATLAS_MIN_KBPS: u32 = 4_000;
/// Atlas pictures are encoded at a fixed QP, not by the encoder's rate control: their blocks are
/// sent only once until refinement, so they must come out sharp however few of them change (a rate
/// spread over 120 small pictures a second leaves each too few bits). This QP at best, raised
/// while the packets run over the stream's rate.
pub const ATLAS_QP_MIN: u8 = 24;
pub const ATLAS_QP_MAX: u8 = 40;
/// How often the atlas QP is reconsidered.
const QP_WINDOW_US: u64 = 250_000;
/// The rate of a mode is measured over this long (from the first picture counted).
const WINDOW_US: u64 = 500_000;
/// A window with fewer pictures (the screen mostly still) decides nothing.
const WINDOW_MIN_FRAMES: u32 = 8;
/// Region updates below this rate (kbit/s) aren't checked against plain video: the most they could
/// lose is less than a check costs (its first plain picture refers to an old one).
const COMPARE_MIN_KBPS: u64 = 1_000;
/// A mode that just lost isn't tried again for this long, doubled each time it loses again (up to
/// the most); a measured plain rate is believed as long.
const BACKOFF_MIN_US: u64 = 4_000_000;
const BACKOFF_MAX_US: u64 = 64_000_000;
/// No switch sooner than this after another (unless the switch lost: back at once).
const SETTLE_US: u64 = 2_000_000;
/// What region updates saved against plain pictures counts for this long at most (at the plain
/// rate): a burst (a window that opens) is paid from it.
const CREDIT_US: u64 = 1_000_000;
/// Atlas bytes per changed pixel (× 65536) before any atlas was measured.
const ATLAS_COST_START: u64 = 13_000;
/// A block sent above this QP is sent again at it once it stops changing ([`RegionCoder::refine`]).
pub const REFINE_QP: u8 = 14;
/// What a block the full-size encoder's rate control sent (a masked or a whole picture) counts as.
const RATE_CONTROLLED: u8 = 51;
/// How long a blurred block must stay the same before it is sent again.
const REFINE_AFTER_US: u64 = 200_000;
/// Refinement takes at most this share of the stream's rate (percent), a picture at a time with
/// at most [`REFINE_MAX_BLOCKS`] blocks (an atlas of 768×512 at most) and a twentieth of a second
/// of the share (a capture after it waits that long at most), and waits as long as the share needs
/// to carry it before the next.
const REFINE_SHARE: u64 = 25;
const REFINE_MAX_BLOCKS: usize = 4096;
/// Small refinements go no more often than this: while the screen changes, some block stops
/// changing with nearly every capture, and each picture is in the next capture's way.
const REFINE_EVERY_US: u64 = 100_000;
/// Refinement's bytes per pixel (× 65536) before any was measured.
const REFINE_COST_START: u64 = 40_000;

/// A plain picture this small (a 4K one: 16 KB) may have sharpened nothing more: pixels per byte.
const QUIET_PIXELS: u64 = 512;
/// So many of them in a row, alike (no more than half as large again as the smallest), and the
/// screen is sharp: one isn't enough, the rate control makes up for a whole screen with a few small
/// pictures before the ones that sharpen it.
const QUIET_RUN: u32 = 4;
/// Plain pictures of small changes after which the screen counts as sharp, however large they still
/// are (it takes about 15, at 8 Mbit/s as at 80).
const QUIET_PICTURES: u32 = 24;
/// A change over more than this part of the screen isn't a small one.
const QUIET_AREA: u64 = 16;
/// How many of the pixels quick updates send are sent again sharp is learned from this many on (all
/// of them before that).
const QUICK_LEARN_PIXELS: u64 = 1 << 18;
/// After so many captures in a row that cost more as a region update, the next go straight to the
/// encoder and are compared meanwhile, until one would have cost no more.
const QUICK_MISSES: u32 = 2;
/// What quick updates saved and may spend again is kept up to this much of the stream (µs).
const QUICK_CREDIT_US: u64 = 25_000;

/// What the coder sends while the screen changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Region updates (moves, inline blocks, atlas pictures).
    Regions = 0,
    /// Whole captures with the full-size encoder, as plain video.
    Plain = 1,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// The screen didn't change: nothing to send, the base stays.
    Still,
    /// A complete packet (moves only, or a few blocks inline): no encoder.
    Packet(Vec<u8>),
    /// Submit this job (or enqueue it directly when [`Job::ready`]).
    Encode(Job),
    /// Finish the full-size encoder's pictures in flight first, then plan this capture again.
    Wait,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ExtraAtlas {
    pub size: (u16, u16),
    pub kbps: u32,
    pub key: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Job {
    /// A second independent track in this same frame. Both results commit together.
    pub second: Option<ExtraAtlas>,
    /// The atlas size, or None for the full-size encoder (the whole capture).
    pub atlas: Option<(u16, u16)>,
    pub kbps: u32,
    /// Start this picture with an IDR.
    pub key: bool,
    /// An atlas picture's fixed QP (0: the encoder's rate control, at `kbps`).
    pub qp: u8,
    /// Atlas sizes the viewer lets go of (it keeps a few decoders): their encoders may be closed, or
    /// kept for later (the next picture of one is an IDR).
    pub close: Vec<(u16, u16)>,
    /// The stream's rate (the full-size encoder's).
    stream_kbps: u32,
    /// None: a plain full picture (no region header).
    plan: Option<PlanBytes>,
    /// An atlas picture's changed pixels (what its bytes are learned per), or a plain picture's
    /// that was compared first ([`Quick`]).
    pixels: u64,
    /// A picture of plain video: the ones after it sharpen what it left blurred.
    video: bool,
    /// Once the picture is with the encoder, [`analyze`] the capture against the one before and
    /// give the coder the result ([`RegionCoder::estimate`]): what region updates would send.
    pub estimate: bool,
    /// Time of this capture's plan, independent of later submissions.
    planned_us: u64,
    /// Blocks sent again sharp ([`RegionCoder::refine`]), not a capture.
    refine: bool,
}

impl Job {
    fn new(kbps: u32, key: bool, planned_us: u64, header: Option<Vec<u8>>) -> Self {
        Self {
            atlas: None,
            second: None,
            kbps,
            key,
            qp: 0,
            close: Vec::new(),
            stream_kbps: kbps,
            plan: header.map(|header| PlanBytes { header }),
            pixels: 0,
            video: false,
            estimate: false,
            planned_us,
            refine: false,
        }
    }

    /// Only region pictures preserve the viewer's atlas references on an unexpected IDR.
    pub fn region(&self) -> bool {
        self.plan.is_some()
    }

    /// A move/inline packet queued behind a picture. No hardware submission is needed.
    pub fn ready(&self) -> bool {
        self.plan.as_ref().is_some_and(|p| p.header[16] == Route::Moves as u8 || p.header[16] == Route::Inline as u8)
    }
}

/// What to send for a finished picture.
#[derive(Debug, PartialEq, Eq)]
pub struct Packet {
    pub data: Vec<u8>,
    /// A plain full IDR: a video keyframe (the viewer may start there).
    pub key: bool,
    /// A region packet (VIDEO_F_REGION), not a plain access unit.
    pub region: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct PlanBytes {
    header: Vec<u8>,
}

struct Track {
    size: (u16, u16),
    /// Its tier (1..=7, see `Plan::tier`).
    tier: u8,
    key: bool,
}

pub struct RegionCoder {
    w: u16,
    h: u16,
    tiered: bool,
    dual: bool,
    /// The frame id the viewer's canvas is at (None: send a full IDR).
    base: Option<u32>,
    full_key: bool,
    /// Least recently used first.
    tracks: Vec<Track>,
    retry: Vec<((u16, u16), u64)>,
    /// The atlas QP, and the bytes sent since the window started (when).
    qp: u8,
    sent: Option<(u64, u64)>,
    stats: RouteStats,
    chooser: Chooser,
    canvas: Canvas,
    /// The region packet sent last, its blocks' QP and when, until `canvas` knows ([`Self::sent`]).
    unmarked: Option<(Vec<u8>, u8, u64)>,
    quick: Quick,
    /// Atlas encoders can be had at once ([`Self::atlases_ready`]).
    ready: bool,
}

/// Region updates among plain pictures ([`Mode::Plain`]), for small changes on a quiet screen.
///
/// The screen is quiet once the plain pictures are down to what one costs with hardly a change:
/// the ones before still sharpened what had changed (nothing else would do it). Then a capture is
/// compared before it is encoded (not while it is: a millisecond or two later, if it goes as a
/// plain picture after all) and goes as a region update if that (and sending it again sharp) costs
/// no more than a plain picture would, by what the last ones cost; what is saved may make up for a
/// later one. Where that keeps failing ([`QUICK_MISSES`]) the comparison gets out of the way again.
struct Quick {
    quiet: bool,
    /// The change looked at last was large ([`QUIET_AREA`]).
    large: bool,
    /// Small plain pictures alike in a row, the smallest and the largest (bytes), and how many it
    /// takes ([`QUIET_RUN`]; one, after a change that wasn't large on a quiet screen).
    run: (u32, u64, u64),
    need: u32,
    /// Plain pictures since a large change, and the smallest.
    tries: u32,
    least: u64,
    /// When the last plain picture was finished.
    last: u64,
    /// What a plain picture costs with hardly a change (bytes), and each changed pixel of one that
    /// was compared first (× 65536; None: none was yet, nothing more is expected).
    whole: u64,
    per_pixel: Option<u64>,
    /// Captures in a row a region update would have cost more for.
    misses: u32,
    /// The plain picture begun last has none before it in flight; its changed pixels, if it was
    /// compared while it was encoded.
    alone: bool,
    seen: u64,
    /// Pixels sent in atlas pictures and, once they stopped changing, again sharp (what keeps
    /// changing isn't).
    pixels: u64,
    again: u64,
    /// Bytes saved (less than 0: an atlas picture cost more than it was taken for).
    credit: i64,
}

/// What the viewer's canvas has, per 8 px block: how sharp, and since when.
struct Canvas {
    cols: usize,
    /// The QP the block was sent at (0: inline, or a picture of plain video: as sharp as plain
    /// video gets it).
    qp: Vec<u8>,
    /// When it last changed (ms, wrapping).
    changed: Vec<u32>,
    /// Blocks above [`REFINE_QP`].
    blurred: usize,
    /// No refinement before this (µs): the share of the rate the last one took.
    next: u64,
    /// The soonest a blurred block may be due (µs; maybe sooner than one is).
    due: u64,
    /// Refinement's bytes per pixel (× 65536).
    cost: u64,
}

/// Packets and bytes per route (`Route as usize`) since the last `take_stats`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RouteStats {
    pub packets: [u32; 6],
    pub bytes: [u64; 6],
    /// Of those, refinement's ([`RegionCoder::refine`]): packets and bytes.
    pub refined: (u32, u64),
}

impl RouteStats {
    fn add(&mut self, route: u8, bytes: usize) {
        let r = (route as usize).min(5);
        self.packets[r] += 1;
        self.bytes[r] += bytes as u64;
    }

    /// For the log: `full 3/1.2MB masked 0 atlas 110/4.0MB moves 2 inline 5/12KB still 0`.
    pub fn summary(&self) -> String {
        const NAMES: [&str; 6] = ["full", "still", "moves", "atlas", "masked", "inline"];
        let mut out = Vec::new();
        for (i, name) in NAMES.iter().enumerate() {
            let (n, b) = (self.packets[i], self.bytes[i]);
            out.push(match b {
                0 => format!("{name} {n}"),
                b if b >= 1 << 20 => format!("{name} {n}/{:.1}MB", b as f64 / (1 << 20) as f64),
                b => format!("{name} {n}/{}KB", b.div_ceil(1024)),
            });
        }
        let (n, b) = self.refined;
        out.push(format!("refined {n}/{}KB", b.div_ceil(1024)));
        out.join(" ")
    }
}

impl RegionCoder {
    pub fn new(w: u16, h: u16, tiered: bool) -> Self {
        RegionCoder {
            w,
            h,
            tiered,
            dual: false,
            base: None,
            full_key: true,
            tracks: Vec::new(),
            retry: Vec::new(),
            qp: ATLAS_QP_MIN,
            sent: None,
            stats: RouteStats::default(),
            chooser: Chooser::new(),
            canvas: Canvas::new(w, h),
            unmarked: None,
            quick: Quick::new(),
            ready: true,
        }
    }

    /// Enabled only when both peers negotiated UHR3.
    pub fn with_dual_atlas(mut self, enabled: bool) -> Self {
        self.dual = self.tiered && enabled;
        self
    }

    /// Updates the session's target frame rate so the mode chooser can trigger region updates
    /// when full-size encoding falls short of it on localized changes.
    pub fn set_target_fps(&mut self, fps: u32) {
        self.chooser.target_fps = fps;
    }

    /// Whether atlas encoders can be had at once. Until then changes go as plain pictures (or
    /// without an encoder): opening the first one takes a few hundred milliseconds. True unless
    /// told otherwise.
    pub fn atlases_ready(&mut self, ready: bool) {
        self.ready = ready;
    }

    pub fn size(&self) -> (u16, u16) {
        (self.w, self.h)
    }

    /// `prev`: the capture sent last (None after a keyframe request or a failure: a full IDR);
    /// `busy`: pictures of the full-size encoder are in flight.
    pub fn plan(&mut self, prev: Option<Nv12>, cur: Nv12, force_key: bool, kbps: u32, now_us: u64, busy: bool) -> Step {
        let Some(step) = self.begin(prev.is_some(), force_key, kbps, now_us, busy) else {
            let plan = analyze(self.tiered, prev.unwrap(), cur);
            return self.decide(plan, cur, kbps, now_us);
        };
        if let (Step::Encode(Job { estimate: true, .. }), Some(prev)) = (&step, prev) {
            self.estimate(analyze(self.tiered, prev, cur), cur, now_us);
        }
        step
    }

    /// [`plan`](Self::plan) in steps, for a coder behind a lock that the full-size encoder's
    /// output needs too: the step if it is known without comparing the captures (plain pictures
    /// are encoded first and compared while the encoder works: see [`Job::estimate`]; on a quiet
    /// screen the other way around: see [`Quick`]). None:
    /// [`analyze`] them, a millisecond or two at 4K, without the lock, then [`decide`](Self::decide).
    pub fn begin(&mut self, has_prev: bool, force_key: bool, kbps: u32, now_us: u64, busy: bool) -> Option<Step> {
        self.begin_paced(has_prev, force_key, kbps, self.chooser.target_fps, 1, now_us, busy)
    }

    /// [`begin`](Self::begin) with the stream's `target_fps` and how many captures arrived from the
    /// display since the previous planned step (`offered` > 1 when the encoder or its ASIC pacer
    /// coalesced intermediate captures).
    pub fn begin_paced(
        &mut self,
        has_prev: bool,
        force_key: bool,
        kbps: u32,
        target_fps: u32,
        offered: u32,
        now_us: u64,
        busy: bool,
    ) -> Option<Step> {
        self.sent();
        if force_key {
            self.full_key = true;
        }
        if target_fps > 0 {
            self.chooser.target_fps = target_fps;
        }
        self.chooser.stream_kbps = kbps as u64;
        self.steer(kbps, now_us);
        self.chooser.tick(now_us, self.ready);
        if self.base.is_none() || !has_prev || self.full_key {
            if offered > 0 {
                self.chooser.note_offered(offered);
            }
            return Some(Step::Encode(self.full(kbps, now_us)));
        }
        if self.chooser.mode == Mode::Regions {
            // Plain pictures after them sharpen first.
            self.quick.unsettle();
        }
        match self.chooser.mode {
            Mode::Regions if busy => Some(Step::Wait),
            mode => {
                if offered > 0 {
                    self.chooser.note_offered(offered);
                }
                if mode == Mode::Regions || self.tiered && self.quick.quiet && self.quick.misses < QUICK_MISSES && !busy {
                    return None;
                }
                (self.quick.alone, self.quick.seen) = (!busy, 0);
                Some(Step::Encode(Job { estimate: true, video: true, ..self.full(kbps, now_us) }))
            }
        }
    }

    /// For a plain picture ([`Job::estimate`]): the capture compared with the one before.
    pub fn estimate(&mut self, plan: Option<Plan>, cur: Nv12, now_us: u64) {
        if self.chooser.mode != Mode::Plain {
            return;
        }
        self.guess(plan.as_ref(), cur, self.base.unwrap_or(0));
        self.seen(plan.as_ref());
        let Some(plan) = plan.filter(|p| p.route != Route::Still) else { return };
        if self.quick.quiet {
            let base = self.base.unwrap_or(0);
            let packet = match plan.route {
                Route::Full => None,
                Route::Moves => Some(plan.header(base, self.w, self.h).len()),
                _ => regions::inline(&plan, cur, base).map(|b| b.len()),
            };
            let fits = self.fits(&plan, packet, now_us).is_some();
            self.quick.misses = if fits { 0 } else { self.quick.misses.saturating_add(1) };
            if self.quick.alone {
                self.quick.seen = pixels(&plan);
            }
        }
    }

    /// What region updates would send for the change a plain picture carries: counted for
    /// [`Chooser`].
    fn guess(&mut self, plan: Option<&Plan>, cur: Nv12, base: u32) {
        let canvas_px = self.w as u64 * self.h as u64;
        let (bytes, whole, region_px) = plan.map_or((0, true, canvas_px), |p| self.shadow(p, cur, base));
        // A local change: region updates encode half the canvas at most (nothing for moves and
        // inline blocks), so the encoder manages many more of them.
        let local = self.tiered && !whole && region_px * 2 <= canvas_px;
        self.chooser.estimated(bytes, whole, local);
    }

    /// The change a plain picture carries.
    fn seen(&mut self, plan: Option<&Plan>) {
        let moved = |p: &Plan| p.moves.iter().map(|m| m.dst.w as u64 * m.dst.h as u64).sum::<u64>();
        let large = plan.is_none_or(|p| {
            p.route == Route::Full || (moved(p) + pixels(p)) * QUIET_AREA > self.w as u64 * self.h as u64
        });
        self.quick.large = large;
        if large {
            self.quick.unsettle();
        }
    }

    /// The step for a capture compared with the last committed picture.
    pub fn decide(&mut self, plan: Option<Plan>, cur: Nv12, kbps: u32, now_us: u64) -> Step {
        self.decide_after(plan, cur, kbps, now_us, None)
    }

    /// At most one older region picture may be pending. Its source is the comparison input.
    /// Predict its id only for the header, never advance the committed canvas here.
    pub fn decide_after(&mut self, plan: Option<Plan>, cur: Nv12, kbps: u32, now_us: u64, prior: Option<&Job>) -> Step {
        let video = self.chooser.mode == Mode::Plain;
        let (Some(base), false, Some(plan)) = (self.base, self.full_key, plan) else {
            return Step::Encode(Job { video, ..self.full(kbps, now_us) });
        };
        if prior.is_some_and(|p| !p.region()) {
            return Step::Wait;
        }
        let base = base.wrapping_add(prior.is_some() as u32);
        let packet = match plan.route {
            Route::Still => {
                self.stats.add(Route::Still as u8, 0);
                self.chooser.note_still();
                return Step::Still;
            }
            Route::Full => None,
            Route::Moves => Some(plan.header(base, self.w, self.h)),
            _ => regions::inline(&plan, cur, base),
        };
        if video && !self.worth(&plan, packet.as_ref().map(Vec::len), kbps, now_us) {
            self.guess(Some(&plan), cur, base);
            self.seen(Some(&plan));
            self.quick.quiet = false;
            self.quick.misses += 1;
            return Step::Encode(Job { video, pixels: pixels(&plan), ..self.full(kbps, now_us) });
        }
        if let Some(bytes) = packet {
            if prior.is_some() {
                // Ready before its base: queue it in the same FIFO, without calling the encoder.
                return Step::Encode(Job::new(kbps, false, now_us, Some(bytes)));
            }
            self.packet(&bytes, now_us);
            return Step::Packet(bytes);
        }
        if plan.route == Route::Full {
            return Step::Encode(self.full(kbps, now_us));
        }
        let mut step = self.job(plan, base, kbps, now_us, false);
        if let (Some(p), Step::Encode(j)) = (prior, &mut step) {
            // The preceding IDR starts this stream. A failed IDR also discards this P picture.
            let started = |size| !j.close.contains(&size)
                && ((p.atlas == Some(size) && p.key) || p.second.as_ref().is_some_and(|a| a.size == size && a.key));
            if j.atlas.is_some_and(started) { j.key = false; }
            if let Some(extra) = &mut j.second {
                if started(extra.size) { extra.key = false; }
            }
        }
        step
    }

    /// A moves or inline packet goes out.
    fn packet(&mut self, data: &[u8], now_us: u64) {
        self.stats.add(data[16], data.len());
        self.count_update(data.len(), data.len(), now_us);
        self.unmarked = Some((data.to_vec(), 0, now_us));
    }

    /// Advance LRU in the same order as the viewer, independent of callback order.
    fn touch(&mut self, size: (u16, u16), tier: u8, close: &mut Vec<(u16, u16)>) -> bool {
        if let Some(i) = self.tracks.iter().position(|t| t.size == size) {
            let t = self.tracks.remove(i);
            let key = t.key;
            self.tracks.push(t);
            key
        } else {
            if self.tracks.len() >= MAX_ATLAS {
                close.push(self.tracks.remove(0).size);
            }
            self.tracks.push(Track { size, tier, key: true });
            true
        }
    }

    /// What `plan` costs as a region update (`packet` bytes without an encoder, or else an atlas
    /// picture) and what a plain picture of it would: None if that is less, or it can't be one.
    fn fits(&self, plan: &Plan, packet: Option<usize>, now_us: u64) -> Option<(u64, u64)> {
        let (q, changed) = (&self.quick, pixels(plan));
        let cost = match packet {
            Some(bytes) => bytes as u64,
            None => {
                let size = plan.dimensions(self.w, self.h).filter(|_| plan.route == Route::Atlas && self.ready)?;
                if self.retry.iter().any(|&(s, until)| s == size && until > now_us) {
                    return None;
                }
                let header = 18 + 12 * (plan.moves.len() + plan.copies.len()) as u64;
                let all = q.pixels + QUICK_LEARN_PIXELS;
                let again = self.canvas.cost * (q.again + QUICK_LEARN_PIXELS).min(all) / all;
                header + changed * (self.chooser.atlas_cost + again) / 65536
            }
        };
        let plain = q.whole + q.per_pixel.unwrap_or(0) * changed / 65536;
        // What is owed is paid back by packets that cost less: those of a known size always may.
        // An atlas picture's is a guess: the next ones wait until the last ones' are made up for.
        let spare = if packet.is_some() { q.credit.max(0) } else { q.credit };
        (cost as i64 <= plain as i64 + spare).then_some((cost, plain))
    }

    /// Among plain pictures: whether `plan` goes as a region update, for no more than a plain
    /// picture costs ([`fits`](Self::fits)). If so, it is taken to be sent.
    fn worth(&mut self, plan: &Plan, packet: Option<usize>, kbps: u32, now_us: u64) -> bool {
        let Some((cost, plain)) = self.fits(plan, packet, now_us) else { return false };
        let q = &mut self.quick;
        q.misses = 0;
        // Saved for sure: what a plain picture costs whatever changed. The rest only pays what is
        // owed.
        let most = (kbps as u64 * QUICK_CREDIT_US / 8_000) as i64;
        let (sure, likely) = (q.whole.saturating_sub(cost) as i64, plain.saturating_sub(cost) as i64);
        q.credit = (q.credit + sure).max((q.credit + likely).min(0)).min(most) - cost.saturating_sub(plain) as i64;
        if packet.is_none() {
            q.pixels += pixels(plan);
            if q.pixels > 16 * QUICK_LEARN_PIXELS {
                (q.pixels, q.again) = (q.pixels / 2, q.again / 2);
            }
        }
        true
    }

    /// An atlas picture for `plan` (or, if that size can't be opened now, a masked one; none for
    /// a refinement).
    fn job(&mut self, mut plan: Plan, base: u32, kbps: u32, now_us: u64, refine: bool) -> Step {
        self.retry.retain(|&(_, until)| until > now_us);
        if self.dual && !refine {
            if let Some([a, b]) = regions::paired_atlases(&plan, self.w, self.h) {
                let first = a.dimensions(self.w, self.h).unwrap();
                let second = b.dimensions(self.w, self.h).unwrap();
                if !self.retry.iter().any(|&(s, _)| s == first || s == second) {
                    let header = a.paired_header(&b, base, self.w, self.h);
                    let mut job = Job::new(kbps, false, now_us, Some(header));
                    let canvas = (self.w, self.h);
                    job.atlas = Some(first);
                    job.kbps = atlas_kbps(kbps, first, canvas);
                    job.qp = self.qp;
                    job.pixels = pixels(&plan);
                    job.key = self.touch(first, a.tier.unwrap(), &mut job.close);
                    job.second = Some(ExtraAtlas {
                        size: second,
                        kbps: atlas_kbps(kbps, second, canvas),
                        key: self.touch(second, b.tier.unwrap(), &mut job.close),
                    });
                    return Step::Encode(job);
                }
            }
        }
        if plan.route == Route::Atlas {
            self.reuse(&mut plan);
        }
        let header = plan.header(base, self.w, self.h);
        let atlas = if plan.route == Route::Atlas { plan.dimensions(self.w, self.h) } else { None };
        let mut job = Job::new(kbps, self.full_key, now_us, Some(header));
        job.refine = refine;
        match atlas {
            Some(size) if !self.retry.iter().any(|&(s, _)| s == size) => {
                job.atlas = Some(size);
                job.kbps = atlas_kbps(kbps, size, (self.w, self.h));
                job.qp = if refine { REFINE_QP } else { self.qp };
                job.pixels = pixels(&plan);
                job.key = self.touch(size, plan.tier.unwrap_or(0), &mut job.close);
            }
            _ if refine => return Step::Still,
            _ => masked(&mut job),
        }
        Step::Encode(job)
    }

    /// Sends again, sharp, blocks the viewer got blurred that have stopped changing (see the
    /// module's docs), from `cur`: the capture sent last. A few go inline, more in an atlas
    /// picture at [`REFINE_QP`] (a masked one would be no sharper: they wait instead). `busy`, the
    /// result and the steps after it are as [`plan`](Self::plan)'s; the platform asks again after
    /// [`refine_due`](Self::refine_due).
    pub fn refine(&mut self, cur: Nv12, kbps: u32, now_us: u64, busy: bool) -> Step {
        self.sent();
        let (Some(base), false) = (self.base, self.full_key) else { return Step::Still };
        if !self.tiered || self.canvas.blurred == 0 || now_us < self.canvas.next.max(self.canvas.due) {
            return Step::Still;
        }
        if busy {
            if self.chooser.mode == Mode::Regions {
                return Step::Wait;
            }
            // The plain picture in flight replaces the canvas.
            self.canvas.next = now_us + REFINE_AFTER_US;
            return Step::Still;
        }
        let most = (refine_budget(kbps) * 1024 / self.canvas.cost.max(1)).clamp(64, REFINE_MAX_BLOCKS as u64) as usize;
        let blocks = self.canvas.settled(most, self.w, self.h, now_us);
        if blocks.is_empty() {
            return Step::Still;
        }
        let plan = regions::refinement(&blocks, self.w, self.h);
        if plan.route == Route::Atlas {
            if let Some(bytes) = regions::inline(&plan, cur, base) {
                self.stats.add(Route::Inline as u8, bytes.len());
                self.stats.refined.0 += 1;
                self.stats.refined.1 += bytes.len() as u64;
                self.unmarked = Some((bytes.clone(), 0, now_us));
                self.canvas.spent(bytes.len() as u64, kbps, now_us);
                self.count_refined(bytes.len());
                return Step::Packet(bytes);
            }
            let guess = pixels(&plan) * self.canvas.cost / 65536;
            if let step @ Step::Encode(_) = self.job(plan, base, kbps, now_us, true) {
                self.canvas.spent(guess, kbps, now_us);
                return step;
            }
        }
        // Its atlas encoder can't be opened now (or they fit none): later.
        self.canvas.next = now_us + REFINE_AFTER_US;
        Step::Still
    }

    /// When to call [`refine`](Self::refine) next (µs from now), while blocks are blurred.
    pub fn refine_due(&mut self, now_us: u64) -> Option<u64> {
        self.sent();
        (self.tiered && self.canvas.blurred > 0 && self.base.is_some() && !self.full_key)
            .then(|| self.canvas.next.max(self.canvas.due).saturating_sub(now_us).max(1_000))
    }

    /// No encoder of the size needed, but one of the next size up: the picture goes there (its
    /// blocks stay where they are: every tier is at least as wide and as tall as the ones below).
    /// Opening one would cost an IDR and close another, which the next pictures may need again.
    fn reuse(&mut self, plan: &mut Plan) {
        let Some(need) = plan.tier.filter(|&t| t > 0) else { return };
        if !self.tracks.iter().any(|t| t.tier == need) && self.tracks.iter().any(|t| t.tier == need + 1) {
            plan.tier = Some(need + 1);
        }
    }

    fn full(&mut self, kbps: u32, now_us: u64) -> Job {
        // The viewer's canvas is replaced: the next region packet is against this picture. An IDR
        // that was due is this one (due again if it fails: the pictures after it are P pictures).
        Job::new(kbps, std::mem::take(&mut self.full_key), now_us, None)
    }

    /// What region updates would send for `plan` (sent as a plain picture instead): bytes,
    /// whether a whole capture is part of it, and the encoded ASIC picture area in pixels.
    fn shadow(&self, plan: &Plan, cur: Nv12, base: u32) -> (u64, bool, u64) {
        let canvas_px = self.w as u64 * self.h as u64;
        let header = 18 + 12 * (plan.moves.len() + plan.copies.len()) as u64;
        match plan.route {
            Route::Still => (0, false, 0),
            Route::Moves => (header, false, 0),
            Route::Atlas | Route::Masked => match regions::inline(plan, cur, base) {
                Some(bytes) => (bytes.len() as u64, false, 0),
                None if plan.route == Route::Atlas => {
                    let area = plan.dimensions(self.w, self.h).map_or(canvas_px, |(w, h)| w as u64 * h as u64);
                    (header + pixels(plan) * self.chooser.atlas_cost / 65536, false, area)
                }
                None if self.dual => {
                    // Even when no single tier fits, the two tracks may avoid a full picture.
                    let Some([a, b]) = regions::paired_atlases(plan, self.w, self.h) else { return (header, true, canvas_px) };
                    let area = [(&a), (&b)]
                        .into_iter()
                        .map(|p| p.dimensions(self.w, self.h).map_or(canvas_px, |(w, h)| w as u64 * h as u64))
                        .sum();
                    let paired = 26 + 12 * (a.moves.len() + a.copies.len() + b.copies.len()) as u64;
                    (paired + pixels(plan) * self.chooser.atlas_cost / 65536, false, area)
                }
                None => (header, true, canvas_px),
            },
            _ => (0, true, canvas_px),
        }
    }

    /// The atlas QP for the next window: up while the packets ran over the stream's rate, back
    /// down (to `ATLAS_QP_MIN`) once they're well under it.
    fn steer(&mut self, kbps: u32, now_us: u64) {
        let Some((start, bytes)) = self.sent else {
            self.sent = Some((now_us, 0));
            return;
        };
        let dt = now_us.saturating_sub(start);
        if dt < QP_WINDOW_US {
            return;
        }
        let rate = bytes * 8_000 / dt; // kbit/s
        if rate > kbps as u64 {
            self.qp = (self.qp + 2).min(ATLAS_QP_MAX);
        } else if rate < kbps as u64 * 6 / 10 {
            self.qp = self.qp.saturating_sub(1).max(ATLAS_QP_MIN);
        }
        self.sent = Some((now_us, 0));
    }

    /// A region update of `bytes` went out, `charged` for as many. One among plain pictures counts
    /// for either mode: region updates would have sent it too.
    fn count_update(&mut self, bytes: usize, charged: usize, now_us: u64) {
        self.rate(bytes);
        self.chooser.count(charged as u64, false, now_us);
        if self.chooser.mode == Mode::Plain {
            self.chooser.estimated(charged as u64, false, true);
        }
    }

    /// Blocks sent again sharp: region updates' cost too, but no capture.
    fn count_refined(&mut self, bytes: usize) {
        self.rate(bytes);
        if let Some(w) = &mut self.chooser.win {
            w.bytes += bytes as u64;
            w.shadow += bytes as u64;
        }
    }

    /// A packet of `bytes` went out; `idr`: a full IDR (a keyframe request: either mode sends it).
    fn count(&mut self, bytes: usize, idr: bool, now_us: u64) {
        self.rate(bytes);
        self.chooser.count(bytes as u64, idr, now_us);
    }

    /// `bytes` towards the rate the atlas QP is steered by.
    fn rate(&mut self, bytes: usize) {
        if let Some((_, n)) = &mut self.sent {
            *n += bytes as u64;
        }
    }

    /// The atlas QP now (for the log).
    pub fn qp(&self) -> u8 {
        self.qp
    }

    /// What the coder sends while the screen changes.
    pub fn mode(&self) -> Mode {
        self.chooser.mode
    }

    /// For the log: the mode, the switches since the last call and the rates measured.
    pub fn choice(&mut self) -> String {
        self.chooser.summary()
    }

    /// Copies the changed blocks of `cur` into the atlas planes (`Job::atlas` sized).
    pub fn pack(&self, job: &Job, cur: Nv12, y: &mut [u8], ys: usize, uv: &mut [u8], uvs: usize) -> bool {
        self.pack_part(job, false, cur, y, ys, uv, uvs)
    }

    pub fn pack_part(&self, job: &Job, second: bool, cur: Nv12, y: &mut [u8], ys: usize, uv: &mut [u8], uvs: usize) -> bool {
        let (Some(plan), Some(_)) = (&job.plan, job.atlas) else { return false };
        let base = u32::from_le_bytes(plan.header[4..8].try_into().unwrap());
        let Some(plan) = regions::Update::atlas_part(&plan.header, self.w, self.h, base, second) else { return false };
        regions::pack(&plan, cur, y, ys, uv, uvs).is_some()
    }

    /// The atlas encoder for `job` couldn't be opened (or packed): the picture goes to the
    /// full-size encoder as a masked one, and that size isn't tried again for a while.
    pub fn unavailable(&mut self, job: &mut Job, now_us: u64) {
        let Some(size) = job.atlas.take() else { return };
        self.tracks.retain(|t| t.size != size);
        self.retry.push((size, now_us + RETRY_US));
        if let Some(extra) = job.second.take() {
            self.tracks.retain(|t| t.size != extra.size);
            self.retry.push((extra.size, now_us + RETRY_US));
            let h = &mut job.plan.as_mut().unwrap().header;
            h[..4].copy_from_slice(b"UHR2");
            h.drain(18..26);
        }
        masked(job);
        job.key = std::mem::take(&mut self.full_key);
        job.kbps = job.stream_kbps;
        job.qp = 0;
    }

    /// The encoder failed on `job`: it starts over with an IDR (the platform reopens it).
    pub fn failed(&mut self, job: &Job) {
        if let Some(extra) = &job.second {
            self.tracks.retain(|t| t.size != extra.size);
        }
        match job.atlas {
            Some(size) => self.tracks.retain(|t| t.size != size),
            None => self.full_key = true,
        }
    }

    /// Complete a job in order. Ready packets take an empty access unit. None on a
    /// missing IDR or a stale provisional base: abort dependent jobs and reset the stream.
    pub fn finish(&mut self, job: Job, au: &[u8], key: bool) -> Option<Packet> {
        self.finish_parts(job, au, key, None)
    }

    /// No state advances until all requested access units and both random access flags are valid.
    pub fn finish_parts(&mut self, job: Job, au: &[u8], key: bool, second: Option<(&[u8], bool)>) -> Option<Packet> {
        self.sent();
        let second_bytes = match (&job.second, second) {
            (None, None) => &[][..],
            (Some(extra), Some((bytes, intra))) if (!extra.key || intra) && regions::has_nal_header(bytes)
                && regions::has_nal_header(au) && au.len() <= u32::MAX as usize => bytes,
            _ => { self.failed(&job); return None; }
        };
        let payload = au.len() + second_bytes.len();
        // A dependent result must never be published before its base or after a reset.
        if let Some(p) = &job.plan {
            let base = u32::from_le_bytes(p.header[4..8].try_into().unwrap());
            if self.base != Some(base) {
                self.failed(&job);
                return None;
            }
        }
        if job.ready() {
            let data = job.plan.unwrap().header;
            self.packet(&data, job.planned_us);
            return Some(Packet { data, key: false, region: true });
        }
        if job.key && !key {
            self.failed(&job);
            return None;
        }
        let any_atlas_key = job.atlas.is_some() && (key || second.is_some_and(|(_, intra)| intra));
        match job.atlas {
            Some(size) => {
                for t in &mut self.tracks {
                    if t.size == size || job.second.as_ref().is_some_and(|a| t.size == a.size) { t.key = false; }
                }
                if job.refine {
                    if self.chooser.mode == Mode::Plain {
                        self.quick.again += job.pixels;
                    }
                    self.canvas.learn(au.len() as u64, job.pixels);
                    self.canvas.spent(au.len() as u64, job.stream_kbps, job.planned_us);
                } else {
                    if self.chooser.mode == Mode::Plain {
                        self.quick.credit -= (payload as i64 - (job.pixels * self.chooser.atlas_cost / 65536) as i64).max(0);
                    }
                    self.chooser.learn(payload as u64, job.pixels, any_atlas_key);
                }
            }
            None if key => {
                self.full_key = false;
                // The viewer starts its atlas decoders over after a full IDR.
                if job.plan.is_none() {
                    for t in &mut self.tracks {
                        t.key = true;
                    }
                }
            }
            None => {}
        }
        let header_len = job.plan.as_ref().map_or(0, |p| p.header.len());
        let total = payload + header_len;
        if job.refine {
            self.count_refined(total);
        } else if job.plan.is_none() || key && job.atlas.is_none() {
            self.count(total, key, job.planned_us);
        } else {
            // The first picture of each atlas size after a switch is judged as the next ones will be.
            let charged = if any_atlas_key && self.chooser.take_cold_atlas_idr() {
                (header_len + (job.pixels * self.chooser.atlas_cost / 65536) as usize).min(total)
            } else {
                total
            };
            self.count_update(total, charged, job.planned_us);
        }
        match &job.plan {
            None => {
                self.stats.add(Route::Full as u8, au.len());
                // Plain video's pictures: as sharp as plain video gets (the next ones sharpen what
                // stays). An IDR, or a whole picture among region updates: the rate spent once.
                if job.video && !key {
                    self.canvas.clear();
                } else {
                    self.canvas.blur(job.planned_us);
                }
                self.settle(&job, au.len() as u64, key);
                Some(Packet { data: au.to_vec(), key, region: false })
            }
            Some(PlanBytes { header }) => {
                let mut header = header.clone();
                if key {
                    header[17] |= 1;
                }
                if let Some((_, intra)) = second {
                    header[20] |= intra as u8;
                    header[22..26].copy_from_slice(&(au.len() as u32).to_le_bytes());
                }
                header.reserve(payload);
                header.extend_from_slice(au);
                header.extend_from_slice(second_bytes);
                self.stats.add(header[16], header.len());
                if job.refine {
                    self.stats.refined.0 += 1;
                    self.stats.refined.1 += header.len() as u64;
                }
                // A refinement that went masked is no sharper than what the viewer has.
                let qp = if job.atlas.is_some() { job.qp } else { RATE_CONTROLLED };
                if job.atlas.is_some() || !job.refine {
                    self.unmarked = Some((header.clone(), qp, job.planned_us));
                }
                Some(Packet { data: header, key: false, region: true })
            }
        }
    }

    /// A whole picture of `bytes` was sent: whether the screen is quiet now ([`Quick`]).
    fn settle(&mut self, job: &Job, bytes: u64, key: bool) {
        let q = &mut self.quick;
        let since = job.planned_us.saturating_sub(std::mem::replace(&mut q.last, job.planned_us));
        if !job.video || key {
            q.unsettle();
            return;
        }
        let pixels = if job.estimate && q.quiet { std::mem::take(&mut q.seen) } else { job.pixels };
        if pixels >= 4096 {
            let cost = bytes.saturating_sub(q.whole) * 65536 / pixels;
            q.per_pixel = Some(q.per_pixel.map_or(cost, |old| (old * 3 + cost) / 4));
        }
        // Small, and not for want of bits: less than half of what the rate had for it.
        let small = bytes <= self.w as u64 * self.h as u64 / QUIET_PIXELS && bytes * 16_000 <= job.kbps as u64 * since;
        let (n, low, high) = q.run;
        q.run = match (small, low.min(bytes), high.max(bytes)) {
            (false, ..) => (0, 0, 0),
            (true, low, high) if n > 0 && high * 2 <= low * 3 => (n + 1, low, high),
            _ => (1, bytes, bytes),
        };
        q.least = if q.tries == 0 { bytes } else { q.least.min(bytes) };
        q.tries += 1;
        let sharp = q.run.0 >= q.need;
        q.quiet = !q.large && (sharp || q.tries >= QUIET_PICTURES);
        if q.quiet {
            q.whole = match (sharp, q.whole) {
                (true, _) => q.run.1,
                (false, 0) => q.least,
                (false, whole) => whole.min(bytes),
            };
            q.need = 1;
        }
    }

    pub fn take_stats(&mut self) -> RouteStats {
        std::mem::take(&mut self.stats)
    }

    /// After a region packet was handed over: notes what it did to the viewer's canvas (up to half
    /// a millisecond the packet needn't wait for; done with the next picture otherwise).
    pub fn sent(&mut self) {
        if let Some((packet, qp, at)) = self.unmarked.take() {
            self.canvas.mark(&packet, self.w, self.h, qp, at);
        }
    }

    /// The packet just sent has frame id `id`: its capture is the next base.
    pub fn commit(&mut self, id: u32) {
        self.base = Some(id);
    }

    /// The viewer lost the canvas (a keyframe request): start over with a full IDR.
    pub fn reset(&mut self) {
        self.base = None;
        self.full_key = true;
        self.tracks.clear();
        self.unmarked = None;
        self.canvas.clear();
    }
}

impl Quick {
    fn new() -> Self {
        Quick {
            quiet: false,
            large: true,
            run: (0, 0, 0),
            need: QUIET_RUN,
            tries: 0,
            least: 0,
            last: 0,
            whole: 0,
            per_pixel: None,
            misses: 0,
            alone: false,
            seen: 0,
            pixels: 0,
            again: 0,
            credit: 0,
        }
    }

    /// A lot changed: plain pictures until it is sharp.
    fn unsettle(&mut self) {
        self.quiet = false;
        self.run = (0, 0, 0);
        self.need = QUIET_RUN;
        self.tries = 0;
    }
}

impl Canvas {
    fn new(w: u16, h: u16) -> Self {
        let (cols, rows) = ((w as usize).div_ceil(8), (h as usize).div_ceil(8));
        Canvas {
            cols,
            qp: vec![0; cols * rows],
            changed: vec![0; cols * rows],
            blurred: 0,
            next: 0,
            due: u64::MAX,
            cost: REFINE_COST_START,
        }
    }

    /// A picture of plain video replaced it.
    fn clear(&mut self) {
        self.qp.fill(0);
        self.blurred = 0;
        self.due = u64::MAX;
    }

    /// A whole picture sent once replaced it.
    fn blur(&mut self, now_us: u64) {
        self.qp.fill(RATE_CONTROLLED);
        self.changed.fill((now_us / 1000) as u32);
        self.blurred = self.qp.len();
        self.due = self.due.min(now_us + REFINE_AFTER_US);
    }

    fn set(&mut self, i: usize, qp: u8, now_us: u64) {
        match (self.qp[i] > REFINE_QP, qp > REFINE_QP) {
            (false, true) => {
                self.blurred += 1;
                self.due = self.due.min(now_us + REFINE_AFTER_US);
            }
            (true, false) => self.blurred -= 1,
            _ => {}
        }
        self.qp[i] = qp;
        self.changed[i] = (now_us / 1000) as u32;
    }

    /// The viewer pasted `packet` (a region packet as sent, on a `w`×`h` canvas): its copies are
    /// as sharp as `qp` now, its moves as the blocks they came from.
    fn mark(&mut self, packet: &[u8], w: u16, h: u16, qp: u8, now_us: u64) {
        let Some(base) = packet.get(4..8) else { return };
        let base = u32::from_le_bytes(base.try_into().unwrap());
        let Some(update) = regions::Update::decode(packet, (w as u32, h as u32), base.wrapping_add(1)) else { return };
        // Moves read the canvas as it was before the packet.
        let mut moved = Vec::new();
        for m in &update.plan.moves {
            let (dx, dy) = (m.src_x as i64 - m.dst.x as i64, m.src_y as i64 - m.dst.y as i64);
            for (i, r) in blocks(self.cols, m.dst) {
                let (x, y) = (r.x as i64 + dx, r.y as i64 + dy);
                let mut worst = 0;
                for by in y / 8..=(y + r.h as i64 - 1) / 8 {
                    for bx in x / 8..=(x + r.w as i64 - 1) / 8 {
                        worst = worst.max(self.qp[by as usize * self.cols + bx as usize]);
                    }
                }
                moved.push((i, worst));
            }
        }
        for (i, q) in moved {
            self.set(i, q, now_us);
        }
        for c in &update.plan.copies {
            for (i, _) in blocks(self.cols, c.dst) {
                self.set(i, qp, now_us);
            }
        }
    }

    /// Up to `most` blurred blocks unchanged for [`REFINE_AFTER_US`], in raster order (on a
    /// `w`×`h` canvas); and when to look again.
    fn settled(&mut self, most: usize, w: u16, h: u16, now_us: u64) -> Vec<Rect> {
        let now = (now_us / 1000) as u32;
        let after = (REFINE_AFTER_US / 1000) as u32;
        let mut out = Vec::new();
        let mut soonest = u32::MAX; // ms
        for (i, (&qp, &changed)) in self.qp.iter().zip(&self.changed).enumerate() {
            if qp <= REFINE_QP {
                continue;
            }
            let age = now.wrapping_sub(changed);
            if age < after {
                soonest = soonest.min(after - age);
            } else if out.len() == most {
                soonest = 0;
            } else {
                let (x, y) = (i % self.cols * 8, i / self.cols * 8);
                out.push(Rect { x: x as u16, y: y as u16, w: (w as usize - x).min(8) as u16, h: (h as usize - y).min(8) as u16 });
            }
        }
        // The ones taken are due again if their picture doesn't make it.
        self.due = match soonest {
            u32::MAX if out.is_empty() => u64::MAX,
            u32::MAX => now_us + REFINE_AFTER_US,
            ms => now_us + ms as u64 * 1000,
        };
        out
    }

    /// A refinement of `bytes` went out: the next waits as long as the share of `kbps` needs to
    /// carry it.
    fn spent(&mut self, bytes: u64, kbps: u32, now_us: u64) {
        let share = bytes * 800_000 / (kbps.max(1) as u64 * REFINE_SHARE);
        self.next = now_us + if bytes * 2 < refine_budget(kbps) { share.max(REFINE_EVERY_US) } else { share };
    }

    fn learn(&mut self, bytes: u64, pixels: u64) {
        if pixels >= 4096 {
            self.cost = (self.cost * 3 + bytes * 65536 / pixels) / 4;
        }
    }
}

/// The 8 px blocks of `r` (on the grid): index in a canvas `cols` blocks wide, and the block.
fn blocks(cols: usize, r: Rect) -> impl Iterator<Item = (usize, Rect)> {
    let (x0, x1) = (r.x as usize / 8, (r.x as usize + r.w as usize).div_ceil(8));
    let (y0, y1) = (r.y as usize / 8, (r.y as usize + r.h as usize).div_ceil(8));
    let (right, bottom) = (r.x as usize + r.w as usize, r.y as usize + r.h as usize);
    (y0..y1).flat_map(move |by| {
        (x0..x1).map(move |bx| {
            let (x, y) = (bx * 8, by * 8);
            (by * cols + bx, Rect { x: x as u16, y: y as u16, w: (right - x).min(8) as u16, h: (bottom - y).min(8) as u16 })
        })
    })
}

/// A full-size picture of which the viewer pastes only the listed blocks: the copies' sources are
/// their destinations.
fn masked(job: &mut Job) {
    let Some(plan) = &mut job.plan else { return };
    let h = &mut plan.header;
    h[16] = Route::Masked as u8;
    h[17] = 0;
    let moves = u16::from_le_bytes([h[12], h[13]]) as usize;
    for at in (18 + 12 * moves..h.len()).step_by(12) {
        h.copy_within(at + 4..at + 8, at);
    }
    job.atlas = None;
}

/// What a refinement picture carries at most (bytes): a twentieth of a second of the share.
fn refine_budget(kbps: u32) -> u64 {
    kbps as u64 * REFINE_SHARE / 16
}

/// The changes from `prev` to `cur` (`tiered`: as [`RegionCoder::new`]'s).
pub fn analyze(tiered: bool, prev: Nv12, cur: Nv12) -> Option<Plan> {
    if tiered { regions::analyze_tiered(prev, cur) } else { regions::analyze(prev, cur) }
}

/// The pixels an atlas picture carries (its copies).
fn pixels(plan: &Plan) -> u64 {
    plan.copies.iter().map(|c| c.dst.w as u64 * c.dst.h as u64).sum()
}

/// Plain pictures or region updates. Plain video stays the default when it already reaches the
/// session's target frame rate (switching only when region updates genuinely save bitrate). When
/// full-size encoding falls short of `target_fps` on localized updates (such as dragging a window
/// at 4K 120/144 Hz), the FPS gap drives switching to region updates early and allows them up to
/// `stream_kbps` for as long as they deliver higher frame throughput than plain video could.
struct Chooser {
    mode: Mode,
    win: Option<Window>,
    /// Don't measure the next picture.
    skip: bool,
    /// Cold-start atlas IDRs left to discount in a newly entered `Mode::Regions` trial.
    cold_idrs: u8,
    /// Target frame rate and bitrate ceiling of the session (0 = unspecified).
    target_fps: u32,
    stream_kbps: u64,
    /// Current `Mode::Regions` turn was entered to close an FPS deficit of `Mode::Plain`.
    for_fps: bool,
    /// Last measured `Mode::Plain` frame rate and whether it fell short of `target_fps`.
    plain_fps: Option<(u64, bool)>,
    /// Separate cooldown when an FPS-driven trial exceeded `stream_kbps` or failed to raise FPS.
    fps_next: u64,
    fps_backoff: u64,
    /// The rate (kbit/s) since the last switch, the windows averaged.
    rate: Option<u64>,
    /// After a switch: the rate of the mode left, the first window is judged by it.
    left: Option<u64>,
    /// After a switch to region updates: the estimate (uncorrected) it was made on.
    trial: Option<u64>,
    /// The plain rate measured last, and the region updates' rate (or estimate) it was measured
    /// against.
    plain: Option<(u64, u64)>,
    /// Per mode: no switch to it before (unless it clearly wins), and how long the next wait is.
    next: [u64; 2],
    backoff: [u64; 2],
    last_switch: Option<u64>,
    /// What region updates saved in this turn (kbit/s × µs; less than 0: cost more).
    credit: i64,
    /// Region updates' per-frame rate over the estimate made from plain pictures (‰, >= 1000).
    k: u64,
    /// Atlas bytes per changed pixel (× 65536).
    atlas_cost: u64,
    switches: u32,
}

#[derive(Clone, Copy)]
struct Window {
    start: u64,
    last_us: u64,
    bytes: u64,
    frames: u32,
    offered: u32,
    still: u32,
    /// Plain pictures compared with the one before (while encoding: not quite the ones counted
    /// in `frames`), what region updates would have sent for them, and how many of those send a
    /// whole capture too (as much as an average plain picture).
    estimated: u32,
    shadow: u64,
    whole: u32,
    local: u32,
}

impl Window {
    fn at(start: u64) -> Self {
        Window { start, last_us: start, bytes: 0, frames: 0, offered: 0, still: 0, estimated: 0, shadow: 0, whole: 0, local: 0 }
    }

    /// What region updates would have sent (bytes) for the pictures counted.
    fn guess(&self) -> Option<u64> {
        if self.estimated == 0 || self.frames == 0 {
            return None;
        }
        let shadow = self.shadow + self.whole as u64 * self.bytes / self.frames as u64;
        Some(shadow * self.frames as u64 / self.estimated as u64)
    }

    /// Shortfall (‰, 0..1000) below demanded frame rate `min(target_fps, offered_fps)`.
    /// Slow content (`offered == achieved < target_fps`) has 0 shortfall.
    fn fps_gap_permil(&self, dt: u64, target_fps: u32) -> u64 {
        if target_fps == 0 || dt < 40_000 || self.frames == 0 {
            return 0;
        }
        let target_frames = (target_fps as u64 * dt).div_ceil(1_000_000).max(1);
        let demanded = (self.offered as u64).min(target_frames);
        let achieved = (self.frames + self.still) as u64;
        if demanded <= achieved {
            return 0;
        }
        (demanded - achieved) * 1000 / demanded
    }
}

impl Chooser {
    fn new() -> Self {
        Chooser {
            mode: Mode::Plain,
            win: None,
            skip: false,
            cold_idrs: 0,
            target_fps: 0,
            stream_kbps: 0,
            for_fps: false,
            plain_fps: None,
            fps_next: 0,
            fps_backoff: SETTLE_US,
            rate: None,
            left: None,
            trial: None,
            plain: None,
            next: [0; 2],
            backoff: [BACKOFF_MIN_US; 2],
            last_switch: None,
            credit: 0,
            k: 1000,
            atlas_cost: ATLAS_COST_START,
            switches: 0,
        }
    }

    fn note_offered(&mut self, frames: u32) {
        if let Some(w) = &mut self.win {
            w.offered = w.offered.saturating_add(frames);
        }
    }

    fn note_still(&mut self) {
        if let Some(w) = &mut self.win {
            w.still = w.still.saturating_add(1);
        }
    }

    fn take_cold_atlas_idr(&mut self) -> bool {
        if self.left.is_some() && self.cold_idrs > 0 {
            self.cold_idrs -= 1;
            true
        } else {
            false
        }
    }

    fn count(&mut self, bytes: u64, idr: bool, now: u64) {
        if std::mem::take(&mut self.skip) || idr {
            // The window starts again at the next picture.
            self.win = None;
            return;
        }
        if let Some(w) = &mut self.win {
            w.bytes += bytes;
            w.frames += 1;
            if now > w.last_us {
                w.last_us = now;
            }
        }
    }

    fn estimated(&mut self, bytes: u64, whole: bool, local: bool) {
        if let Some(w) = &mut self.win {
            w.estimated += 1;
            w.local += local as u32;
            w.shadow += bytes;
            w.whole += whole as u32;
        }
    }

    fn learn(&mut self, bytes: u64, pixels: u64, intra: bool) {
        if pixels > 0 {
            let cost = (bytes * 65536 / pixels).min(4 << 16);
            // Don't let a one-time intra keyframe inflate the steady P-frame cost guess upward.
            if !intra || cost < self.atlas_cost {
                self.atlas_cost = (self.atlas_cost * 7 + cost) / 8;
            }
        }
    }

    /// The plain-video rate (kbit/s) region updates are compared against for bitrate savings.
    fn plain_bar(&self) -> Option<u64> {
        match (self.mode, self.left) {
            (_, Some(left)) => Some(left),
            (Mode::Regions, None) => self.plain.map(|(p, _)| p),
            (Mode::Plain, None) => None,
        }
    }

    /// The rate (kbit/s) the mode in use is held to now: `stream_kbps` while region updates are
    /// closing a frame-rate gap, else the other mode's rate.
    fn bar(&self) -> Option<u64> {
        let base = self.plain_bar();
        if self.mode == Mode::Regions && self.for_fps && self.stream_kbps > 0 {
            Some(self.stream_kbps.max(base.unwrap_or(0)))
        } else {
            base
        }
    }

    /// Before each picture: closes the window once it is long enough (or already over the bar, or
    /// when a frame-rate gap demands switching sooner), and decides. `ready`: region updates can be
    /// tried (their encoders are there).
    fn tick(&mut self, now: u64, ready: bool) {
        let Some(w) = self.win else {
            self.win = Some(Window::at(now));
            return;
        };
        let dt = now.saturating_sub(w.start);
        let credit = if self.mode == Mode::Regions && !self.for_fps { self.credit.max(0) as u64 } else { 0 };
        let over = w.frames >= WINDOW_MIN_FRAMES / 2
            && self.bar().is_some_and(|bar| w.bytes * 8_000 * 20 > bar.saturating_mul(WINDOW_US * 21) + credit * 20);

        let gap = if self.mode == Mode::Plain { w.fps_gap_permil(dt, self.target_fps) } else { 0 };
        let local_updates = w.estimated >= 4 && w.local * 4 >= w.estimated * 3;
        let fps_need = if local_updates && gap >= 80 { gap } else { 0 };
        let gap_window = WINDOW_US.saturating_sub(fps_need * 1_200).max(80_000);
        let gap_ready = fps_need > 0 && dt >= gap_window && w.offered >= WINDOW_MIN_FRAMES && w.frames >= 4;

        if dt < WINDOW_US && !over && !gap_ready {
            return;
        }
        if w.frames < WINDOW_MIN_FRAMES && !over && !gap_ready {
            // Keep accumulating intermittent desktop updates (e.g. 10-15 fps scrolling/typing)
            // instead of wiping the window every 500 ms; reset only once the screen goes idle.
            if w.frames == 0 || now.saturating_sub(w.last_us) > WINDOW_US || dt >= WINDOW_US * 4 {
                self.win = Some(Window::at(now));
            }
            return;
        }
        self.win = Some(Window::at(now));
        let r = w.bytes * 8_000 / dt.max(1);
        let fps_now = w.frames as u64 * 1_000_000 / dt.max(1);
        let rate = if over { r } else { self.rate.map_or(r, |old| (old + r) / 2) };
        self.rate = Some(rate);
        if let (Mode::Regions, Some(plain)) = (self.mode, self.plain_bar()) {
            let saved = (plain * dt) as i64 - (w.bytes * 8_000) as i64;
            let cap = plain.max(4_000) * CREDIT_US;
            self.credit = (self.credit + saved).min(cap as i64);
        }
        let settled = self.last_switch.is_none_or(|t| now >= t + SETTLE_US);
        match self.mode {
            Mode::Regions => {
                let fps_gain = self.for_fps
                    && self.stream_kbps > 0
                    && !over
                    && rate <= self.stream_kbps
                    && self.plain_fps.is_some_and(|(pfps, had_gap)| had_gap && fps_now > pfps * 11 / 10);
                if let Some(plain) = self.left.take() {
                    if let Some(guess) = self.trial.take() {
                        let measured = if over { w.bytes * 8_000 / dt.max(WINDOW_US) } else { rate };
                        let scaled_guess = match self.plain_fps {
                            Some((pfps, _)) if pfps > 0 && fps_now > pfps => guess * fps_now / pfps,
                            _ => guess,
                        };
                        self.k = (measured * 1000 / scaled_guess.max(1)).clamp(1000, 8000);
                    }
                    self.plain = Some((plain, rate));
                    let close = close(rate, plain);
                    if rate <= plain {
                        if w.fps_gap_permil(dt, self.target_fps) >= 80 {
                            self.for_fps = false;
                        }
                        self.fps_backoff = SETTLE_US;
                        return self.judge(Mode::Regions, Mode::Plain, close, now);
                    }
                    if fps_gain {
                        self.fps_backoff = SETTLE_US;
                        self.backoff[Mode::Regions as usize] = BACKOFF_MIN_US;
                        return;
                    }
                    if self.for_fps {
                        self.for_fps = false;
                        self.fps_next = now + self.fps_backoff;
                        self.fps_backoff = (self.fps_backoff * 2).min(16_000_000);
                    }
                    return self.judge(Mode::Plain, Mode::Regions, close, now);
                }
                if fps_gain {
                    return;
                }
                let plain_rate = self.plain.map_or(0, |(p, _)| p);
                if self.for_fps && (over || (self.stream_kbps > 0 && rate > self.stream_kbps) || rate > plain_rate) {
                    // Exceeded the stream budget, or costing more than plain without beating
                    // plain's frame rate: hold region updates to the plain bitrate bar again.
                    self.for_fps = false;
                    if over || (self.stream_kbps > 0 && rate > self.stream_kbps) {
                        self.fps_next = now + self.fps_backoff;
                        self.fps_backoff = (self.fps_backoff * 2).min(16_000_000);
                        self.switch(Mode::Plain, Some(rate), None, false, now);
                        return;
                    }
                }
                if rate < COMPARE_MIN_KBPS {
                    return;
                }
                let waited = settled && now >= self.next[Mode::Plain as usize];
                let go = match self.plain {
                    Some((plain, _)) if rate * 20 > plain * 21 => self.credit < 0 && (rate * 2 > plain * 3 || waited),
                    Some((_, then)) => waited && (rate * 2 < then || rate > then * 2),
                    None => waited,
                };
                if go {
                    self.switch(Mode::Plain, Some(rate), None, false, now);
                }
            }
            Mode::Plain => {
                let budget = self.stream_kbps.max(rate);
                if let Some(regions) = self.left.take() {
                    let raw_now = w.guess().map(|s| s * 8_000 / dt.max(1));
                    let guess_now = raw_now.map(|raw| raw * self.k / 1000);
                    self.plain_fps = Some((fps_now, fps_need > 0));
                    // If `Regions` left during a transient spike that already ended (`guess_now * 2 < regions`)
                    // and the current scene favours `Regions` (cheaper, or needed for target FPS),
                    // switch back without convicting `Regions` into exponential backoff.
                    if let (Some(raw), Some(g)) = (raw_now, guess_now) {
                        let cheaper = g * 20 < rate * 19;
                        let for_fps = !cheaper && fps_need > 0 && raw <= budget && now >= self.fps_next;
                        if g * 2 < regions && (cheaper || for_fps) {
                            self.plain = Some((rate, g));
                            self.backoff[Mode::Regions as usize] = BACKOFF_MIN_US;
                            self.switch(Mode::Regions, Some(rate), Some(raw), for_fps, now);
                            return;
                        }
                    }
                    self.plain = Some((rate, regions));
                    let close = close(rate, regions);
                    if rate >= regions {
                        return self.judge(Mode::Regions, Mode::Plain, close, now);
                    }
                    self.judge(Mode::Plain, Mode::Regions, close, now);
                    return;
                }
                self.plain_fps = Some((fps_now, fps_need > 0));
                let Some(shadow) = w.guess() else {
                    self.plain = Some((rate, self.plain.map_or(rate, |(_, then)| then)));
                    return;
                };
                let raw = shadow * 8_000 / dt.max(1);
                let regions = Mode::Regions as usize;
                if self.k > 1000 && now >= self.next[regions] && raw * self.k / 1000 * 20 >= rate * 19 {
                    self.k = 1000 + (self.k - 1000) / 4;
                    if raw * self.k / 1000 * 20 >= rate * 19 {
                        self.next[regions] = now + BACKOFF_MIN_US;
                    }
                }
                let guess = raw * self.k / 1000;
                self.plain = Some((rate, guess));
                let clear = guess * 2 < rate;
                let bitrate_win = guess * 20 < rate * 19 && settled && (clear || now >= self.next[regions]);
                let gap_settle = SETTLE_US * 100 / (100 + fps_need * 3);
                let fps_win = fps_need > 0
                    && raw <= budget
                    && now >= self.fps_next
                    && self.last_switch.is_none_or(|t| now >= t + gap_settle);
                if ready && (bitrate_win || fps_win) {
                    self.switch(Mode::Regions, Some(rate), Some(raw), fps_win && !bitrate_win, now);
                }
            }
        }
    }

    /// A switch was judged: `winner` is used, `loser` waits longer than last time before it's tried
    /// (a plain rate measured is believed as long); much longer if they cost about the same (`close`):
    /// trying again would gain little.
    fn judge(&mut self, winner: Mode, loser: Mode, close: bool, now: u64) {
        let l = loser as usize;
        self.next[l] = now + self.backoff[l];
        self.backoff[l] = (self.backoff[l] * if close { 4 } else { 2 }).min(BACKOFF_MAX_US);
        self.backoff[winner as usize] = BACKOFF_MIN_US;
        if self.mode != winner {
            self.switch(winner, None, None, false, now);
        }
    }

    fn switch(&mut self, to: Mode, left: Option<u64>, trial: Option<u64>, for_fps: bool, now: u64) {
        self.mode = to;
        self.left = left;
        self.trial = trial;
        self.for_fps = to == Mode::Regions && for_fps;
        self.cold_idrs = if to == Mode::Regions { MAX_ATLAS as u8 } else { 0 };
        self.rate = None;
        self.credit = 0;
        self.win = Some(Window::at(now));
        self.skip = to == Mode::Plain;
        self.last_switch = Some(now);
        self.switches += 1;
    }

    /// `mode plain (2 switches) plain 21.5 Mbit/s est ×1.8`
    fn summary(&mut self) -> String {
        let mode = match self.mode {
            Mode::Regions => "regions",
            Mode::Plain => "plain",
        };
        let mut out = format!("mode {mode} ({} switches)", std::mem::take(&mut self.switches));
        if let Some((p, _)) = self.plain {
            out += &format!(" plain {:.1} Mbit/s", p as f64 / 1000.0);
        }
        if let Some(r) = self.rate {
            out += &format!(" now {:.1} Mbit/s", r as f64 / 1000.0);
        }
        out + &format!(" est ×{:.1} atlas {:.3} B/px", self.k as f64 / 1000.0, self.atlas_cost as f64 / 65536.0)
    }
}

/// Two rates within 10% of each other.
fn close(a: u64, b: u64) -> bool {
    a.max(b) * 10 <= a.min(b) * 11
}

/// An atlas encoder's share: twice its area's share of the stream (its pictures are new blocks,
/// little to predict from), at least `ATLAS_MIN_KBPS`, at most the stream's.
fn atlas_kbps(kbps: u32, (aw, ah): (u16, u16), (w, h): (u16, u16)) -> u32 {
    let share = kbps as u64 * aw as u64 * ah as u64 * 2 / (w as u64 * h as u64).max(1);
    (share as u32).max(ATLAS_MIN_KBPS).min(kbps)
}

#[cfg(test)]
mod tests;
