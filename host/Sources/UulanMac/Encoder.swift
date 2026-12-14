import CoreMedia
import CoreVideo
import Foundation
import UulanAppleCore
import VideoToolbox

/// VideoToolbox encoder set up for latency, not compression ratio:
/// low-latency rate control, real-time, no reordering, MaxFrameDelayCount = 0.
/// Frames come straight from ScreenCaptureKit as IOSurface-backed 420v buffers,
/// so the CPU never touches pixels.
final class VideoEncoder {
    typealias Output = (_ annexB: [UInt8], _ key: Bool, _ captureUs: UInt64, _ encodeDoneUs: UInt64, _ frameId: UInt32) -> Void

    let width: Int
    let height: Int
    let hevc: Bool
    let chroma444: Bool
    private var session: VTCompressionSession?
    private let output: Output

    private let lock = NSLock()
    private var inFlight = 0
    private var forceKeyGen: UInt64 = 1
    private var inFlightKeyGen: UInt64 = 0
    private var satisfiedKeyGen: UInt64 = 0
    private var nextFrameId: UInt32 = 1

    // Current rate targets (owned by encode thread once started).
    private var currentFps: Int
    private var currentKbps: Int
    private var pendingRate: (fps: Int?, kbps: Int?)?

    // Stats (guarded by lock).
    private var statEncoded = 0
    private var statDropped = 0
    private var statSuperseded = 0
    private var statKeyframes = 0
    private var encQueueSampler = StageSampler(capacity: 512)
    private var encodeSampler = StageSampler(capacity: 512)
    private var pipelineSampler = StageSampler(capacity: 512)

    private(set) var lowLatencyMode = false

    /// Just-in-time second submission. The media engine encodes one frame at a time, so a second
    /// frame handed to VT right away only waits in its queue and is ~one encode time stale by the
    /// time it starts (e.g. 4K HEVC measured ~103 fps at ~23 ms capture->output). Holding it in `pending`
    /// until the in-flight frame is `jitLeadUs` from done lets capture replace it with a fresher one
    /// while keeping the engine busy (measured ~99 fps at ~14 ms). 0 = submit immediately.
    static var jitLeadUs: UInt64 = 2_000
    private var lastSubmitUs: UInt64 = 0     // guarded by lock
    private var lastDoneUs: UInt64 = 0       // guarded by lock
    private var svcEstUs: UInt64 = 0         // guarded by lock; EWMA of engine time per frame

    // "Newest frame wins" hand-off from the capture queue. In low-latency mode
    // VTCompressionSessionEncodeFrame blocks until the frame is encoded, so it must
    // never run on ScreenCaptureKit's callback queue (that stalls capture).
    private var pending: (CVPixelBuffer, CMTime, UInt64, UInt64)?   // (pb, pts, captureUs, enqueuedUs)
    private var wakePending = false
    private let wake = DispatchSemaphore(value: 0)
    private let stoppedSem = DispatchSemaphore(value: 0)
    private var running = true
    private var invalidated = false
    private var thread: Thread?

    /// Low-latency rate control is used for H.264 up to ~4 MP. Above that (4K) and for HEVC,
    /// the regular real-time encoder with a flush after every frame is faster on Apple
    /// silicon (4K HEVC ~10 ms vs ~24 ms) and still has zero frames of pipeline delay.
    private(set) var flushEachFrame = false

    /// Video bytes waiting to be sent, in microseconds at the pacing rate (see `backlogLimitUs`).
    var sendBacklogUs: (() -> UInt64)?
    /// Hold new frames while more than this is waiting to go out (a slow link): the freshest
    /// capture is encoded once it drains instead of stacking up latency. Wired links never get here.
    static let backlogLimitUs: UInt64 = 25_000

    /// Frame id of the next encoded frame (ids continue across encoders when the size changes).
    var nextId: UInt32 {
        lock.lock(); defer { lock.unlock() }
        return nextFrameId
    }

    init(width: Int, height: Int, fps: Int, bitrateKbps: Int, hevc: Bool, chroma444: Bool = false, firstFrameId: UInt32 = 1,
         output: @escaping Output) throws {
        self.width = width
        self.height = height
        self.hevc = hevc
        self.nextFrameId = max(1, firstFrameId)
        self.currentFps = fps
        self.currentKbps = bitrateKbps
        self.output = output

        let codec = hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264
        let wantLowLatency = !hevc && width * height <= 2560 * 1600
        var s: VTCompressionSession?
        var status: OSStatus = -1
        if wantLowLatency {
            status = VTCompressionSessionCreate(
                allocator: nil, width: Int32(width), height: Int32(height), codecType: codec,
                encoderSpecification: [
                    kVTVideoEncoderSpecification_EnableLowLatencyRateControl as String: true,
                    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder as String: true,
                ] as CFDictionary,
                imageBufferAttributes: nil, compressedDataAllocator: nil,
                outputCallback: nil, refcon: nil, compressionSessionOut: &s)
            if status == noErr { lowLatencyMode = true }
            else { log("low-latency rate control unavailable (\(status)), using flush mode") }
        }
        if !lowLatencyMode {
            // HEVC with RealTime + AllowFrameReordering=false runs async pipelined (inFlight <= 2)
            // without 3-frame buffering; H.264 still needs a flush per frame here.
            flushEachFrame = !hevc
            status = VTCompressionSessionCreate(
                allocator: nil, width: Int32(width), height: Int32(height), codecType: codec,
                encoderSpecification: [
                    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder as String: true
                ] as CFDictionary,
                imageBufferAttributes: nil, compressedDataAllocator: nil,
                outputCallback: nil, refcon: nil, compressionSessionOut: &s)
        }
        guard status == noErr, let session = s else {
            self.chroma444 = false
            throw HostError.encoder("VTCompressionSessionCreate failed: \(status)")
        }
        self.session = session

        func set(_ key: CFString, _ value: CFTypeRef, required: Bool = false) {
            let st = VTSessionSetProperty(session, key: key, value: value)
            if st != noErr { log("  VT property \(key) rejected (\(st))\(required ? " [required]" : "")") }
        }
        set(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue)
        set(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse)
        if !lowLatencyMode {
            // Not supported (and not needed) in low-latency mode.
            set(kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanTrue)
        }
        var actual444 = false
        if hevc {
            if chroma444 {
                let st444 = VTSessionSetProperty(
                    session, key: kVTCompressionPropertyKey_ProfileLevel,
                    value: "HEVC_Main444_AutoLevel" as CFString)
                if st444 == noErr {
                    actual444 = true
                } else {
                    log("encoder: HEVC_Main444_AutoLevel rejected (\(st444)), falling back to 4:2:0")
                    set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_HEVC_Main_AutoLevel)
                }
            } else {
                set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_HEVC_Main_AutoLevel)
            }
            // Ask the media engine for its highest throughput mode (private key, best-effort) so it
            // doesn't clock down mid-session; ignored where unsupported.
            _ = VTSessionSetProperty(session, key: "ThroughputMode" as CFString, value: NSNumber(value: 5))
        } else {
            // Low-latency mode supports Constrained Baseline / Constrained High.
            set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_ConstrainedHigh_AutoLevel)
        }
        self.chroma444 = actual444
        set(kVTCompressionPropertyKey_AverageBitRate, NSNumber(value: bitrateKbps * 1000))
        // Tighten burst cap: 1.35x average over a 0.5 s window to curb single-frame IDR spikes.
        let capBytes = Int(Int64(bitrateKbps) * 1000 * 135 / 1600)
        set(kVTCompressionPropertyKey_DataRateLimits, [NSNumber(value: capBytes), NSNumber(value: 0.5)] as CFArray)
        set(kVTCompressionPropertyKey_ExpectedFrameRate, NSNumber(value: fps))
        // Explicit long GOP (60,000 frames) so VT does NOT emit unrequested ~120-frame (2.5 s) IDRs.
        // (Setting 0 lets VT choose its own default ~120-frame interval!)
        set(kVTCompressionPropertyKey_MaxKeyFrameInterval, NSNumber(value: 60_000))
        set(kVTCompressionPropertyKey_AllowOpenGOP, kCFBooleanFalse)
        set(kVTCompressionPropertyKey_AllowTemporalCompression, kCFBooleanTrue)
        set(kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2)
        set(kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2)
        set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        VTCompressionSessionPrepareToEncodeFrames(session)

        var hwOut: Unmanaged<CFTypeRef>?
        let hwStatus = withUnsafeMutablePointer(to: &hwOut) {
            VTSessionCopyProperty(session, key: kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                                  allocator: nil, valueOut: UnsafeMutableRawPointer($0))
        }
        // Low-latency sessions don't expose this property; they are always hardware.
        let usingHW = hwStatus == noErr ? "\((hwOut?.takeRetainedValue() as? Bool) ?? false)" : "yes (implied)"
        let modeName = lowLatencyMode ? "low-latency" : (flushEachFrame ? "flush-each-frame" : "async-pipelined")
        let codecName = hevc ? (actual444 ? "HEVC 4:4:4" : "HEVC") : "H.264"
        log("encoder: \(codecName) \(width)x\(height)@\(fps) \(bitrateKbps)kbps hw=\(usingHW) mode=\(modeName)")
        startThread()
    }

    /// Called from the capture queue; never blocks.
    func submit(_ pixelBuffer: CVPixelBuffer, pts: CMTime, captureUs: UInt64) {
        // Captures still in flight from before a size change: VT would rescale them; skip.
        guard CVPixelBufferGetWidth(pixelBuffer) == width, CVPixelBufferGetHeight(pixelBuffer) == height else { return }
        let enqueuedUs = Clock.nowUs()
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
        let shouldSignal = inFlight < 2 && !wakePending
        if shouldSignal { wakePending = true }
        lock.unlock()
        if shouldSignal { wake.signal() }
    }

    /// Dynamically updates target FPS and/or bitrate on the encode thread between submissions
    /// without recreating the VTCompressionSession or forcing an IDR.
    func updateRate(fps: Int?, bitrateKbps: Int?) {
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

    private func startThread() {
        let stoppedSem = self.stoppedSem
        let t = Thread { [weak self] in
            defer { stoppedSem.signal() }
            var timeoutUs = 0
            while true {
                guard let self = self else { return }
                if timeoutUs > 0 {
                    _ = self.wake.wait(timeout: .now() + .microseconds(timeoutUs))
                } else {
                    self.wake.wait()
                }
                timeoutUs = 0
                let backlogged = (self.sendBacklogUs?() ?? 0) > Self.backlogLimitUs
                self.lock.lock()
                self.wakePending = false
                let run = self.running
                let rateUpdate = self.pendingRate
                self.pendingRate = nil
                // When async pipelined (inFlight <= 2), hold `pending` if 2 frames are already in flight
                // so Capture can keep overwriting it with the freshest frame, and handleOutput wakes us
                // the instant a slot opens.
                var job: (CVPixelBuffer, CMTime, UInt64, UInt64)?
                if run && backlogged && self.pending != nil {
                    timeoutUs = 2_000   // keep `pending` fresh; retry when the link drains
                } else if run && self.inFlight < 2 && self.pending != nil {
                    let lead = Self.jitLeadUs
                    var due: UInt64 = 0
                    if self.inFlight == 1 && lead > 0 && self.svcEstUs > lead {
                        // The in-flight frame started when it was submitted or when the one
                        // before it finished, whichever was later.
                        due = max(self.lastSubmitUs, self.lastDoneUs) &+ self.svcEstUs &- lead
                    }
                    let now = Clock.nowUs()
                    if now >= due {
                        job = self.pending
                        self.pending = nil
                    } else {
                        timeoutUs = Int(min(due - now, 50_000))
                    }
                }
                self.lock.unlock()
                if !run {
                    if let s = self.session {
                        VTCompressionSessionCompleteFrames(s, untilPresentationTimeStamp: .invalid)
                        VTCompressionSessionInvalidate(s)
                        self.session = nil
                    }
                    return
                }
                if let ru = rateUpdate {
                    self.applyRateOnEncodeThread(fps: ru.fps, bitrateKbps: ru.kbps)
                }
                if let (pb, pts, cap, enq) = job {
                    self.encode(pb, pts: pts, captureUs: cap, enqueuedUs: enq)
                }
            }
        }
        t.name = "uulan.encode"
        t.qualityOfService = .userInteractive
        t.start()
        thread = t
    }

    private func applyRateOnEncodeThread(fps: Int?, bitrateKbps: Int?) {
        guard let session = session else { return }
        if let newKbps = bitrateKbps, newKbps != currentKbps {
            let avg = NSNumber(value: newKbps * 1000)
            let capBytes = Int(Int64(newKbps) * 1000 * 135 / 1600)
            let limits = [NSNumber(value: capBytes), NSNumber(value: 0.5)] as CFArray
            if newKbps < currentKbps {
                // Tighten ceiling before lowering average target.
                _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_DataRateLimits, value: limits)
                _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: avg)
            } else {
                // Raise average target before widening ceiling.
                _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: avg)
                _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_DataRateLimits, value: limits)
            }
            currentKbps = newKbps
        }
        if let newFps = fps, newFps != currentFps {
            _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: NSNumber(value: newFps))
            currentFps = newFps
        }
    }

    func requestKeyframe() {
        lock.lock()
        forceKeyGen &+= 1
        lock.unlock()
    }

    private func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, captureUs: UInt64, enqueuedUs: UInt64) {
        guard let session = session else { return }
        let submitUs = Clock.nowUs()
        let encQueueUs = submitUs > enqueuedUs ? submitUs - enqueuedUs : 0
        lock.lock()
        // Never queue > 2 in-flight frames in VT.
        if inFlight >= 2 {
            statDropped += 1
            lock.unlock()
            return
        }
        inFlight += 1
        lastSubmitUs = submitUs
        let reqGen = forceKeyGen
        let needKey = (reqGen != satisfiedKeyGen) && (reqGen != inFlightKeyGen)
        if needKey { inFlightKeyGen = reqGen }
        encQueueSampler.record(encQueueUs)
        lock.unlock()

        let props: CFDictionary? = needKey
            ? [kVTEncodeFrameOptionKey_ForceKeyFrame as String: true] as CFDictionary : nil
        let st = VTCompressionSessionEncodeFrame(
            session, imageBuffer: pixelBuffer, presentationTimeStamp: pts, duration: .invalid,
            frameProperties: props, infoFlagsOut: nil
        ) { [weak self] status, flags, sbuf in
            self?.handleOutput(status: status, flags: flags, sbuf: sbuf, captureUs: captureUs, submitUs: submitUs, reqKeyGen: reqGen, requestedKey: needKey)
        }
        if st == noErr && flushEachFrame {
            // Forces the encoder to emit this frame now instead of holding ~3 frames.
            VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: pts)
        }
        if st != noErr {
            lock.lock()
            inFlight -= 1
            if needKey && inFlightKeyGen == reqGen { inFlightKeyGen = 0 }
            let shouldSignal = running && pending != nil && !wakePending
            if shouldSignal { wakePending = true }
            lock.unlock()
            if shouldSignal { wake.signal() }
            log("VTCompressionSessionEncodeFrame failed: \(st)")
        }
    }

    private func handleOutput(status: OSStatus, flags: VTEncodeInfoFlags, sbuf: CMSampleBuffer?, captureUs: UInt64, submitUs: UInt64, reqKeyGen: UInt64, requestedKey: Bool) {
        // Timestamp VT completion immediately before Annex-B conversion.
        let vtDoneUs = Clock.nowUs()
        lock.lock()
        inFlight -= 1
        let validOut = (status == noErr && !flags.contains(.frameDropped) && sbuf != nil)
        // Engine time for this frame: from when it could start (submitted, or previous done).
        let startUs = max(submitUs, lastDoneUs)
        let svcUs = vtDoneUs > startUs ? vtDoneUs - startUs : 0
        if validOut && !requestedKey && svcUs > 0 && svcUs < 50_000 {
            svcEstUs = svcEstUs == 0 ? svcUs : (svcEstUs * 4 + svcUs) / 5
        }
        lastDoneUs = vtDoneUs
        if !validOut && requestedKey && inFlightKeyGen == reqKeyGen {
            // Rearm keyframe retry on VT drop/error.
            inFlightKeyGen = 0
        }
        let shouldWake = running && inFlight < 2 && pending != nil && !wakePending
        if shouldWake { wakePending = true }
        lock.unlock()
        if shouldWake { wake.signal() }

        guard validOut, let sbuf = sbuf, let block = CMSampleBufferGetDataBuffer(sbuf) else { return }

        var isKey = true
        if let atts = CMSampleBufferGetSampleAttachmentsArray(sbuf, createIfNecessary: false) as? [[CFString: Any]],
           let first = atts.first, let notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool {
            isKey = !notSync
        }

        var out: [UInt8] = []
        let length = CMBlockBufferGetDataLength(block)
        out.reserveCapacity(length + 256)
        var nalLenSize = 4
        if let fmt = CMSampleBufferGetFormatDescription(sbuf) {
            nalLenSize = appendParameterSets(fmt, into: &out, includeSets: isKey)
        }
        appendAnnexB(from: block, length: length, nalLenSize: nalLenSize, into: &out)

        let handoffUs = Clock.nowUs()
        let encUs = vtDoneUs > submitUs ? vtDoneUs - submitUs : 0
        let pipeUs = handoffUs > captureUs ? handoffUs - captureUs : 0

        lock.lock()
        if isKey {
            if reqKeyGen > satisfiedKeyGen { satisfiedKeyGen = reqKeyGen }
            if inFlightKeyGen == reqKeyGen { inFlightKeyGen = 0 }
        } else if requestedKey && inFlightKeyGen == reqKeyGen {
            // VT ignored ForceKeyFrame; allow next frame to retry.
            inFlightKeyGen = 0
        }
        let fid = nextFrameId
        nextFrameId &+= 1
        statEncoded += 1
        if isKey { statKeyframes += 1 }
        encodeSampler.record(encUs)
        pipelineSampler.record(pipeUs)
        lock.unlock()

        output(out, isKey, captureUs, handoffUs, fid)
    }

    private func appendAnnexB(from block: CMBlockBuffer, length: Int, nalLenSize: Int, into out: inout [UInt8]) {
        guard length > 0 else { return }
        func convert(_ ptr: UnsafePointer<UInt8>, count: Int) {
            var i = 0
            while i + nalLenSize <= count {
                var n = 0
                for k in 0..<nalLenSize { n = (n << 8) | Int(ptr[i + k]) }
                i += nalLenSize
                guard n > 0, i + n <= count else { break }
                out.append(contentsOf: [0, 0, 0, 1])
                out.append(contentsOf: UnsafeBufferPointer(start: ptr + i, count: n))
                i += n
            }
        }

        var lenAtOffset = 0
        var totalLen = 0
        var dataPtr: UnsafeMutablePointer<CChar>?
        let st = CMBlockBufferGetDataPointer(
            block, atOffset: 0, lengthAtOffsetOut: &lenAtOffset,
            totalLengthOut: &totalLen, dataPointerOut: &dataPtr
        )
        if st == kCMBlockBufferNoErr, lenAtOffset >= length, let ptr = dataPtr {
            ptr.withMemoryRebound(to: UInt8.self, capacity: length) { u8 in
                convert(u8, count: length)
            }
            return
        }

        // Fallback for non-contiguous block buffers.
        var avcc = [UInt8](repeating: 0, count: length)
        if CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: length, destination: &avcc) == kCMBlockBufferNoErr {
            avcc.withUnsafeBufferPointer { bp in
                if let base = bp.baseAddress { convert(base, count: length) }
            }
        }
    }

    /// Appends SPS/PPS(/VPS) as Annex B when `includeSets`; returns the NAL length-field size.
    private func appendParameterSets(_ fmt: CMFormatDescription, into out: inout [UInt8], includeSets: Bool) -> Int {
        var count = 0
        var nalLen: Int32 = 4
        let ok: OSStatus
        if hevc {
            ok = CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                fmt, parameterSetIndex: 0, parameterSetPointerOut: nil, parameterSetSizeOut: nil,
                parameterSetCountOut: &count, nalUnitHeaderLengthOut: &nalLen)
        } else {
            ok = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt, parameterSetIndex: 0, parameterSetPointerOut: nil, parameterSetSizeOut: nil,
                parameterSetCountOut: &count, nalUnitHeaderLengthOut: &nalLen)
        }
        guard ok == noErr else { return 4 }
        if includeSets {
            for idx in 0..<count {
                var ptr: UnsafePointer<UInt8>?
                var size = 0
                let st: OSStatus
                if hevc {
                    st = CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                        fmt, parameterSetIndex: idx, parameterSetPointerOut: &ptr, parameterSetSizeOut: &size,
                        parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil)
                } else {
                    st = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        fmt, parameterSetIndex: idx, parameterSetPointerOut: &ptr, parameterSetSizeOut: &size,
                        parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil)
                }
                if st == noErr, let ptr = ptr {
                    out.append(contentsOf: [0, 0, 0, 1])
                    out.append(contentsOf: UnsafeBufferPointer(start: ptr, count: size))
                }
            }
        }
        return Int(nalLen)
    }

    struct IntervalStats {
        let encoded: Int
        let dropped: Int
        let superseded: Int
        let keyframes: Int
        let encQueue: StageSummary
        let encode: StageSummary
        let pipeline: StageSummary
    }

    func takeIntervalStats() -> IntervalStats {
        lock.lock()
        let encoded = statEncoded
        let dropped = statDropped
        let superseded = statSuperseded
        let keyframes = statKeyframes
        statEncoded = 0
        statDropped = 0
        statSuperseded = 0
        statKeyframes = 0
        let eq = encQueueSampler.take()
        let enc = encodeSampler.take()
        let pipe = pipelineSampler.take()
        lock.unlock()
        return IntervalStats(
            encoded: encoded, dropped: dropped, superseded: superseded, keyframes: keyframes,
            encQueue: eq, encode: enc, pipeline: pipe
        )
    }

    func invalidate() {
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
        // Wait for the encode thread to complete & invalidate the VTCompressionSession safely.
        _ = stoppedSem.wait(timeout: .now() + 2)
    }
}
