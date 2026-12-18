import CH2X
import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

/// Standalone hardware decoder + NEON unpacker for H2X (Half-height 2x) streams.
///
/// Decodes `W x H/2` Annex B `HEVC Main 4:4:4` access units via hardware `VTDecompressionSession`
/// into `444v` buffers, then unpacks them on CPU NEON (~0.27 ms at 4K on M4) into pooled
/// full-resolution `W x H` `420v` IOSurface-backed `CVPixelBuffer`s ready for `AVSampleBufferDisplayLayer`.
public final class H2XDecoder {
    public var layout: H2XLayout

    private var paramSets: [[UInt8]] = []
    private var format: CMVideoFormatDescription?
    private var session: VTDecompressionSession?
    private var outputPool: CVPixelBufferPool?
    private var outputSize: (Int, Int) = (0, 0)
    private var hasFormat: Bool { format != nil }

    public init(layout: H2XLayout = .haar) {
        self.layout = layout
    }

    deinit {
        invalidate()
    }

    /// Resets the decoder session and parameter sets (e.g. on reconnect or stream error).
    public func reset(layout: H2XLayout? = nil) {
        if let layout { self.layout = layout }
        invalidate()
    }

    public func invalidate() {
        if let s = session { VTDecompressionSessionInvalidate(s) }
        session = nil
        format = nil
        paramSets = []
        outputPool = nil
        outputSize = (0, 0)
    }

    /// True once VPS/SPS/PPS have been parsed from a keyframe.
    public var ready: Bool { hasFormat }

    /// Decodes one Annex B H2X access unit and unpacks it into a full-res
    /// `W x H` `420v` IOSurface-backed `CVPixelBuffer`.
    ///
    /// Synchronous (`flags: []`), so the decoded buffer is returned directly without extra queuing.
    public func decode(annexB data: [UInt8], isKeyFrame: Bool) throws -> CVPixelBuffer? {
        var ps: [(Int, [UInt8])] = []
        var units: [Range<Int>] = []
        for r in Self.nalRanges(data) {
            let nalType = Int((data[r.lowerBound] >> 1) & 0x3F)
            if (32...34).contains(nalType) {
                ps.append((nalType, Array(data[r])))
            } else if nalType != 35 {
                units.append(r)
            }
        }
        if !ps.isEmpty {
            var seen = Set<Int>()
            let sets = ps.sorted { $0.0 < $1.0 }.filter { seen.insert($0.0).inserted }.map { $0.1 }
            if sets != paramSets {
                guard let fmt = Self.makeHEVCFormat(sets) else {
                    throw H2XError.decodeFailed(-12909)
                }
                format = fmt
                paramSets = sets
                try recreateSession(for: fmt)
            }
        }
        guard let fmt = format, let session, !units.isEmpty else { return nil }

        let total = units.reduce(0) { $0 + 4 + $1.count }
        var block: CMBlockBuffer?
        let bbSt = CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault, memoryBlock: nil, blockLength: total,
            blockAllocator: kCFAllocatorDefault, customBlockSource: nil,
            offsetToData: 0, dataLength: total, flags: kCMBlockBufferAssureMemoryNowFlag,
            blockBufferOut: &block
        )
        guard bbSt == noErr, let bb = block else { throw H2XError.decodeFailed(bbSt) }
        var ptr: UnsafeMutablePointer<CChar>?
        guard CMBlockBufferGetDataPointer(bb, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: nil, dataPointerOut: &ptr) == noErr,
              let base = ptr else { throw H2XError.decodeFailed(-12909) }
        let dst = UnsafeMutableRawPointer(base)
        var off = 0
        data.withUnsafeBytes { src in
            for r in units {
                let len = UInt32(r.count).bigEndian
                withUnsafeBytes(of: len) { dst.advanced(by: off).copyMemory(from: $0.baseAddress!, byteCount: 4) }
                dst.advanced(by: off + 4).copyMemory(from: src.baseAddress! + r.lowerBound, byteCount: r.count)
                off += 4 + r.count
            }
        }

        var sb: CMSampleBuffer?
        var size = total
        let sbSt = CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault, dataBuffer: bb, formatDescription: fmt, sampleCount: 1,
            sampleTimingEntryCount: 0, sampleTimingArray: nil, sampleSizeEntryCount: 1, sampleSizeArray: &size,
            sampleBufferOut: &sb
        )
        guard sbSt == noErr, let sample = sb else { throw H2XError.decodeFailed(sbSt) }
        if !isKeyFrame, let atts = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true),
           CFArrayGetCount(atts) > 0 {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(atts, 0), to: CFMutableDictionary.self)
            CFDictionarySetValue(
                dict,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_NotSync).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque()
            )
        }

        var decodedH2X: CVPixelBuffer?
        var decodeStatus: OSStatus = noErr
        let st = VTDecompressionSessionDecodeFrame(session, sampleBuffer: sample, flags: [], infoFlagsOut: nil) {
            status, _, image, _, _ in
            decodeStatus = status
            if status == noErr, let image {
                decodedH2X = image
            }
        }
        guard st == noErr else { throw H2XError.decodeFailed(st) }
        guard decodeStatus == noErr else { throw H2XError.decodeFailed(decodeStatus) }
        guard let h2xBuf = decodedH2X else { return nil }

        let fullW = CVPixelBufferGetWidth(h2xBuf)
        let fullH = CVPixelBufferGetHeight(h2xBuf) * 2
        let pool = try ensureOutputPool(width: fullW, height: fullH)
        var outPb: CVPixelBuffer?
        let allocSt = CVPixelBufferPoolCreatePixelBuffer(nil, pool, &outPb)
        guard allocSt == kCVReturnSuccess, let nv12 = outPb else {
            throw H2XError.poolCreationFailed(allocSt)
        }
        guard H2XPixelBuffer.unpack(h2x444: h2xBuf, into: nv12, layout: layout) else {
            throw H2XError.decodeFailed(-12909)
        }
        H2XPixelBuffer.attachBT709(nv12)
        return nv12
    }

    /// Wraps an unpacked `420v` IOSurface `CVPixelBuffer` in an uncompressed immediate-display
    /// `CMSampleBuffer` suitable for `AVSampleBufferDisplayLayer.enqueue(_:)`.
    public static func makeDisplaySampleBuffer(from pixelBuffer: CVPixelBuffer) -> CMSampleBuffer? {
        var fmt: CMVideoFormatDescription?
        guard CMVideoFormatDescriptionCreateForImageBuffer(
            allocator: kCFAllocatorDefault, imageBuffer: pixelBuffer, formatDescriptionOut: &fmt
        ) == noErr, let fmt else { return nil }

        var timing = CMSampleTimingInfo(
            duration: .invalid,
            presentationTimeStamp: CMClockGetTime(CMClockGetHostTimeClock()),
            decodeTimeStamp: .invalid
        )
        var sample: CMSampleBuffer?
        guard CMSampleBufferCreateReadyWithImageBuffer(
            allocator: kCFAllocatorDefault,
            imageBuffer: pixelBuffer,
            formatDescription: fmt,
            sampleTiming: &timing,
            sampleBufferOut: &sample
        ) == noErr, let sample else { return nil }

        if let atts = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true),
           CFArrayGetCount(atts) > 0 {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(atts, 0), to: CFMutableDictionary.self)
            CFDictionarySetValue(
                dict,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque()
            )
        }
        return sample
    }

    private func recreateSession(for fmt: CMVideoFormatDescription) throws {
        if let s = session { VTDecompressionSessionInvalidate(s) }
        session = nil
        var specDict: [String: Any] = [:]
        #if os(macOS)
        specDict[kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder as String] = true
        #else
        if #available(iOS 17.0, *) {
            specDict[kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder as String] = true
        }
        #endif
        let attrs: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange,
            kCVPixelBufferIOSurfacePropertiesKey as String: [:] as [String: Any],
        ]
        var s: VTDecompressionSession?
        let st = VTDecompressionSessionCreate(
            allocator: nil,
            formatDescription: fmt,
            decoderSpecification: specDict.isEmpty ? nil : (specDict as CFDictionary),
            imageBufferAttributes: attrs as CFDictionary,
            outputCallback: nil,
            decompressionSessionOut: &s
        )
        guard st == noErr, let s else { throw H2XError.sessionCreationFailed(st) }
        session = s
    }

    private func ensureOutputPool(width: Int, height: Int) throws -> CVPixelBufferPool {
        if let outputPool, outputSize == (width, height) {
            return outputPool
        }
        let poolAttrs: [String: Any] = [
            kCVPixelBufferPoolMinimumBufferCountKey as String: 4,
        ]
        let bufAttrs: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            kCVPixelBufferWidthKey as String: width,
            kCVPixelBufferHeightKey as String: height,
            kCVPixelBufferIOSurfacePropertiesKey as String: [:] as [String: Any],
        ]
        var pool: CVPixelBufferPool?
        let st = CVPixelBufferPoolCreate(nil, poolAttrs as CFDictionary, bufAttrs as CFDictionary, &pool)
        guard st == kCVReturnSuccess, let pool else { throw H2XError.poolCreationFailed(st) }
        outputPool = pool
        outputSize = (width, height)
        return pool
    }

    private static func nalRanges(_ d: [UInt8]) -> [Range<Int>] {
        var out: [Range<Int>] = []
        var starts: [(code: Int, nal: Int)] = []
        let n = d.count
        var i = 0
        while i + 3 <= n {
            if d[i] == 0 && d[i + 1] == 0 {
                if d[i + 2] == 1 {
                    starts.append((i, i + 3)); i += 3; continue
                }
                if d[i + 2] == 0 && i + 3 < n && d[i + 3] == 1 {
                    starts.append((i, i + 4)); i += 4; continue
                }
            }
            i += 1
        }
        for (k, s) in starts.enumerated() {
            let end = k + 1 < starts.count ? starts[k + 1].code : n
            if end > s.nal { out.append(s.nal..<end) }
        }
        return out
    }

    private static func makeHEVCFormat(_ sets: [[UInt8]]) -> CMVideoFormatDescription? {
        let copies = sets.map { arr -> UnsafeMutablePointer<UInt8> in
            let p = UnsafeMutablePointer<UInt8>.allocate(capacity: max(arr.count, 1))
            if !arr.isEmpty { arr.withUnsafeBufferPointer { p.initialize(from: $0.baseAddress!, count: arr.count) } }
            return p
        }
        defer { copies.forEach { $0.deallocate() } }
        let ptrs = copies.map { UnsafePointer($0) }
        let sizes = sets.map { $0.count }
        var fmt: CMVideoFormatDescription?
        let st: OSStatus = ptrs.withUnsafeBufferPointer { p in
            sizes.withUnsafeBufferPointer { s in
                CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    allocator: kCFAllocatorDefault,
                    parameterSetCount: sets.count,
                    parameterSetPointers: p.baseAddress!,
                    parameterSetSizes: s.baseAddress!,
                    nalUnitHeaderLength: 4,
                    extensions: nil,
                    formatDescriptionOut: &fmt
                )
            }
        }
        return st == noErr ? fmt : nil
    }
}
