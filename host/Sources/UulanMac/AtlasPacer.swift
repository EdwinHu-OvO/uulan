/// Estimates the hardware HEVC media engine's sustainable pixel throughput across full-size,
/// single-atlas and dual-atlas pictures, and schedules just-in-time admission of the next capture
/// while a ticket is encoding so the ASIC stays saturated without building an internal VT queue.
/// Owned by RegionEncoder under outputLock. All timestamps use the same monotonic clock.
struct AtlasPacer {
    enum Admission: Equatable {
        case now
        case afterUs(Int)
        case onCompletion
    }

    private static let smallPixelCutoff = 512 * 384

    private var lastDone: UInt64 = 0
    /// Fixed per-picture VT / hardware command overhead (µs).
    private var baseUs: UInt64 = 750
    /// Inverse ASIC pixel bandwidth in picoseconds per pixel (µs per Megapixel).
    private var psPerPx: UInt64 = 1_250
    /// Closed-loop headroom multiplier (‰) driven by observed VT queue wait.
    private var headroomPermil: UInt64 = 1_050
    /// CPU region analysis + atlas packing time (µs).
    private var preparation: UInt64 = 1_000
    private var samples = 0
    private var hasPixelSample = false
    private var regionSamples = 0
    private var overloadStreak = 0
    private var drainOne = false

    static func budget(_ fps: Int) -> UInt64 {
        // A very high requested FPS is a throughput probe. Avoid treating every callback
        // as a stall on that account. This does not throttle the capture rate.
        max(4_000, 1_000_000 / UInt64(max(1, fps)))
    }

    /// Current sustainable ASIC pixel throughput estimate in Megapixels/s.
    var estimatedBandwidthMpps: Int {
        let effPs = max(1, psPerPx * headroomPermil / 1_000)
        return Int(1_000_000 / effPs)
    }

    /// Predicted hardware ASIC service duration (µs) for `pixels` across `pictures` VT submissions.
    func predictServiceUs(pixels: Int, pictures: Int = 1) -> UInt64 {
        let pics = UInt64(max(1, pictures))
        let px = UInt64(max(0, pixels))
        let raw = baseUs * pics + px * psPerPx / 1_000_000
        return max(300, raw * headroomPermil / 1_000)
    }

    mutating func resetPipeline() {
        lastDone = 0
        headroomPermil = 1_050
        overloadStreak = 0
        drainOne = false
    }

    /// Records a completed hardware ticket and returns true hardware service duration (µs),
    /// excluding time spent queued behind an earlier ticket in VideoToolbox.
    @discardableResult
    mutating func observe(
        pixels: Int,
        pictures: Int = 1,
        prepareUs: UInt64,
        submitUs: UInt64,
        doneUs: UInt64,
        key: Bool,
        region: Bool = true,
        fps: Int
    ) -> UInt64 {
        if lastDone > 0 && submitUs > lastDone + 250_000 {
            resetPipeline()
        }
        // With two tickets in VT the overlapping part is queue time, not hardware service.
        let begin = max(submitUs, lastDone)
        lastDone = max(lastDone, doneUs)
        drainOne = false
        let busy = doneUs > begin ? doneUs - begin : 0
        guard !key, pixels > 0, busy > 0, busy < 100_000, doneUs >= submitUs, doneUs - submitUs < 120_000 else {
            return busy
        }

        let pics = UInt64(max(1, pictures))
        let px = UInt64(pixels)
        if pixels <= Self.smallPixelCutoff && pictures == 1 {
            let pxEst = px * psPerPx / 1_000_000
            let rawBase = busy > pxEst ? busy - pxEst : busy / 2
            let clamped = min(max(rawBase, 200), 2_500)
            baseUs = samples == 0 ? clamped : (baseUs * 7 + clamped) / 8
        }
        let overhead = baseUs * pics
        if pixels >= Self.smallPixelCutoff || busy > overhead + 400 {
            let net = busy > overhead ? busy - overhead : busy / 2
            let obsPs = min(max(net * 1_000_000 / px, 250), 20_000)
            if !hasPixelSample {
                psPerPx = obsPs
                hasPixelSample = true
            } else if obsPs > psPerPx {
                // React quickly when ASIC slows down or complexity spikes to avoid queue buildup.
                psPerPx = (psPerPx * 2 + obsPs) / 3
            } else {
                psPerPx = (psPerPx * 7 + obsPs) / 8
            }
        }
        if region && prepareUs < 50_000 {
            preparation = regionSamples == 0 ? prepareUs : (preparation * 4 + prepareUs) / 5
            regionSamples += 1
        }
        samples += 1

        let queued = begin - submitUs
        let frameBudget = Self.budget(fps)
        let congested = queued > max(1_800, busy / 2)
            || (queued > 800 && doneUs - submitUs > max(frameBudget * 3 / 2, busy + 2_500))
        if congested {
            headroomPermil = min(1_450, headroomPermil + 60)
            overloadStreak += 1
            if overloadStreak >= 4 {
                drainOne = true
                overloadStreak = 0
            }
        } else {
            overloadStreak = max(0, overloadStreak - 1)
            if queued < 900 {
                headroomPermil = max(1_020, headroomPermil - 10)
            }
        }
        return busy
    }

    func admission(
        inFlightPixels: Int,
        inFlightPictures: Int = 1,
        submitUs: UInt64,
        nextRegion: Bool = true,
        nowUs: UInt64,
        fps: Int,
        backlogUs: UInt64
    ) -> Admission {
        let frameBudget = Self.budget(fps)
        if backlogUs >= frameBudget { return .onCompletion }
        let expected = predictServiceUs(pixels: inFlightPixels, pictures: inFlightPictures)
        let stallLimit = max(frameBudget * 2, samples > 0 ? expected * 2 + 4_000 : frameBudget * 2)
        if nowUs >= submitUs + stallLimit { return .onCompletion }
        if drainOne { return .onCompletion }
        guard samples > 0 else { return .now }

        let rawLead: UInt64 = nextRegion ? (preparation + 700) : 1_800
        let lead: UInt64
        if backlogUs >= frameBudget / 2 {
            let half = max(1, frameBudget - frameBudget / 2)
            let left = frameBudget > backlogUs ? frameBudget - backlogUs : 0
            lead = rawLead * left / half
        } else {
            lead = rawLead
        }
        let inFlightStart = max(submitUs, lastDone)
        let expectedDone = inFlightStart + expected
        guard expectedDone > lead else { return .now }
        let due = expectedDone - lead
        return due > nowUs + 200 ? .afterUs(Int(due - nowUs)) : .now
    }
}
