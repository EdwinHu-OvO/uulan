import CoreGraphics
import CoreVideo
import Foundation
import IOSurface

/// Whole-display NV12 capture. New SDKs mark these CoreGraphics entry points obsolete.
/// Resolve the three as a unit so a missing implementation just selects ScreenCaptureKit.
final class DisplayStream {
    enum Interruption { case stopped, blank, conversionFailed }

    private typealias Handler = @convention(block) (CGDisplayStreamFrameStatus, UInt64, IOSurfaceRef?, OpaquePointer?) -> Void
    private typealias Create = @convention(c) (CGDirectDisplayID, Int, Int, Int32, CFDictionary,
                                               DispatchQueue, @escaping Handler) -> Unmanaged<CGDisplayStream>?
    private typealias Control = @convention(c) (CGDisplayStream) -> CGError
    private struct API {
        let create: Create
        let start: Control
        let stop: Control

        init?() {
            let scope = UnsafeMutableRawPointer(bitPattern: -2) // RTLD_DEFAULT
            guard let create = dlsym(scope, "CGDisplayStreamCreateWithDispatchQueue"),
                  let start = dlsym(scope, "CGDisplayStreamStart"),
                  let stop = dlsym(scope, "CGDisplayStreamStop") else { return nil }
            self.create = unsafeBitCast(create, to: Create.self)
            self.start = unsafeBitCast(start, to: Control.self)
            self.stop = unsafeBitCast(stop, to: Control.self)
        }
    }

    private static let api = API()
    private let stream: CGDisplayStream
    private let control: API
    private let stopped = DispatchGroup()
    private var started = false
    let usesRGB10: Bool

    init?(display: CGDirectDisplayID, width: Int, height: Int, cursor: Bool, queue: DispatchQueue,
          frame: @escaping (CVPixelBuffer, UInt64) -> Void, interrupted: @escaping (Interruption) -> Void) {
        guard let api = Self.api, let space = CGColorSpace(name: CGColorSpace.sRGB) else { return nil }
        // Direct NV12 keeps a full-screen GPU pass and its fence off the capture
        // queue. RGB10 remains opt-in for smooth gradients on a quiet desktop.
        let converter = ProcessInfo.processInfo.environment["UULAN_CAPTURE"] == "rgb10"
            ? DisplayConverter(width: width, height: height) : nil
        usesRGB10 = converter != nil
        var properties: [String: Any] = [
            "kCGDisplayStreamShowCursor": cursor,
            "kCGDisplayStreamQueueDepth": 8,
            "kCGDisplayStreamMinimumFrameTime": 0.0,
            "kCGDisplayStreamColorSpace": space,
        ]
        let format: OSType
        if usesRGB10 {
            format = kCVPixelFormatType_ARGB2101010LEPacked
        } else {
            format = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            properties["kCGDisplayStreamYCbCrMatrix"] = kCVImageBufferYCbCrMatrix_ITU_R_709_2
        }
        let stopped = self.stopped
        guard let handle = api.create(display, width, height, Int32(bitPattern: format),
                                      properties as CFDictionary, queue, { status, time, surface, _ in
            if status == .stopped {
                stopped.leave()
                interrupted(.stopped)
                return
            }
            if status == .frameBlank { interrupted(.blank); return }
            guard status == .frameComplete, let surface else { return }
            if let converter {
                guard let pb = converter.convert(surface) else {
                    interrupted(.conversionFailed)
                    return
                }
                frame(pb, time)
            } else {
                // Keep the IOSurface in use while comparison and encoding hold the buffer.
                var buffer: Unmanaged<CVPixelBuffer>?
                guard CVPixelBufferCreateWithIOSurface(nil, surface, nil, &buffer) == kCVReturnSuccess,
                      let pb = buffer?.takeRetainedValue(), CVPixelBufferGetPixelFormatType(pb) == format,
                      CVPixelBufferGetWidth(pb) == width, CVPixelBufferGetHeight(pb) == height else { return }
                frame(pb, time)
            }
        }) else { return nil }
        self.stream = handle.takeRetainedValue()
        self.control = api
    }

    func start() -> Bool {
        stopped.enter()
        started = control.start(stream) == .success
        return started
    }

    /// Stop is asynchronous. CoreGraphics requires the handle to live through .stopped.
    func stop() {
        guard started, stopped.wait(timeout: .now()) != .success else { return }
        started = false
        if control.stop(stream) == .success {
            stopped.notify(queue: .global()) { [stream] in withExtendedLifetime(stream) {} }
        }
    }
}
