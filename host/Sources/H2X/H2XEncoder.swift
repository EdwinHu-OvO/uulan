import CH2X
import CoreMedia
import CoreVideo
import Foundation

/// Standalone, zero-GPU, async-pipelined H2X (Half-height 2x) encoder.
///
/// Accepts full-resolution NV12 (`420v`/`420f`) `CVPixelBuffer` frames from any capture thread
/// without blocking ("newest frame wins"), packs them on a single dedicated `userInteractive`
/// thread with ARM64 NEON + `AudioWorkIntervalCreate` CLPC boost, and feeds Apple Silicon's
/// hardware `HEVC_Main444_AutoLevel` media engine at `W x H/2` with just-in-time pacing.
public final class H2XEncoder {
    public typealias OutputHandler = (H2XEncodedFrame) -> Void

    public let config: H2XConfig
    /// Optional closure returning current network send backlog in microseconds.
    public var sendBacklogUs: (() -> UInt64)?

    private var session: H2XSession?
    private let onFrame: OutputHandler

    private let lock = NSLock()
    private var inFlight = 0
    private var forceKeyGen: UInt64 = 1
    private var inFlightKeyGen: UInt64 = 0
    private var satisfiedKeyGen: UInt64 = 0
    private var nextIdValue: UInt32
    private var pendingRate: (fps: Int?, kbps: Int?)?
    private var pending: (CVPixelBuffer, CMTime, UInt64, UInt64)? // (pb, pts, captureUs, enqueuedUs)

    // JIT pacing state (lock).
    private var lastSubmitUs: UInt64 = 0
    private var lastDoneUs: UInt64 = 0
    private var svcEstUs: UInt64 = 0

    // Stats (lock).
    private var statEncoded = 0
    private var statDropped = 0
    private var statSuperseded = 0
    private var statKeyframes = 0
    private var packSampler = H2XStageSampler(capacity: 512)
    private var encQueueSampler = H2XStageSampler(capacity: 512)
    private var encodeSampler = H2XStageSampler(capacity: 512)
    private var pipelineSampler = H2XStageSampler(capacity: 512)

    // Threading lifecycle.
    private var wakePending = false
    private let wake = DispatchSemaphore(value: 0)
    private let stoppedSem = DispatchSemaphore(value: 0)
    private var running = true
    private var invalidated = false
    private var thread: Thread?

    /// Frame id of the next emitted frame (allows monotonic continuation across resizes).
    public var nextFrameId: UInt32 {
        lock.lock(); defer { lock.unlock() }
        return nextIdValue
    }

    public init(config: H2XConfig, firstFrameId: UInt32 = 1, onFrame: @escaping OutputHandler) throws {
        self.config = config
        self.nextIdValue = max(1, firstFrameId)
        self.onFrame = onFrame
        self.session = try H2XSession(config: config)
        startThread()
    }

    deinit {
        invalidate()
    }

    /// Submits a full-resolution NV12 (`420v`/`420f`) frame. Never blocks the caller.
    public func submit(_ pixelBuffer: CVPixelBuffer, pts: CMTime, captureUs: UInt64) {
        guard CVPixelBufferGetWidth(pixelBuffer) == config.width,
              CVPixelBufferGetHeight(pixelBuffer) == config.height,
              H2XPixelBuffer.isNV12(pixelBuffer) else { return }
        let enqueuedUs = H2XClock.nowUs()
        lock.lock()
        guard running else {
            lock.unlock()
            return
        }
        if pending != nil {
            statDropped += 1
            statSuperseded += 1
        }
        pending = (pixelBuffer, pts, captureUs, enqueuedUs)
        let shouldSignal = inFlight < config.maxInFlight && !wakePending
        if shouldSignal { wakePending = true }
        lock.unlock()
        if shouldSignal { wake.signal() }
    }

    /// Dynamically updates target frame rate and/or bitrate without recreating the VT session.
    public func updateRate(fps: Int?, bitrateKbps: Int?) {
        lock.lock()
        guard running else {
            lock.unlock()
            return
        }
        let prev = pendingRate
        pendingRate = (fps: fps ?? prev?.fps, kbps: bitrateKbps ?? prev?.kbps)
        let shouldSignal = !wakePending
        if shouldSignal { wakePending = true }
        lock.unlock()
        if shouldSignal { wake.signal() }
    }

    /// Requests that the next encoded frame be an IDR keyframe.
    public func requestKeyframe() {
        lock.lock()
        forceKeyGen &+= 1
        lock.unlock()
    }

    /// Returns and resets interval statistics.
    public func takeIntervalStats() -> H2XIntervalStats {
        lock.lock()
        let encoded = statEncoded
        let dropped = statDropped
        let superseded = statSuperseded
        let keyframes = statKeyframes
        statEncoded = 0
        statDropped = 0
        statSuperseded = 0
        statKeyframes = 0
        let pack = packSampler.take()
        let eq = encQueueSampler.take()
        let enc = encodeSampler.take()
        let pipe = pipelineSampler.take()
        lock.unlock()
        return H2XIntervalStats(
            encoded: encoded, dropped: dropped, superseded: superseded, keyframes: keyframes,
            pack: pack, encQueue: eq, encode: enc, pipeline: pipe
        )
    }

    /// Stops the encode thread and drains/invalidates VideoToolbox safely.
    public func invalidate() {
        lock.lock()
        if invalidated {
            lock.unlock()
            return
        }
        invalidated = true
        running = false
        pending = nil
        pendingRate = nil
        let shouldSignal = !wakePending
        if shouldSignal { wakePending = true }
        lock.unlock()
        if shouldSignal { wake.signal() }
        _ = stoppedSem.wait(timeout: .now() + 2)
    }

    // MARK: - Private encode thread

    private func startThread() {
        let stoppedSem = self.stoppedSem
        let useWG = config.enableWorkgroupBoost
        let burstUs = config.workgroupBurstUs
        let maxInFlight = config.maxInFlight
        let jitLeadUs = config.jitLeadUs
        let backlogLimitUs = config.backlogLimitUs

        let t = Thread { [weak self] in
            defer { stoppedSem.signal() }
            let wg = useWG ? h2x_workgroup_join("h2x.pack") : nil
            defer { h2x_workgroup_leave(wg) }

            var timeoutUs = 0
            while true {
                guard let self else { return }
                if timeoutUs > 0 {
                    _ = self.wake.wait(timeout: .now() + .microseconds(timeoutUs))
                } else {
                    self.wake.wait()
                }
                timeoutUs = 0
                let backlogged = (self.sendBacklogUs?() ?? 0) > backlogLimitUs

                self.lock.lock()
                self.wakePending = false
                let run = self.running
                let rateUpdate = self.pendingRate
                self.pendingRate = nil
                var job: (CVPixelBuffer, CMTime, UInt64, UInt64)?
                if run && backlogged && self.pending != nil {
                    timeoutUs = 2_000
                } else if run && self.inFlight < maxInFlight && self.pending != nil {
                    var due: UInt64 = 0
                    if self.inFlight == 1 && jitLeadUs > 0 && self.svcEstUs > jitLeadUs {
                        due = max(self.lastSubmitUs, self.lastDoneUs) &+ self.svcEstUs &- jitLeadUs
                    }
                    let now = H2XClock.nowUs()
                    if now >= due {
                        job = self.pending
                        self.pending = nil
                    } else {
                        timeoutUs = Int(min(due - now, 50_000))
                    }
                }
                self.lock.unlock()

                if !run {
                    self.session?.close()
                    self.session = nil
                    return
                }
                if let ru = rateUpdate {
                    self.session?.updateRate(fps: ru.fps, bitrateKbps: ru.kbps)
                }
                if let (pb, pts, cap, enq) = job {
                    self.encodeOne(pb, pts: pts, captureUs: cap, enqueuedUs: enq, workgroup: wg, burstUs: burstUs)
                }
            }
        }
        t.name = "h2x.encode"
        t.qualityOfService = .userInteractive
        t.start()
        thread = t
    }

    private func encodeOne(
        _ pb: CVPixelBuffer,
        pts: CMTime,
        captureUs: UInt64,
        enqueuedUs: UInt64,
        workgroup: OpaquePointer?,
        burstUs: UInt64
    ) {
        guard let session else { return }
        let startUs = H2XClock.nowUs()
        let encQueueUs = startUs > enqueuedUs ? startUs - enqueuedUs : 0

        lock.lock()
        if inFlight >= config.maxInFlight {
            statDropped += 1
            lock.unlock()
            return
        }
        inFlight += 1
        let reqGen = forceKeyGen
        let needKey = (reqGen != satisfiedKeyGen) && (reqGen != inFlightKeyGen)
        if needKey { inFlightKeyGen = reqGen }
        encQueueSampler.record(encQueueUs)
        lock.unlock()

        h2x_workgroup_begin(workgroup, burstUs)
        let submitStartUs = H2XClock.nowUs()
        let packUs = session.encode(pb, pts: pts, key: needKey) { [weak self] result, measuredPackUs, vtDoneUs in
            self?.handleOutput(
                result: result,
                captureUs: captureUs,
                submitUs: submitStartUs &+ measuredPackUs,
                packUs: measuredPackUs,
                vtDoneUs: vtDoneUs,
                reqKeyGen: reqGen,
                requestedKey: needKey
            )
        }
        h2x_workgroup_end(workgroup)

        if let packUs {
            lock.lock()
            lastSubmitUs = submitStartUs &+ packUs
            packSampler.record(packUs)
            lock.unlock()
        } else {
            lock.lock()
            inFlight -= 1
            statDropped += 1
            if needKey && inFlightKeyGen == reqGen { inFlightKeyGen = 0 }
            let shouldSignal = running && pending != nil && !wakePending
            if shouldSignal { wakePending = true }
            lock.unlock()
            if shouldSignal { wake.signal() }
        }
    }

    private func handleOutput(
        result: (bytes: [UInt8], key: Bool)?,
        captureUs: UInt64,
        submitUs: UInt64,
        packUs: UInt64,
        vtDoneUs: UInt64,
        reqKeyGen: UInt64,
        requestedKey: Bool
    ) {
        lock.lock()
        inFlight -= 1
        let valid = result != nil
        let startUs = max(submitUs, lastDoneUs)
        let svcUs = vtDoneUs > startUs ? vtDoneUs - startUs : 0
        if valid && !requestedKey && svcUs > 0 && svcUs < 50_000 {
            svcEstUs = svcEstUs == 0 ? svcUs : (svcEstUs * 4 + svcUs) / 5
        }
        lastDoneUs = vtDoneUs
        if !valid && requestedKey && inFlightKeyGen == reqKeyGen {
            inFlightKeyGen = 0
        }
        let shouldWake = running && inFlight < config.maxInFlight && pending != nil && !wakePending
        if shouldWake { wakePending = true }
        lock.unlock()
        if shouldWake { wake.signal() }

        guard let (annexB, isKey) = result else { return }
        let handoffUs = H2XClock.nowUs()
        let encUs = vtDoneUs > submitUs ? vtDoneUs - submitUs : 0
        let pipeUs = handoffUs > captureUs ? handoffUs - captureUs : 0

        lock.lock()
        if isKey {
            if reqKeyGen > satisfiedKeyGen { satisfiedKeyGen = reqKeyGen }
            if inFlightKeyGen == reqKeyGen { inFlightKeyGen = 0 }
        } else if requestedKey && inFlightKeyGen == reqKeyGen {
            inFlightKeyGen = 0
        }
        let fid = nextIdValue
        nextIdValue &+= 1
        statEncoded += 1
        if isKey { statKeyframes += 1 }
        encodeSampler.record(encUs)
        pipelineSampler.record(pipeUs)
        lock.unlock()

        onFrame(H2XEncodedFrame(
            annexB: annexB,
            isKeyFrame: isKey,
            layout: config.layout,
            width: config.width,
            height: config.height,
            encodedWidth: config.encodedWidth,
            encodedHeight: config.encodedHeight,
            captureUs: captureUs,
            encodeDoneUs: handoffUs,
            packUs: packUs,
            encodeUs: encUs,
            frameId: fid
        ))
    }
}
