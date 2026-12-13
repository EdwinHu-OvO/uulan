import CoreMedia
import CoreVideo
import Foundation
import UulanAppleCore

/// Serial worker with a replaceable latest-frame capture slot.
final class VideoEncoder {
    typealias Output = (_ data: [UInt8], _ key: Bool, _ captureUs: UInt64, _ encodeDoneUs: UInt64, _ frameId: UInt32, _ desktop: Bool) -> Void
    private struct Job {
        let buffer: CVPixelBuffer
        let captureUs: UInt64
        let enqueuedUs: UInt64
    }

    let width: Int
    let height: Int
    let hevc: Bool
    let chroma444: Bool
    private let codec: FFmpegEncoder?
    private let regions: HEVCRegionEncoder?
    private let output: Output
    private let desktop: DesktopEncoder?
    private let queuedSendUs: ((Int) -> UInt64)?
    private let lock = NSLock()
    private let wake = DispatchSemaphore(value: 0)
    private let stopped = DispatchSemaphore(value: 0)
    private var thread: Thread?
    private var running = true
    private var wakePending = false
    private var pending: Job?
    private var pendingRate: (fps: Int?, kbps: Int?)?
    private var currentFps: Int
    private var currentKbps: Int
    private var restartCodec = false
    private var requestedKey: UInt64 = 1
    private var satisfiedKey: UInt64 = 0
    private var nextFrameId: UInt32
    private var metrics = EncoderMetrics()
    private var backlogReader: (() -> UInt64)?
    static let backlogLimitUs: UInt64 = 25_000

    var sendBacklogUs: (() -> UInt64)? {
        get {
            lock.lock()
            defer { lock.unlock() }
            return backlogReader
        }
        set {
            lock.lock()
            backlogReader = newValue
            lock.unlock()
        }
    }

    var nextId: UInt32 {
        lock.lock()
        defer { lock.unlock() }
        return nextFrameId
    }

    init(width: Int, height: Int, fps: Int, bitrateKbps: Int, hevc: Bool, chroma444: Bool = false,
         firstFrameId: UInt32 = 1, desktopUpdates: Bool = false, hevcRegions: Bool = false, regionTiers: Bool = false,
         queuedSendUs: ((Int) -> UInt64)? = nil, output: @escaping Output) throws {
        if hevcRegions {
            regions = try HEVCRegionEncoder(width: width, height: height, fps: fps, kbps: bitrateKbps, tiered: regionTiers)
            codec = nil
        } else {
            regions = nil
            codec = try FFmpegEncoder(width: width, height: height, fps: fps, bitrateKbps: bitrateKbps,
                                      hevc: hevc, chroma444: chroma444)
        }
        self.width = width
        self.height = height
        self.hevc = hevc
        self.chroma444 = codec?.chroma444 ?? false
        self.output = output
        self.desktop = desktopUpdates && !hevcRegions ? DesktopEncoder(width: width, height: height) : nil
        self.queuedSendUs = queuedSendUs
        currentFps = fps
        currentKbps = bitrateKbps
        nextFrameId = max(1, firstFrameId)
        let name = hevc ? (self.chroma444 ? "HEVC 4:4:4" : "HEVC") : "H.264"
        if !hevcRegions {
            log("encoder: FFmpeg VideoToolbox \(name) \(width)x\(height)@\(fps) \(bitrateKbps)kbps ABR GOP=120 AQ=0")
        }
        let wake = self.wake
        let stopped = self.stopped
        let worker = Thread { [weak self] in
            defer { stopped.signal() }
            var retryUs = 0
            while true {
                if retryUs > 0 { _ = wake.wait(timeout: .now() + .microseconds(retryUs)) }
                else { wake.wait() }
                guard let next = autoreleasepool(invoking: { self?.process() }), next >= 0 else { return }
                retryUs = next
            }
        }
        worker.name = "uulan.encode"
        worker.qualityOfService = .userInteractive
        thread = worker
        worker.start()
    }

    deinit { invalidate() }

    func submit(_ pixelBuffer: CVPixelBuffer, pts: CMTime, captureUs: UInt64) {
        guard CVPixelBufferGetWidth(pixelBuffer) == width, CVPixelBufferGetHeight(pixelBuffer) == height else { return }
        lock.lock()
        defer { lock.unlock() }
        guard running else { return }
        if pending != nil {
            metrics.dropped += 1
            metrics.superseded += 1
        }
        pending = Job(buffer: pixelBuffer, captureUs: captureUs, enqueuedUs: Clock.nowUs())
        signal()
    }

    func updateRate(fps: Int?, bitrateKbps: Int?) {
        lock.lock()
        defer { lock.unlock() }
        guard running else { return }
        pendingRate = (fps ?? pendingRate?.fps, bitrateKbps ?? pendingRate?.kbps)
        signal()
    }

    func requestKeyframe() {
        lock.lock()
        requestedKey &+= 1
        if regions != nil { signal() }
        lock.unlock()
    }

    func takeIntervalStats() -> IntervalStats {
        lock.lock()
        defer { lock.unlock() }
        return metrics.take()
    }

    func invalidate() {
        lock.lock()
        let wasRunning = running
        running = false
        pending = nil
        pendingRate = nil
        signal()
        lock.unlock()
        if wasRunning && Thread.current !== thread { _ = stopped.wait(timeout: .now() + 2) }
    }

    /// Called with the queue lock held. Coalescing keeps capture notifications bounded.
    private func signal() {
        if !wakePending {
            wakePending = true
            wake.signal()
        }
    }

    private func process() -> Int {
        if let regions { return processRegions(regions) }
        guard let codec else { return -1 }
        let backlogged = (sendBacklogUs?() ?? 0) > Self.backlogLimitUs
        lock.lock()
        wakePending = false
        let run = running
        let rate = pendingRate
        pendingRate = nil
        let waiting = pending != nil
        let job = backlogged ? nil : pending
        if !backlogged { pending = nil }
        var keyGeneration = requestedKey
        var needKey = keyGeneration != satisfiedKey
        lock.unlock()
        guard run else {
            codec.close()
            return -1
        }
        if rate != nil || restartCodec {
            let fps = rate?.fps ?? currentFps
            let kbps = rate?.kbps ?? currentKbps
            if fps != currentFps || kbps != currentKbps || restartCodec {
                do {
                    try codec.updateRate(fps: fps, bitrateKbps: kbps)
                    currentFps = fps
                    currentKbps = kbps
                    restartCodec = false
                    lock.lock()
                    requestedKey &+= 1
                    keyGeneration = requestedKey
                    lock.unlock()
                    needKey = true
                } catch { log("FFmpeg rate update failed: \(error)") }
            }
        }
        guard let job else { return backlogged && waiting ? 2_000 : 0 }
        let submitUs = Clock.nowUs()
        let pixels = desktop?.buffers.convert(job.buffer)
        var update = DesktopEncoder.Update.video
        if !needKey, let desktop, let pixels {
            update = desktop.analyze(pixels, since: submitUs)
        }
        let preparedUs = Clock.nowUs()
        lock.lock()
        metrics.encQueue.record(submitUs - job.enqueuedUs)
        if desktop != nil { metrics.desktopPrepare.record(preparedUs - submitUs) }
        lock.unlock()
        if let desktop {
            switch update {
            case .unchanged:
                lock.lock()
                metrics.unchanged += 1
                lock.unlock()
                return 0
            case let .rectangles(data):
                let doneUs = Clock.nowUs()
                let processingUs = doneUs - submitUs
                if let queuedSendUs, processingUs + queuedSendUs(data.count) < DesktopEncoder.frameBudgetUs {
                    lock.lock()
                    guard running else { lock.unlock(); return 0 }
                    let frameId = nextFrameId
                    nextFrameId &+= 1
                    metrics.desktopUpdates += 1
                    metrics.pipeline.record(doneUs > job.captureUs ? doneUs - job.captureUs : 0)
                    lock.unlock()
                    output(data, false, job.captureUs, doneUs, frameId, true)
                    desktop.commit(pixels, id: frameId)
                    return 0
                }
            case .video:
                break
            }
        }
        do {
            let encodeUs = Clock.nowUs()
            let packet = try codec.encode(job.buffer, captureUs: job.captureUs, forceKey: needKey)
            let doneUs = Clock.nowUs()
            lock.lock()
            guard running, let packet else {
                metrics.dropped += 1
                requestedKey &+= 1
                lock.unlock()
                desktop?.invalidate()
                restartCodec = true
                return 0
            }
            let frameId = nextFrameId
            nextFrameId &+= 1
            metrics.encoded += 1
            if packet.key {
                metrics.keyframes += 1
                satisfiedKey = keyGeneration
            }
            metrics.encode.record(doneUs - encodeUs)
            metrics.pipeline.record(doneUs > job.captureUs ? doneUs - job.captureUs : 0)
            lock.unlock()
            output(packet.bytes, packet.key, job.captureUs, doneUs, frameId, false)
            desktop?.commit(pixels, id: frameId)
        } catch {
            desktop?.invalidate()
            restartCodec = true
            lock.lock()
            metrics.dropped += 1
            requestedKey &+= 1
            lock.unlock()
            log("FFmpeg encode failed: \(error)")
        }
        return 0
    }

    // Leave the capture replaceable while UDP is busy. Never discard a delta
    // after either HEVC reference chain or the persistent canvas has advanced.
    private func processRegions(_ regions: HEVCRegionEncoder) -> Int {
        let backlog = sendBacklogUs?() ?? 0
        lock.lock()
        wakePending = false
        guard running else { lock.unlock(); regions.close(); return -1 }
        if let rate = pendingRate {
            currentFps = rate.fps ?? currentFps
            currentKbps = rate.kbps ?? currentKbps
            pendingRate = nil
        }
        let generation = requestedKey
        let force = generation != satisfiedKey
        let now = Clock.nowUs()
        let replay = force ? regions.reference : nil
        guard let job = pending ?? replay.map({ Job(buffer: $0, captureUs: now, enqueuedUs: now) }) else {
            lock.unlock()
            return 0
        }
        if backlog > min(5_000, 500_000 / UInt64(max(1, currentFps))) {
            lock.unlock()
            return 500
        }
        let id = nextFrameId
        pending = nil
        metrics.encQueue.record(now - job.enqueuedUs)
        lock.unlock()
        do {
            guard let packet = try regions.encode(job.buffer, captureUs: job.captureUs, fps: currentFps,
                                                  kbps: currentKbps, forceKey: force) else {
                lock.lock()
                metrics.unchanged += 1
                metrics.desktopPrepare.record(Clock.nowUs() - now)
                lock.unlock()
                return 0
            }
            let done = Clock.nowUs()
            lock.lock()
            guard running else { lock.unlock(); regions.close(); return -1 }
            nextFrameId &+= 1
            if packet.key {
                satisfiedKey = generation
                metrics.keyframes += 1
            }
            metrics.desktopPrepare.record(packet.preparedUs - now)
            if packet.pixels > 0 {
                metrics.encoded += 1
                metrics.encode.record(done - packet.preparedUs)
                metrics.regionPixels += packet.pixels
            } else {
                metrics.desktopUpdates += 1
            }
            switch packet.route {
            case .full: metrics.regionFull += 1
            case .atlas:
                metrics.regionAtlas += 1
                metrics.regionSizes[String(packet.pixels), default: 0] += 1
            case .masked: metrics.regionMasked += 1
            case .moves: metrics.regionMoves += 1
            case .inlinePixels: metrics.regionInline += 1
            case .still: break
            }
            metrics.pipeline.record(done > job.captureUs ? done - job.captureUs : 0)
            lock.unlock()
            output(packet.bytes, packet.key, job.captureUs, done, id, packet.route != .full)
            regions.commit(job.buffer, id: id)
        } catch {
            lock.lock()
            metrics.dropped += 1
            requestedKey &+= 1
            lock.unlock()
            log("HEVC region encode failed: \(error)")
        }
        return 0
    }
}
