import CH2X
import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

/// Single-session H2X (Half-height 2x) encoder primitive (0% GPU).
///
/// Packs full-resolution `W x H` NV12 (`420v`/`420f`) buffers on CPU NEON into pooled
/// IOSurface-backed `W x H/2` `444v` buffers and submits them to a hardware-accelerated
/// `HEVC_Main444_AutoLevel` `VTCompressionSession` tuned for peak Apple Silicon AVE2 throughput.
///
/// Not thread-safe by itself; callers must serialize calls to `encode` / `updateRate` / `close`
/// (e.g. from one dedicated encode thread, or via `H2XEncoder`).
public final class H2XSession {
    public let config: H2XConfig
    public let hardwareDescription: String

    private var session: VTCompressionSession?
    private let pool: CVPixelBufferPool
    private var currentFps: Int
    private var currentKbps: Int

    public init(config: H2XConfig) throws {
        guard H2XCapabilities.isValidDimensions(width: config.width, height: config.height) else {
            throw H2XError.invalidDimensions(width: config.width, height: config.height)
        }
        self.config = config
        self.currentFps = config.fps
        self.currentKbps = config.bitrateKbps

        let cw = config.encodedWidth
        let ch = config.encodedHeight

        // IOSurface-backed 444v pixel buffer pool (zero-copy handoff to AppleAVE2 after NEON pack).
        let poolAttrs: [String: Any] = [
            kCVPixelBufferPoolMinimumBufferCountKey as String: 4,
        ]
        let bufAttrs: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange,
            kCVPixelBufferWidthKey as String: cw,
            kCVPixelBufferHeightKey as String: ch,
            kCVPixelBufferIOSurfacePropertiesKey as String: [:] as [String: Any],
        ]
        var createdPool: CVPixelBufferPool?
        let poolSt = CVPixelBufferPoolCreate(nil, poolAttrs as CFDictionary, bufAttrs as CFDictionary, &createdPool)
        guard poolSt == kCVReturnSuccess, let pool = createdPool else {
            throw H2XError.poolCreationFailed(poolSt)
        }
        self.pool = pool

        var s: VTCompressionSession?
        let spec: [String: Any] = [
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder as String: true,
        ]
        let st = VTCompressionSessionCreate(
            allocator: nil,
            width: Int32(cw),
            height: Int32(ch),
            codecType: kCMVideoCodecType_HEVC,
            encoderSpecification: spec as CFDictionary,
            imageBufferAttributes: bufAttrs as CFDictionary,
            compressedDataAllocator: nil,
            outputCallback: nil,
            refcon: nil,
            compressionSessionOut: &s
        )
        guard st == noErr, let session = s else {
            throw H2XError.sessionCreationFailed(st)
        }

        let profileSt = VTSessionSetProperty(
            session,
            key: kVTCompressionPropertyKey_ProfileLevel,
            value: "HEVC_Main444_AutoLevel" as CFString
        )
        guard profileSt == noErr else {
            VTCompressionSessionInvalidate(session)
            throw H2XError.hardwareUnsupported(profileSt)
        }

        // Core real-time low-latency configuration.
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, value: kCFBooleanTrue)

        // Apple Silicon AVE2 peak-throughput & latency properties (best-effort private keys).
        _ = VTSessionSetProperty(session, key: "ThroughputMode" as CFString, value: NSNumber(value: 5))
        _ = VTSessionSetProperty(session, key: "SpatialAdaptiveQPLevel" as CFString, value: NSNumber(value: 0))

        // Rate control & GOP.
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: NSNumber(value: config.bitrateKbps * 1000))
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_DataRateLimits, value: Self.dataRateLimits(config.bitrateKbps))
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: Self.expectedFrameRate(config.fps, floor: config.expectedFrameRateFloor))
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: NSNumber(value: 60_000))
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AllowOpenGOP, value: kCFBooleanFalse)
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AllowTemporalCompression, value: kCFBooleanTrue)
        if let baseFps = config.baseLayerFps, baseFps > 0 {
            _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_BaseLayerFrameRate, value: NSNumber(value: baseFps))
        }

        // Explicit BT.709 video-range signaling.
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_ColorPrimaries, value: kCVImageBufferColorPrimaries_ITU_R_709_2)
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_TransferFunction, value: kCVImageBufferTransferFunction_ITU_R_709_2)
        _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_YCbCrMatrix, value: kCVImageBufferYCbCrMatrix_ITU_R_709_2)

        VTCompressionSessionPrepareToEncodeFrames(session)

        var hwOut: Unmanaged<CFTypeRef>?
        let hwSt = withUnsafeMutablePointer(to: &hwOut) {
            VTSessionCopyProperty(
                session,
                key: kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                allocator: nil,
                valueOut: UnsafeMutableRawPointer($0)
            )
        }
        let isHW = hwSt == noErr ? ((hwOut?.takeRetainedValue() as? Bool) ?? false) : true
        guard isHW else {
            VTCompressionSessionInvalidate(session)
            throw H2XError.hardwareUnsupported(-12908)
        }
        self.hardwareDescription = "yes"
        self.session = session
    }

    deinit {
        close()
    }

    /// Updates bitrate and/or frame rate dynamically between frames without forcing an IDR.
    public func updateRate(fps: Int?, bitrateKbps: Int?) {
        guard let session else { return }
        if let newKbps = bitrateKbps, newKbps > 0, newKbps != currentKbps {
            let avg = NSNumber(value: newKbps * 1000)
            let limits = Self.dataRateLimits(newKbps)
            if newKbps < currentKbps {
                _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_DataRateLimits, value: limits)
                _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: avg)
            } else {
                _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: avg)
                _ = VTSessionSetProperty(session, key: kVTCompressionPropertyKey_DataRateLimits, value: limits)
            }
            currentKbps = newKbps
        }
        if let newFps = fps, newFps > 0, newFps != currentFps {
            _ = VTSessionSetProperty(
                session,
                key: kVTCompressionPropertyKey_ExpectedFrameRate,
                value: Self.expectedFrameRate(newFps, floor: config.expectedFrameRateFloor)
            )
            currentFps = newFps
        }
    }

    /// Packs `nv12` (`W x H`) on CPU NEON into a pooled `444v` (`W x H/2`) buffer and submits it
    /// asynchronously to VideoToolbox.
    ///
    /// - Parameters:
    ///   - nv12: Full-resolution NV12 (`420v`/`420f`) source pixel buffer.
    ///   - pts: Presentation timestamp.
    ///   - key: Request an IDR frame.
    ///   - baseFrameQP: Optional per-frame QP override (0 / nil = rate-control).
    ///   - completion: Called on VT's callback thread with `(annexB, isKeyFrame)` or `nil` on drop/error,
    ///     plus the measured CPU packing duration in microseconds.
    /// - Returns: Packing duration in microseconds on successful submission, or `nil` if submission failed
    ///   (in which case `completion` is NOT invoked).
    @discardableResult
    public func encode(
        _ nv12: CVPixelBuffer,
        pts: CMTime,
        key: Bool,
        baseFrameQP: Int = 0,
        completion: @escaping (_ result: (bytes: [UInt8], key: Bool)?, _ packUs: UInt64, _ vtDoneUs: UInt64) -> Void
    ) -> UInt64? {
        guard let session else { return nil }
        guard CVPixelBufferGetWidth(nv12) == config.width,
              CVPixelBufferGetHeight(nv12) == config.height,
              H2XPixelBuffer.isNV12(nv12) else { return nil }

        let packStartUs = H2XClock.nowUs()
        var outBuf: CVPixelBuffer?
        guard CVPixelBufferPoolCreatePixelBuffer(nil, pool, &outBuf) == kCVReturnSuccess,
              let packed = outBuf else { return nil }
        guard H2XPixelBuffer.pack(nv12: nv12, into: packed, layout: config.layout) else { return nil }
        H2XPixelBuffer.attachBT709(packed)
        let packUs = H2XClock.nowUs() &- packStartUs

        var opts: [String: Any] = [:]
        if key { opts[kVTEncodeFrameOptionKey_ForceKeyFrame as String] = true }
        if baseFrameQP > 0 { opts[kVTEncodeFrameOptionKey_BaseFrameQP as String] = baseFrameQP }
        let props: CFDictionary? = opts.isEmpty ? nil : opts as CFDictionary

        let st = VTCompressionSessionEncodeFrame(
            session,
            imageBuffer: packed,
            presentationTimeStamp: pts,
            duration: .invalid,
            frameProperties: props,
            infoFlagsOut: nil
        ) { status, flags, sbuf in
            let vtDoneUs = H2XClock.nowUs()
            guard status == noErr, !flags.contains(.frameDropped), let sbuf,
                  let annexB = H2XAnnexB.extractHEVC(sbuf) else {
                completion(nil, packUs, vtDoneUs)
                return
            }
            completion(annexB, packUs, vtDoneUs)
        }
        guard st == noErr else { return nil }
        return packUs
    }

    /// Flushes in-flight frames and invalidates the underlying `VTCompressionSession`.
    public func close() {
        guard let s = session else { return }
        session = nil
        VTCompressionSessionCompleteFrames(s, untilPresentationTimeStamp: .invalid)
        VTCompressionSessionInvalidate(s)
    }

    private static func dataRateLimits(_ kbps: Int) -> CFArray {
        let capBytes = Int(Int64(kbps) * 1000 * 135 / 1600)
        return [NSNumber(value: capBytes), NSNumber(value: 0.5)] as CFArray
    }

    private static func expectedFrameRate(_ fps: Int, floor: Int) -> NSNumber {
        NSNumber(value: max(floor, fps * 3 / 2))
    }
}
