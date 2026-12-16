/// Schedules a *second capture* while an atlas is in flight. One capture may itself
/// contain two independent VT pictures. Never delay an idle encoder or queue a third capture.
/// Owned by RegionEncoder under outputLock. All timestamps use the same monotonic clock.
struct AtlasPacer {
    enum Admission: Equatable {
        case now
        case afterUs(Int)
        case onCompletion
    }

    private var pixels = 0
    private var lastDone: UInt64 = 0
    private var service: UInt64 = 0
    private var preparation: UInt64 = 0
    private var samples = 0
    private var pressure = 0
    private var serialLeft = 0

    private static func budget(_ fps: Int) -> UInt64 {
        // A very high requested FPS is a throughput probe. Avoid treating every callback
        // as a stall on that account. This does not throttle the capture rate.
        max(4_000, 1_000_000 / UInt64(max(1, fps)))
    }

    mutating func observe(pixels: Int, prepareUs: UInt64, submitUs: UInt64, doneUs: UInt64, key: Bool, fps: Int) {
        if pixels != self.pixels || submitUs > lastDone + 100_000 {
            self = AtlasPacer()
            self.pixels = pixels
        }
        // With two tickets in VT the overlapping part is queue time, not hardware service.
        let begin = max(submitUs, lastDone)
        lastDone = max(lastDone, doneUs)
        guard !key, doneUs > begin, doneUs - submitUs < 50_000, prepareUs < 50_000 else { return }
        let busy = doneUs - begin
        service = samples == 0 ? busy : (service * 4 + busy) / 5
        preparation = samples == 0 ? prepareUs : (preparation * 4 + prepareUs) / 5
        samples += 1
        if serialLeft > 0 {
            serialLeft -= 1
            return
        }
        // Repeated queueing past a frame budget: drain, then probe overlap again. A single
        // expensive picture with no queued time is a poor reason to turn off pipelining.
        let late = doneUs - submitUs > Self.budget(fps) && begin - submitUs > service / 2
        pressure = late ? pressure + 1 : max(0, pressure - 1)
        if pressure >= 3 {
            serialLeft = 6
            pressure = 0
        }
    }

    func admission(pixels: Int, submitUs: UInt64, nowUs: UInt64, fps: Int, backlogUs: UInt64) -> Admission {
        let budget = Self.budget(fps)
        if backlogUs >= budget || nowUs >= submitUs + budget * 2 { return .onCompletion }
        guard self.pixels == pixels, submitUs <= lastDone + 100_000 else { return .now }
        if serialLeft > 0 { return .onCompletion }
        // A timer on every small atlas can cost more than the work itself. Only defer
        // under measured pressure. A healthy pair should feed the ASIC immediately.
        guard pressure > 0 || backlogUs >= budget / 2 else { return .now }
        // Leave a margin for wakeup jitter. Delay only the start of planning. A completion
        // always wakes the planner early and capture may replace the pending buffer meanwhile.
        let lead = preparation + 800
        guard samples >= 4, service > lead else { return .now }
        let due = max(submitUs, lastDone) + service - lead
        return due > nowUs + 200 ? .afterUs(Int(due - nowUs)) : .now
    }
}
