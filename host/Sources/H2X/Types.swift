import CH2X
import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

/// Packing layout for H2X (Half-height 2x: `W x H/2` HEVC Main 4:4:4).
public enum H2XLayout: UInt8, Sendable, Equatable, CaseIterable, CustomStringConvertible {
    /// Mode 1 (Interleaved): Plane 0 = Y_even, Plane 1 = (Y_odd, [U|V]).
    case interleaved = 0
    /// Vertical Haar (default): Plane 0 = L=(Y_even+Y_odd+1)>>1, Plane 1 = (H=128+((Y_odd-Y_even)>>1), [U|V]).
    case haar = 1

    public var cLayout: H2XCLayout {
        switch self {
        case .interleaved: return H2X_LAYOUT_INTERLEAVED
        case .haar: return H2X_LAYOUT_HAAR
        }
    }

    public var description: String {
        switch self {
        case .interleaved: return "interleaved"
        case .haar: return "haar"
        }
    }
}

/// Errors thrown by `H2XSession`, `H2XEncoder`, or `H2XDecoder`.
public enum H2XError: Error, CustomStringConvertible, Sendable {
    case invalidDimensions(width: Int, height: Int)
    case hardwareUnsupported(OSStatus)
    case sessionCreationFailed(OSStatus)
    case poolCreationFailed(CVReturn)
    case pixelFormatUnsupported(OSType)
    case encodeFailed(OSStatus)
    case decodeFailed(OSStatus)

    public var description: String {
        switch self {
        case let .invalidDimensions(w, h):
            return "H2X: invalid dimensions \(w)x\(h) (need >=64x64, <=8192x8192, width%2==0, height%2==0)"
        case let .hardwareUnsupported(st):
            return "H2X: hardware HEVC Main 4:4:4 unavailable (\(st))"
        case let .sessionCreationFailed(st):
            return "H2X: VT session creation failed (\(st))"
        case let .poolCreationFailed(st):
            return "H2X: CVPixelBufferPool creation failed (\(st))"
        case let .pixelFormatUnsupported(fmt):
            return "H2X: unsupported CVPixelBuffer format \(fmt)"
        case let .encodeFailed(st):
            return "H2X: VT encode failed (\(st))"
        case let .decodeFailed(st):
            return "H2X: VT decode failed (\(st))"
        }
    }
}

/// Configuration for `H2XSession` and `H2XEncoder`.
public struct H2XConfig: Sendable, Equatable {
    /// Full-resolution logical frame width (must be even, 64..=8192).
    public var width: Int
    /// Full-resolution logical frame height (must be even, 64..=8192). Encoded H2X height is `height / 2`.
    public var height: Int
    /// Target frame rate (fps).
    public var fps: Int
    /// Target average bitrate (kbps).
    public var bitrateKbps: Int
    /// Vertical packing layout (`.haar` default for ~40-60% desktop / ~16-24% game bitrate savings).
    public var layout: H2XLayout
    /// Minimum `ExpectedFrameRate` hint given to VideoToolbox so Apple Silicon Media Engine stays
    /// at peak clock frequency (empirically >= 240 prevents AVE2 latency downclocking on M4).
    public var expectedFrameRateFloor: Int
    /// Optional temporal base-layer frame rate (`kVTCompressionPropertyKey_BaseLayerFrameRate`).
    public var baseLayerFps: Int?
    /// Enable macOS `AudioWorkIntervalCreate` workgroup intervals around 1-thread NEON packing
    /// so Apple Silicon CLPC keeps P-core and memory bandwidth clocked up between paced bursts.
    public var enableWorkgroupBoost: Bool
    /// Workgroup burst budget in microseconds.
    public var workgroupBurstUs: UInt64
    /// Just-in-time lead time (microseconds) before submitting the 2nd in-flight frame.
    /// 0 disables JIT pacing (submits immediately whenever `inFlight < maxInFlight`).
    public var jitLeadUs: UInt64
    /// Maximum frames concurrently in flight inside VideoToolbox (1 or 2).
    public var maxInFlight: Int
    /// Backlog threshold (microseconds) above which new captures coalesce while the link drains.
    public var backlogLimitUs: UInt64

    public var encodedWidth: Int { width }
    public var encodedHeight: Int { height / 2 }

    public init(
        width: Int,
        height: Int,
        fps: Int = 144,
        bitrateKbps: Int = 60_000,
        layout: H2XLayout = .haar,
        expectedFrameRateFloor: Int = 240,
        baseLayerFps: Int? = nil,
        enableWorkgroupBoost: Bool = true,
        workgroupBurstUs: UInt64 = 1_200,
        jitLeadUs: UInt64 = 1_500,
        maxInFlight: Int = 2,
        backlogLimitUs: UInt64 = 25_000
    ) {
        self.width = width
        self.height = height
        self.fps = max(1, fps)
        self.bitrateKbps = max(1_000, bitrateKbps)
        self.layout = layout
        self.expectedFrameRateFloor = max(60, expectedFrameRateFloor)
        self.baseLayerFps = baseLayerFps
        self.enableWorkgroupBoost = enableWorkgroupBoost
        self.workgroupBurstUs = workgroupBurstUs
        self.jitLeadUs = jitLeadUs
        self.maxInFlight = max(1, min(2, maxInFlight))
        self.backlogLimitUs = backlogLimitUs
    }
}

/// One encoded H2X access unit.
public struct H2XEncodedFrame: Sendable {
    public let annexB: [UInt8]
    public let isKeyFrame: Bool
    public let layout: H2XLayout
    public let width: Int
    public let height: Int
    public let encodedWidth: Int
    public let encodedHeight: Int
    public let captureUs: UInt64
    public let encodeDoneUs: UInt64
    public let packUs: UInt64
    public let encodeUs: UInt64
    public let frameId: UInt32
}

/// Summary statistics for one latency stage (microseconds).
public struct H2XStageSummary: Sendable, Equatable {
    public let count: UInt64
    public let sumUs: UInt64
    public let avgUs: UInt64
    public let p95Us: UInt64
    public let maxUs: UInt64

    public static let zero = H2XStageSummary(count: 0, sumUs: 0, avgUs: 0, p95Us: 0, maxUs: 0)
}

/// Interval counters and latency percentiles returned by `H2XEncoder.takeIntervalStats()`.
public struct H2XIntervalStats: Sendable, Equatable {
    public let encoded: Int
    public let dropped: Int
    public let superseded: Int
    public let keyframes: Int
    public let pack: H2XStageSummary
    public let encQueue: H2XStageSummary
    public let encode: H2XStageSummary
    public let pipeline: H2XStageSummary
}

/// Hardware capability probing (cached once per process).
public enum H2XCapabilities {
    public static func isValidDimensions(width: Int, height: Int) -> Bool {
        width >= 64 && height >= 64 && width <= 8192 && height <= 8192 && width % 2 == 0 && height % 2 == 0
    }

    private static let encodeSupportedCache: Bool = {
        #if os(macOS)
        var session: VTCompressionSession?
        let spec: [String: Any] = [
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder as String: true,
        ]
        let createStatus = VTCompressionSessionCreate(
            allocator: nil,
            width: 1280,
            height: 360,
            codecType: kCMVideoCodecType_HEVC,
            encoderSpecification: spec as CFDictionary,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: nil,
            refcon: nil,
            compressionSessionOut: &session
        )
        guard createStatus == noErr, let s = session else { return false }
        defer { VTCompressionSessionInvalidate(s) }
        let profileStatus = VTSessionSetProperty(
            s,
            key: kVTCompressionPropertyKey_ProfileLevel,
            value: "HEVC_Main444_AutoLevel" as CFString
        )
        guard profileStatus == noErr else { return false }
        var hwOut: Unmanaged<CFTypeRef>?
        let hwStatus = withUnsafeMutablePointer(to: &hwOut) {
            VTSessionCopyProperty(
                s,
                key: kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                allocator: nil,
                valueOut: UnsafeMutableRawPointer($0)
            )
        }
        let isHW = (hwStatus == noErr) ? ((hwOut?.takeRetainedValue() as? Bool) ?? false) : true
        return isHW
        #else
        return false
        #endif
    }()

    /// True if this Apple device supports hardware-accelerated `HEVC_Main444_AutoLevel` encoding.
    public static func isHardwareEncodeSupported() -> Bool { encodeSupportedCache }

    /// True if this Apple device supports hardware-accelerated HEVC Main 4:4:4 decoding.
    public static func isHardwareDecodeSupported() -> Bool { decodeSupportedCache }

    private static let decodeSupportedCache: Bool = {
        guard VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) else { return false }
        // 128x128 HEVC Main 4:4:4 flat-grey IDR sample (VPS/SPS/PPS/slice) to verify real HW decode.
        let vps: [UInt8] = [0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9e, 0x28, 0x00, 0x00, 0x03, 0x00, 0x00, 0x1e, 0xba, 0x02, 0x40]
        let sps: [UInt8] = [0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9e, 0x28, 0x00, 0x00, 0x03, 0x00, 0x00, 0x1e, 0x90, 0x02, 0x04, 0x04, 0x0b, 0x2d, 0xd4, 0x92, 0x65, 0x78, 0x0b, 0x40, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40, 0x00, 0x00, 0x03, 0x00, 0x42]
        let pps: [UInt8] = [0x44, 0x01, 0xc1, 0x72, 0x86, 0x0c, 0x02, 0x24]
        let slice: [UInt8] = [0x28, 0x01, 0xaf, 0x78, 0xeb, 0xae, 0xfb, 0xfe, 0x75, 0x57, 0xca, 0xc1, 0x71, 0x43, 0x16, 0xf5, 0xc2, 0x40, 0x91, 0x80]
        var fmt: CMFormatDescription?
        let st: OSStatus = vps.withUnsafeBufferPointer { v in
            sps.withUnsafeBufferPointer { s in
                pps.withUnsafeBufferPointer { p in
                    CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                        allocator: nil,
                        parameterSetCount: 3,
                        parameterSetPointers: [v.baseAddress!, s.baseAddress!, p.baseAddress!],
                        parameterSetSizes: [v.count, s.count, p.count],
                        nalUnitHeaderLength: 4,
                        extensions: nil,
                        formatDescriptionOut: &fmt
                    )
                }
            }
        }
        guard st == noErr, let fmt else { return false }
        var specDict: [String: Any] = [:]
        #if os(macOS)
        specDict[kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder as String] = true
        #else
        if #available(iOS 17.0, *) {
            specDict[kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder as String] = true
        }
        #endif
        var session: VTDecompressionSession?
        guard VTDecompressionSessionCreate(
            allocator: nil,
            formatDescription: fmt,
            decoderSpecification: specDict.isEmpty ? nil : (specDict as CFDictionary),
            imageBufferAttributes: [
                kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange,
            ] as CFDictionary,
            outputCallback: nil,
            decompressionSessionOut: &session
        ) == noErr, let session else { return false }
        defer { VTDecompressionSessionInvalidate(session) }

        let n = UInt32(slice.count)
        let au: [UInt8] = [UInt8(n >> 24), UInt8((n >> 16) & 0xFF), UInt8((n >> 8) & 0xFF), UInt8(n & 0xFF)] + slice
        var block: CMBlockBuffer?
        guard CMBlockBufferCreateWithMemoryBlock(
            allocator: nil, memoryBlock: nil, blockLength: au.count, blockAllocator: nil, customBlockSource: nil,
            offsetToData: 0, dataLength: au.count, flags: kCMBlockBufferAssureMemoryNowFlag, blockBufferOut: &block
        ) == noErr, let block,
              au.withUnsafeBytes({
                  CMBlockBufferReplaceDataBytes(with: $0.baseAddress!, blockBuffer: block, offsetIntoDestination: 0, dataLength: au.count)
              }) == noErr
        else { return false }
        var sample: CMSampleBuffer?
        var size = au.count
        guard CMSampleBufferCreateReady(
            allocator: nil, dataBuffer: block, formatDescription: fmt, sampleCount: 1,
            sampleTimingEntryCount: 0, sampleTimingArray: nil, sampleSizeEntryCount: 1, sampleSizeArray: &size,
            sampleBufferOut: &sample
        ) == noErr, let sample else { return false }
        var decoded = false
        let dst = VTDecompressionSessionDecodeFrame(session, sampleBuffer: sample, flags: [], infoFlagsOut: nil) {
            status, _, image, _, _ in
            decoded = status == noErr && image != nil
        }
        return dst == noErr && decoded
    }()
}

// MARK: - Internal helpers

enum H2XClock {
    @inline(__always)
    static func nowUs() -> UInt64 {
        clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000
    }
}

struct H2XStageSampler {
    private var samples: [UInt64] = []
    private let capacity: Int
    private var count: UInt64 = 0
    private var sumUs: UInt64 = 0
    private var maxUs: UInt64 = 0

    init(capacity: Int = 512) {
        self.capacity = capacity
        samples.reserveCapacity(capacity)
    }

    mutating func record(_ us: UInt64) {
        count &+= 1
        sumUs &+= us
        if us > maxUs { maxUs = us }
        if samples.count < capacity { samples.append(us) }
    }

    mutating func take() -> H2XStageSummary {
        defer {
            samples.removeAll(keepingCapacity: true)
            count = 0
            sumUs = 0
            maxUs = 0
        }
        guard count > 0 else { return .zero }
        let avg = sumUs / count
        let p95: UInt64
        if samples.isEmpty {
            p95 = avg
        } else {
            samples.sort()
            let idx = min(samples.count - 1, ((samples.count * 95 + 99) / 100) - 1)
            p95 = samples[max(0, idx)]
        }
        return H2XStageSummary(count: count, sumUs: sumUs, avgUs: avg, p95Us: p95, maxUs: maxUs)
    }
}

enum H2XAnnexB {
    /// Converts a VideoToolbox HEVC `CMSampleBuffer` to an Annex B byte array (VPS/SPS/PPS
    /// prepended on keyframes).
    static func extractHEVC(_ sbuf: CMSampleBuffer) -> (bytes: [UInt8], key: Bool)? {
        guard let block = CMSampleBufferGetDataBuffer(sbuf) else { return nil }
        var isKey = true
        if let atts = CMSampleBufferGetSampleAttachmentsArray(sbuf, createIfNecessary: false) as? [[CFString: Any]],
           let first = atts.first, let notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool {
            isKey = !notSync
        }
        let length = CMBlockBufferGetDataLength(block)
        var out: [UInt8] = []
        out.reserveCapacity(length + 256)
        var nalLenSize = 4
        if let fmt = CMSampleBufferGetFormatDescription(sbuf) {
            nalLenSize = appendHEVCParameterSets(fmt, into: &out, includeSets: isKey)
        }
        appendNALUnits(from: block, length: length, nalLenSize: nalLenSize, into: &out)
        return (out, isKey)
    }

    private static func appendHEVCParameterSets(_ fmt: CMFormatDescription, into out: inout [UInt8], includeSets: Bool) -> Int {
        var count = 0
        var nalLen: Int32 = 4
        guard CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
            fmt, parameterSetIndex: 0, parameterSetPointerOut: nil, parameterSetSizeOut: nil,
            parameterSetCountOut: &count, nalUnitHeaderLengthOut: &nalLen
        ) == noErr else { return 4 }
        if includeSets {
            for idx in 0..<count {
                var ptr: UnsafePointer<UInt8>?
                var size = 0
                if CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    fmt, parameterSetIndex: idx, parameterSetPointerOut: &ptr, parameterSetSizeOut: &size,
                    parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil
                ) == noErr, let ptr {
                    out.append(contentsOf: [0, 0, 0, 1])
                    out.append(contentsOf: UnsafeBufferPointer(start: ptr, count: size))
                }
            }
        }
        return Int(nalLen)
    }

    private static func appendNALUnits(from block: CMBlockBuffer, length: Int, nalLenSize: Int, into out: inout [UInt8]) {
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
        if CMBlockBufferGetDataPointer(
            block, atOffset: 0, lengthAtOffsetOut: &lenAtOffset, totalLengthOut: &totalLen, dataPointerOut: &dataPtr
        ) == kCMBlockBufferNoErr, lenAtOffset >= length, let ptr = dataPtr {
            ptr.withMemoryRebound(to: UInt8.self, capacity: length) { convert($0, count: length) }
            return
        }
        var avcc = [UInt8](repeating: 0, count: length)
        if CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: length, destination: &avcc) == kCMBlockBufferNoErr {
            avcc.withUnsafeBufferPointer { if let base = $0.baseAddress { convert(base, count: length) } }
        }
    }
}

/// Pure NEON pack/unpack wrappers operating directly on locked `CVPixelBuffer`s.
public enum H2XPixelBuffer {
    public static func isNV12(_ pb: CVPixelBuffer) -> Bool {
        let fmt = CVPixelBufferGetPixelFormatType(pb)
        return fmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            || fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
    }

    public static func is444Biplanar(_ pb: CVPixelBuffer) -> Bool {
        let fmt = CVPixelBufferGetPixelFormatType(pb)
        return fmt == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange
            || fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange
    }

    /// Packs full-res NV12 `src` (`W x H`) into half-height H2X `444v` `dst` (`W x H/2`) on CPU NEON (0% GPU).
    @discardableResult
    public static func pack(nv12 src: CVPixelBuffer, into dst: CVPixelBuffer, layout: H2XLayout) -> Bool {
        let w = CVPixelBufferGetWidth(src)
        let h = CVPixelBufferGetHeight(src)
        guard w == CVPixelBufferGetWidth(dst), h / 2 == CVPixelBufferGetHeight(dst),
              isNV12(src), is444Biplanar(dst) else { return false }
        guard CVPixelBufferLockBaseAddress(src, .readOnly) == kCVReturnSuccess else { return false }
        defer { CVPixelBufferUnlockBaseAddress(src, .readOnly) }
        guard CVPixelBufferLockBaseAddress(dst, []) == kCVReturnSuccess else { return false }
        defer { CVPixelBufferUnlockBaseAddress(dst, []) }

        var s = H2XNv12Planes(
            y: CVPixelBufferGetBaseAddressOfPlane(src, 0)?.assumingMemoryBound(to: UInt8.self),
            y_stride: CVPixelBufferGetBytesPerRowOfPlane(src, 0),
            uv: CVPixelBufferGetBaseAddressOfPlane(src, 1)?.assumingMemoryBound(to: UInt8.self),
            uv_stride: CVPixelBufferGetBytesPerRowOfPlane(src, 1)
        )
        var d = H2XBiplanarPlanes(
            y: CVPixelBufferGetBaseAddressOfPlane(dst, 0)?.assumingMemoryBound(to: UInt8.self),
            y_stride: CVPixelBufferGetBytesPerRowOfPlane(dst, 0),
            cbcr: CVPixelBufferGetBaseAddressOfPlane(dst, 1)?.assumingMemoryBound(to: UInt8.self),
            cbcr_stride: CVPixelBufferGetBytesPerRowOfPlane(dst, 1)
        )
        return h2x_pack_nv12_to_444v(&s, &d, Int32(w), Int32(h), layout.cLayout)
    }

    /// Unpacks half-height H2X `444v` `src` (`W x H/2`) back into full-res NV12 `dst` (`W x H`) on CPU NEON.
    @discardableResult
    public static func unpack(h2x444 src: CVPixelBuffer, into dst: CVPixelBuffer, layout: H2XLayout) -> Bool {
        let w = CVPixelBufferGetWidth(dst)
        let h = CVPixelBufferGetHeight(dst)
        guard w == CVPixelBufferGetWidth(src), h / 2 == CVPixelBufferGetHeight(src),
              is444Biplanar(src), isNV12(dst) else { return false }
        guard CVPixelBufferLockBaseAddress(src, .readOnly) == kCVReturnSuccess else { return false }
        defer { CVPixelBufferUnlockBaseAddress(src, .readOnly) }
        guard CVPixelBufferLockBaseAddress(dst, []) == kCVReturnSuccess else { return false }
        defer { CVPixelBufferUnlockBaseAddress(dst, []) }

        var s = H2XBiplanarPlanes(
            y: CVPixelBufferGetBaseAddressOfPlane(src, 0)?.assumingMemoryBound(to: UInt8.self),
            y_stride: CVPixelBufferGetBytesPerRowOfPlane(src, 0),
            cbcr: CVPixelBufferGetBaseAddressOfPlane(src, 1)?.assumingMemoryBound(to: UInt8.self),
            cbcr_stride: CVPixelBufferGetBytesPerRowOfPlane(src, 1)
        )
        var d = H2XNv12Planes(
            y: CVPixelBufferGetBaseAddressOfPlane(dst, 0)?.assumingMemoryBound(to: UInt8.self),
            y_stride: CVPixelBufferGetBytesPerRowOfPlane(dst, 0),
            uv: CVPixelBufferGetBaseAddressOfPlane(dst, 1)?.assumingMemoryBound(to: UInt8.self),
            uv_stride: CVPixelBufferGetBytesPerRowOfPlane(dst, 1)
        )
        return h2x_unpack_444v_to_nv12(&s, &d, Int32(w), Int32(h), layout.cLayout)
    }

    /// Attaches standard BT.709 video-range metadata to an output CVPixelBuffer.
    public static func attachBT709(_ pb: CVPixelBuffer) {
        CVBufferSetAttachment(pb, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2, .shouldPropagate)
        CVBufferSetAttachment(pb, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2, .shouldPropagate)
        CVBufferSetAttachment(pb, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2, .shouldPropagate)
    }
}
