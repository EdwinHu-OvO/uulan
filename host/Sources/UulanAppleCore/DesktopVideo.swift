#if os(macOS)
import CoreImage
import CoreMedia
import CoreVideo
import CUulan
import Foundation
import VideoToolbox

/// Pool-backed, immutable BGRA pictures shared by matching and desktop composition.
public final class DesktopPixelBuffers {
    private let pool: CVPixelBufferPool?
    private lazy var context = CIContext(options: [.cacheIntermediates: false])

    public init(width: Int, height: Int) {
        let attributes: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
            kCVPixelBufferWidthKey as String: width,
            kCVPixelBufferHeightKey as String: height,
            kCVPixelBufferIOSurfacePropertiesKey as String: [:],
            kCVPixelBufferMetalCompatibilityKey as String: true,
        ]
        var pool: CVPixelBufferPool?
        CVPixelBufferPoolCreate(nil, nil, attributes as CFDictionary, &pool)
        self.pool = pool
    }

    public func make() -> CVPixelBuffer? {
        guard let pool else { return nil }
        var buffer: CVPixelBuffer?
        guard CVPixelBufferPoolCreatePixelBuffer(nil, pool, &buffer) == kCVReturnSuccess else { return nil }
        return buffer
    }

    public func convert(_ source: CVPixelBuffer) -> CVPixelBuffer? {
        if CVPixelBufferGetPixelFormatType(source) == kCVPixelFormatType_32BGRA { return source }
        guard let buffer = make() else { return nil }
        context.render(CIImage(cvPixelBuffer: source), to: buffer,
                       bounds: CGRect(x: 0, y: 0, width: CVPixelBufferGetWidth(source), height: CVPixelBufferGetHeight(source)),
                       colorSpace: CGColorSpace(name: CGColorSpace.sRGB))
        return buffer
    }
}

/// Serial VideoToolbox decode and desktop updates. Video decoder references remain owned by VT.
public final class DesktopVideoDecoder {
    private var session: VTDecompressionSession?
    private var format: CMVideoFormatDescription?
    private var pixels: CVPixelBuffer?
    private var frameId: UInt32?
    private var buffers: DesktopPixelBuffers?
    private var size = (0, 0)

    public init() {}

    public func reset() {
        if let session { VTDecompressionSessionInvalidate(session) }
        session = nil
        format = nil
        pixels = nil
        frameId = nil
        buffers = nil
        size = (0, 0)
    }

    deinit { reset() }

    public func decode(_ frame: VideoFrame, builder: SampleBuilder) -> CVPixelBuffer? {
        if frame.desktop { return apply(frame) }
        guard let sample = builder.build(frame), let nextFormat = builder.format else { return nil }
        if session == nil || format.map({ !CMFormatDescriptionEqual($0, otherFormatDescription: nextFormat) }) ?? true {
            reset()
            let attributes = [kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA] as CFDictionary
            let specification = [kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: true] as CFDictionary
            guard VTDecompressionSessionCreate(allocator: nil, formatDescription: nextFormat,
                                               decoderSpecification: specification, imageBufferAttributes: attributes,
                                               outputCallback: nil, decompressionSessionOut: &session) == noErr else { return nil }
            format = nextFormat
        }
        guard let session else { return nil }
        var picture: CVPixelBuffer?
        let status = VTDecompressionSessionDecodeFrame(session, sampleBuffer: sample, flags: [], infoFlagsOut: nil) {
            status, _, image, _, _ in
            if status == noErr { picture = image }
        }
        guard status == noErr, let picture,
              CVPixelBufferGetPixelFormatType(picture) == kCVPixelFormatType_32BGRA else { return nil }
        pixels = picture
        frameId = frame.id
        let nextSize = (CVPixelBufferGetWidth(picture), CVPixelBufferGetHeight(picture))
        if buffers == nil || size != nextSize {
            buffers = DesktopPixelBuffers(width: nextSize.0, height: nextSize.1)
            size = nextSize
        }
        return picture
    }

    private func apply(_ frame: VideoFrame) -> CVPixelBuffer? {
        guard let pixels, let frameId, let destination = buffers?.make(),
              let width = UInt16(exactly: size.0), let height = UInt16(exactly: size.1) else { return nil }
        guard CVPixelBufferLockBaseAddress(pixels, .readOnly) == kCVReturnSuccess else { return nil }
        defer { CVPixelBufferUnlockBaseAddress(pixels, .readOnly) }
        guard CVPixelBufferLockBaseAddress(destination, []) == kCVReturnSuccess else { return nil }
        defer { CVPixelBufferUnlockBaseAddress(destination, []) }
        guard let source = CVPixelBufferGetBaseAddress(pixels), let target = CVPixelBufferGetBaseAddress(destination) else { return nil }
        let applied = frame.data.withUnsafeBufferPointer { data in
            uulan_desktop_apply(data.baseAddress, data.count, source.assumingMemoryBound(to: UInt8.self),
                                CVPixelBufferGetBytesPerRow(pixels), target.assumingMemoryBound(to: UInt8.self),
                                CVPixelBufferGetBytesPerRow(destination), width, height, frameId)
        }
        guard applied else { return nil }
        CVBufferPropagateAttachments(pixels, destination)
        self.pixels = destination
        self.frameId = frame.id
        return destination
    }
}
#endif
