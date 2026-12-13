import CoreVideo
import Foundation
import UulanAppleCore

extension HEVCRegionEncoder {
    /// Exercise the real hardware sessions and the Rust planner with synthetic
    /// NV12 surfaces. No screen capture permission or remote viewer required.
    static func selfTest(_ report: (String) -> Void) throws {
        let w = 3840, h = 2160, fps = 144, kbps = 160_000
        let native = ScreenCapture(preferNative: true, uncapped: true) { _, _, _ in }
        let limited = ScreenCapture(preferNative: true) { _, _, _ in }
        let open = native.pacing(fps: fps, displayHz: 240)
        let minimized = native.pacing(fps: P.hiddenFps, displayHz: 240)
        guard open.native, open.localUs == 0, minimized.localUs == 100_000,
              limited.pacing(fps: fps, displayHz: 240).localUs == 1_000_000 / UInt64(fps) else {
            throw HostError.encoder("unexpected capture pacing")
        }
        report("Uncapped capture has no local pacing")
        let encoder = try HEVCRegionEncoder(width: w, height: h, fps: fps, kbps: kbps, tiered: true)
        defer { encoder.close() }
        let fullDecoder = DesktopVideoDecoder(), smallDecoder = DesktopVideoDecoder()
        let largeDecoder = DesktopVideoDecoder()
        let largeBuilder = SampleBuilder(hevc: true, chroma444: false)
        let fullBuilder = SampleBuilder(hevc: true, chroma444: false)
        let smallBuilder = SampleBuilder(hevc: true, chroma444: false)
        var id: UInt32 = 1
        func image(_ offset: Int, caret: Bool = false, large: Bool = false) throws -> CVPixelBuffer {
            var result: CVPixelBuffer?
            let attrs: [String: Any] = [kCVPixelBufferIOSurfacePropertiesKey as String: [:] as [String: Any]]
            guard CVPixelBufferCreate(nil, w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                                      attrs as CFDictionary, &result) == kCVReturnSuccess,
                  let pb = result, CVPixelBufferLockBaseAddress(pb, []) == kCVReturnSuccess else {
                throw HostError.encoder("NV12 test allocation")
            }
            defer { CVPixelBufferUnlockBaseAddress(pb, []) }
            let pitch = CVPixelBufferGetBytesPerRowOfPlane(pb, 0)
            let pixels = CVPixelBufferGetBaseAddressOfPlane(pb, 0)!.assumingMemoryBound(to: UInt8.self)
            let uv = CVPixelBufferGetBaseAddressOfPlane(pb, 1)!
            memset(uv, 128, CVPixelBufferGetBytesPerRowOfPlane(pb, 1) * h / 2)
            for y in 0..<h {
                let line = pixels.advanced(by: y * pitch)
                for x in 0..<w { line[x] = UInt8(32 + ((x / 3 + y / 5) % 128)) }
            }
            var state: UInt32 = 11
            for y in (300 + offset)..<(1380 + offset) {
                let line = pixels.advanced(by: y * pitch + 500 + offset)
                for x in 0..<1920 {
                    state = state &* 1664525 &+ 1013904223
                    line[x] = UInt8(32 + (state >> 25))
                }
            }
            if caret { pixels[8 * pitch + 5] = 220 }
            if large {
                for y in 0..<1400 { memset(pixels.advanced(by: y * pitch), 200, 2000) }
            }
            return pb
        }
        func send(_ image: CVPixelBuffer, expected: Route, key: Bool = false) throws {
            let start = Clock.nowUs()
            let encoded = try encoder.encode(image, captureUs: start, fps: fps, kbps: kbps, forceKey: key)
            let elapsed = Clock.nowUs() - start
            if expected == .still && encoded == nil { report("still, 0 pixels"); return }
            guard let p = encoded, p.route == expected, !key || p.key else {
                throw HostError.encoder("UHR2 expected \(expected), got \(String(describing: encoded?.route))")
            }
            if p.pixels > 0 {
                let atlas = p.route == .atlas
                let large = atlas && p.pixels == 2048 * 1536
                let builder = large ? largeBuilder : (atlas ? smallBuilder : fullBuilder)
                let decoder = large ? largeDecoder : (atlas ? smallDecoder : fullDecoder)
                var bytes = p.bytes
                var intra = p.key
                if p.route != .full {
                    guard bytes.count >= 18, !p.key else { throw HostError.encoder("UHR2 missing header") }
                    let n = Int(bytes[12]) + 256 * Int(bytes[13]) + Int(bytes[14]) + 256 * Int(bytes[15])
                    guard 18 + 12 * n < bytes.count else { throw HostError.encoder("UHR2 bad copy table") }
                    guard Array(bytes.prefix(4)) == Array("UHR2".utf8),
                          bytes[17] >> 1 == (large ? 6 : (atlas ? 2 : 0)) else {
                        throw HostError.encoder("UHR2 bad tier")
                    }
                    intra = bytes[17] & 1 != 0
                    bytes.removeFirst(18 + 12 * n)
                }
                let frame = VideoFrame(id: id, key: intra, data: bytes)
                guard let output = decoder.decode(frame, builder: builder),
                      CVPixelBufferGetWidth(output) == (large ? 2048 : (atlas ? 512 : w)),
                      CVPixelBufferGetHeight(output) == (large ? 1536 : (atlas ? 384 : h)) else {
                    throw HostError.encoder("UHR2 HEVC decode failed at frame \(id)")
                }
            }
            report("UHR2 \(id) \(expected), \(p.pixels) HEVC pixels, \(p.bytes.count) bytes, prepare+encode \(elapsed) us")
            encoder.commit(image, id: id)
            id &+= 1
        }
        try send(image(0), expected: .full, key: true)
        try send(image(0), expected: .still)
        try send(image(0, caret: true), expected: .inlinePixels)
        try send(image(24), expected: .atlas)
        try send(image(48), expected: .atlas)
        try send(image(48, large: true), expected: .atlas)
        try send(image(48), expected: .full, key: true)
        smallDecoder.reset()
        try send(image(72), expected: .atlas)

        // Reuse captures, excluding generation, decode, transport and display.
        // The timer includes CV locks, motion, packing and the synchronous VT callback.
        let pair = [try image(48), try image(72)]
        var times = [UInt64](), preparation = [UInt64]()
        for n in 0..<52 {
            let surface = pair[n % 2]
            let start = Clock.nowUs()
            guard let p = try encoder.encode(surface, captureUs: start, fps: fps, kbps: kbps, forceKey: false),
                  p.route == .atlas, p.pixels == 512 * 384 else {
                throw HostError.encoder("UHR2 drag path failed")
            }
            let elapsed = Clock.nowUs() - start
            encoder.commit(surface, id: id)
            id &+= 1
            if n >= 4 {
                times.append(elapsed)
                preparation.append(p.preparedUs - start)
            }
        }
        times.sort()
        preparation.sort()
        report("UHR2 4K drag 512x384, 48 samples in us, prepare p50/p95 \(preparation[24])/\(preparation[45]), prepare+encode p50/p95 \(times[24])/\(times[45])")
    }
}
