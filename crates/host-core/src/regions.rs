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

use uulan_core::regions::{self, Nv12, Plan, Route};

/// Atlas encoders open at once (the viewer keeps as many decoders).
pub const MAX_ATLAS: usize = 3;
/// An atlas size whose encoder couldn't be opened isn't tried again for this long.
const RETRY_US: u64 = 5_000_000;
/// The least an atlas encoder gets (kbit/s): a few glyphs at a time still need a sharp picture.
const ATLAS_MIN_KBPS: u32 = 4_000;
/// Atlas pictures are encoded at a fixed QP, not by the encoder's rate control: their blocks are
/// sent once and never refined, so they must come out sharp however few of them change (a rate
/// spread over 120 small pictures a second leaves each too few bits). This QP at best, raised
/// while the packets run over the stream's rate.
pub const ATLAS_QP_MIN: u8 = 24;
pub const ATLAS_QP_MAX: u8 = 40;
/// How often the atlas QP is reconsidered.
const QP_WINDOW_US: u64 = 250_000;

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// The screen didn't change: nothing to send, the base stays.
    Still,
    /// A complete packet (moves only, or a few blocks inline): no encoder.
    Packet(Vec<u8>),
    Encode(Job),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Job {
    /// The atlas size, or None for the full-size encoder (the whole capture).
    pub atlas: Option<(u16, u16)>,
    pub kbps: u32,
    /// Start this picture with an IDR.
    pub key: bool,
    /// An atlas picture's fixed QP (0: the encoder's rate control, at `kbps`).
    pub qp: u8,
    /// Atlas encoders to close first.
    pub close: Vec<(u16, u16)>,
    /// The stream's rate (the full-size encoder's).
    stream_kbps: u32,
    /// None: a plain full picture (no region header).
    plan: Option<PlanBytes>,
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
}

/// Packets and bytes per route (`Route as usize`) since the last `take_stats`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RouteStats {
    pub packets: [u32; 6],
    pub bytes: [u64; 6],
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
        out.join(" ")
    }
}

impl RegionCoder {
    pub fn new(w: u16, h: u16, tiered: bool) -> Self {
        RegionCoder {
            w,
            h,
            tiered,
            base: None,
            full_key: true,
            tracks: Vec::new(),
            retry: Vec::new(),
            qp: ATLAS_QP_MIN,
            sent: None,
            stats: RouteStats::default(),
        }
    }

    pub fn size(&self) -> (u16, u16) {
        (self.w, self.h)
    }

    /// `prev`: the capture sent last (None after a keyframe request or a failure: a full IDR).
    pub fn plan(&mut self, prev: Option<Nv12>, cur: Nv12, force_key: bool, kbps: u32, now_us: u64) -> Step {
        if force_key {
            self.full_key = true;
        }
        self.steer(kbps, now_us);
        let base = match (self.base, prev) {
            (Some(b), Some(_)) if !self.full_key => b,
            _ => return Step::Encode(self.full(kbps)),
        };
        let prev = prev.unwrap();
        let plan = match if self.tiered { regions::analyze_tiered(prev, cur) } else { regions::analyze(prev, cur) } {
            Some(p) => p,
            None => return Step::Encode(self.full(kbps)),
        };
        match plan.route {
            Route::Still => {
                self.stats.add(Route::Still as u8, 0);
                return Step::Still;
            }
            Route::Full => return Step::Encode(self.full(kbps)),
            Route::Moves => {
                let bytes = plan.header(base, self.w, self.h);
                self.stats.add(Route::Moves as u8, bytes.len());
                self.count(bytes.len());
                return Step::Packet(bytes);
            }
            _ => {}
        }
        if let Some(bytes) = regions::inline(&plan, cur, base) {
            self.stats.add(bytes[16], bytes.len());
            self.count(bytes.len());
            return Step::Packet(bytes);
        }
        self.retry.retain(|&(_, until)| until > now_us);
        let mut plan = plan;
        if plan.route == Route::Atlas {
            self.reuse(&mut plan);
        }
        let header = plan.header(base, self.w, self.h);
        let atlas = if plan.route == Route::Atlas { plan.dimensions(self.w, self.h) } else { None };
        let mut job =
            Job { atlas: None, kbps, key: self.full_key, qp: 0, close: Vec::new(), stream_kbps: kbps, plan: Some(PlanBytes { header }) };
        match atlas {
            Some(size) if !self.retry.iter().any(|&(s, _)| s == size) => {
                job.atlas = Some(size);
                job.kbps = atlas_kbps(kbps, size, (self.w, self.h));
                job.qp = self.qp;
                job.key = match self.tracks.iter().position(|t| t.size == size) {
                    Some(i) => {
                        let t = self.tracks.remove(i);
                        let key = t.key;
                        self.tracks.push(t);
                        key
                    }
                    None => {
                        while self.tracks.len() >= MAX_ATLAS {
                            job.close.push(self.tracks.remove(0).size);
                        }
                        self.tracks.push(Track { size, tier: plan.tier.unwrap_or(0), key: true });
                        true
                    }
                };
            }
            _ => masked(&mut job),
        }
        Step::Encode(job)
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

    fn full(&mut self, kbps: u32) -> Job {
        // The viewer's canvas is replaced: the next region packet is against this picture.
        self.full_key |= self.base.is_none();
        Job { atlas: None, kbps, key: self.full_key, qp: 0, close: Vec::new(), stream_kbps: kbps, plan: None }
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

    fn count(&mut self, bytes: usize) {
        if let Some((_, n)) = &mut self.sent {
            *n += bytes as u64;
        }
    }

    /// The atlas QP now (for the log).
    pub fn qp(&self) -> u8 {
        self.qp
    }

    /// Copies the changed blocks of `cur` into the atlas planes (`Job::atlas` sized).
    pub fn pack(&self, job: &Job, cur: Nv12, y: &mut [u8], ys: usize, uv: &mut [u8], uvs: usize) -> bool {
        let (Some(plan), Some(_)) = (&job.plan, job.atlas) else { return false };
        let Some(plan) = self.atlas_plan(&plan.header) else { return false };
        regions::pack(&plan, cur, y, ys, uv, uvs).is_some()
    }

    fn atlas_plan(&self, header: &[u8]) -> Option<Plan> {
        let base = u32::from_le_bytes(header.get(4..8)?.try_into().ok()?);
        regions::Update::atlas_header(header, self.w, self.h, base)
    }

    /// The atlas encoder for `job` couldn't be opened (or packed): the picture goes to the
    /// full-size encoder as a masked one, and that size isn't tried again for a while.
    pub fn unavailable(&mut self, job: &mut Job, now_us: u64) {
        let Some(size) = job.atlas.take() else { return };
        self.tracks.retain(|t| t.size != size);
        self.retry.push((size, now_us + RETRY_US));
        masked(job);
        job.key = self.full_key;
        job.kbps = job.stream_kbps;
        job.qp = 0;
    }

    /// The encoder failed on `job`: it starts over with an IDR (the platform reopens it).
    pub fn failed(&mut self, job: &Job) {
        match job.atlas {
            Some(size) => self.tracks.retain(|t| t.size != size),
            None => self.full_key = true,
        }
    }

    /// The packet for `job` from its encoder's access unit. None if an IDR was due and this
    /// isn't one.
    pub fn finish(&mut self, job: Job, au: &[u8], key: bool) -> Option<Packet> {
        if job.key && !key {
            self.failed(&job);
            return None;
        }
        match job.atlas {
            Some(size) => {
                if let Some(t) = self.tracks.iter_mut().find(|t| t.size == size) {
                    t.key = false;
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
        self.count(au.len() + job.plan.as_ref().map_or(0, |p| p.header.len()));
        match job.plan {
            None => {
                self.stats.add(Route::Full as u8, au.len());
                Some(Packet { data: au.to_vec(), key, region: false })
            }
            Some(PlanBytes { mut header }) => {
                if key {
                    header[17] |= 1;
                }
                header.extend_from_slice(au);
                self.stats.add(header[16], header.len());
                Some(Packet { data: header, key: false, region: true })
            }
        }
    }

    pub fn take_stats(&mut self) -> RouteStats {
        std::mem::take(&mut self.stats)
    }

    /// The packet just sent has frame id `id`: its capture is the next base.
    pub fn commit(&mut self, id: u32) {
        self.base = Some(id);
    }

    /// The viewer lost the canvas (a keyframe request): start over with a full IDR.
    pub fn reset(&mut self) {
        self.base = None;
        self.full_key = true;
    }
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

/// An atlas encoder's share: twice its area's share of the stream (its pictures are new blocks,
/// little to predict from), at least `ATLAS_MIN_KBPS`, at most the stream's.
fn atlas_kbps(kbps: u32, (aw, ah): (u16, u16), (w, h): (u16, u16)) -> u32 {
    let share = kbps as u64 * aw as u64 * ah as u64 * 2 / (w as u64 * h as u64).max(1);
    (share as u32).max(ATLAS_MIN_KBPS).min(kbps)
}

#[cfg(test)]
mod tests;
