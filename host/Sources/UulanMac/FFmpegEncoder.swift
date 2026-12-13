import CFFmpeg
import CoreVideo
import Foundation
import UulanAppleCore

/// Owns the FFmpeg ABI handle. Encoding and rate changes run on one worker thread.
final class FFmpegEncoder {
    struct Packet {
        let bytes: [UInt8]
        let key: Bool
    }

    let chroma444: Bool
    private var handle: OpaquePointer?
    private var lastPts: Int64 = -1

    init(width: Int, height: Int, fps: Int, bitrateKbps: Int, hevc: Bool, chroma444: Bool) throws {
        var error = [CChar](repeating: 0, count: 256)
        func create(_ use444: Bool) -> OpaquePointer? {
            uulan_vt_create(Int32(width), Int32(height), Int32(fps), Int32(bitrateKbps),
                            hevc ? 1 : 0, use444 ? 1 : 0, &error, error.count)
        }
        let requested444 = hevc && chroma444
        var encoder = create(requested444)
        var actual444 = requested444
        if encoder == nil && requested444 {
            log("encoder: FFmpeg HEVC 4:4:4 unavailable (\(String(cString: error))), falling back to 4:2:0")
            actual444 = false
            encoder = create(false)
        }
        guard let encoder else { throw HostError.encoder(String(cString: error)) }
        handle = encoder
        self.chroma444 = actual444
    }

    deinit { close() }

    func close() {
        if let handle { uulan_vt_close(handle) }
        handle = nil
    }

    func updateRate(fps: Int, bitrateKbps: Int) throws {
        guard let handle else { throw HostError.encoder("FFmpeg encoder closed") }
        guard uulan_vt_update_rate(handle, Int32(fps), Int32(bitrateKbps)) == 0 else {
            throw HostError.encoder(String(cString: uulan_vt_error(handle)))
        }
    }

    func encode(_ buffer: CVPixelBuffer, captureUs: UInt64, forceKey: Bool) throws -> Packet? {
        guard let handle else { throw HostError.encoder("FFmpeg encoder closed") }
        let pts = max(Int64(clamping: captureUs), lastPts + 1)
        lastPts = pts
        var data: UnsafePointer<UInt8>?
        var size: Int32 = 0
        var key: Int32 = 0
        let status = uulan_vt_encode(handle, buffer, pts, forceKey ? 1 : 0, &data, &size, &key)
        guard status >= 0 else { throw HostError.encoder(String(cString: uulan_vt_error(handle))) }
        guard status > 0, let data, size > 0 else { return nil }
        return Packet(bytes: Array(UnsafeBufferPointer(start: data, count: Int(size))), key: key != 0)
    }
}
