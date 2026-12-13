import CoreVideo
import CUulan
import Foundation
import UulanAppleCore

/// Owned exclusively by the encoding worker. A reference advances after enqueueing a frame.
final class DesktopEncoder {
    static let frameBudgetUs: UInt64 = 1_000_000 / 144
    let buffers: DesktopPixelBuffers
    private var reference: CVPixelBuffer?
    private var frameId: UInt32 = 0
    private let width: UInt16
    private let height: UInt16

    enum Update {
        case video
        case unchanged
        case rectangles([UInt8])
    }

    init(width: Int, height: Int) {
        self.width = UInt16(width)
        self.height = UInt16(height)
        buffers = DesktopPixelBuffers(width: width, height: height)
    }

    func invalidate() { reference = nil }

    func commit(_ pixels: CVPixelBuffer?, id: UInt32) {
        reference = pixels
        frameId = id
    }

    func analyze(_ current: CVPixelBuffer, since startUs: UInt64) -> Update {
        guard let reference else { return .video }
        guard Clock.nowUs() - startUs < Self.frameBudgetUs else { return .video }
        guard CVPixelBufferLockBaseAddress(reference, .readOnly) == kCVReturnSuccess else { return .video }
        defer { CVPixelBufferUnlockBaseAddress(reference, .readOnly) }
        guard CVPixelBufferLockBaseAddress(current, .readOnly) == kCVReturnSuccess else { return .video }
        defer { CVPixelBufferUnlockBaseAddress(current, .readOnly) }
        guard let previous = CVPixelBufferGetBaseAddress(reference), let next = CVPixelBufferGetBaseAddress(current) else { return .video }
        let elapsed = Clock.nowUs() - startUs
        guard elapsed < Self.frameBudgetUs else { return .video }
        var status: UInt8 = 0
        var count = 0
        let remaining = Self.frameBudgetUs - elapsed
        let bytes = uulan_desktop_analyze(previous.assumingMemoryBound(to: UInt8.self), CVPixelBufferGetBytesPerRow(reference),
                                         next.assumingMemoryBound(to: UInt8.self), CVPixelBufferGetBytesPerRow(current),
                                         width, height, frameId, UInt32(min(4_000, remaining)), &status, &count)
        if let bytes {
            defer { uulan_free_bytes(bytes, count) }
            return .rectangles(Array(UnsafeBufferPointer(start: bytes, count: count)))
        }
        return status == 1 ? .unchanged : .video
    }
}
