import CoreVideo
import CUulan
import Foundation
import UulanAppleCore

/// One full HEVC reference chain and up to three cached local sizes.
/// The NV12 capture reference is used strictly for equality tests, never as a
/// predictor for residuals applied to a lossy client canvas.
final class HEVCRegionEncoder {
    enum Route: UInt8 { case full, still, moves, atlas, masked, inlinePixels }
    struct Packet {
        let bytes: [UInt8]
        let key: Bool
        let route: Route
        let pixels: Int
        let preparedUs: UInt64
    }

    private final class Track {
        let encoder: FFmpegEncoder
        var fps: Int
        var kbps: Int
        var needsKey = true
        var restart = false

        init(width: Int, height: Int, fps: Int, kbps: Int) throws {
            encoder = try FFmpegEncoder(width: width, height: height, fps: fps,
                                        bitrateKbps: kbps, hevc: true, chroma444: false)
            self.fps = fps
            self.kbps = kbps
        }

        func encode(_ buffer: CVPixelBuffer, captureUs: UInt64, fps: Int, kbps: Int) throws -> FFmpegEncoder.Packet {
            do {
                // Apply rate changes only to the active track. Reopening the
                // small encoder must never force a full desktop refresh.
                if restart || self.fps != fps || self.kbps != kbps {
                    try encoder.updateRate(fps: fps, bitrateKbps: kbps)
                    self.fps = fps
                    self.kbps = kbps
                    restart = false
                    needsKey = true
                }
                guard let p = try encoder.encode(buffer, captureUs: captureUs, forceKey: needsKey),
                      !needsKey || p.key else {
                    throw HostError.encoder("HEVC 局部更新缺少同步画面")
                }
                needsKey = false
                return p
            } catch {
                restart = true
                throw error
            }
        }
    }

    private let width, height: Int
    private let full: Track
    private let tiered: Bool
    // Keys are packed actual dimensions, not the screen size. The viewer
    // follows this same LRU order. Every newly opened track begins with IDR.
    private var tracks: [(size: UInt32, track: Track)] = []
    private var pools: [UInt32: CVPixelBufferPool] = [:]
    private var retryAfter: [UInt32: UInt64] = [:]
    private(set) var reference: CVPixelBuffer?
    private var base: UInt32 = 0

    private static func atlasRate(_ kbps: Int, pixels: Int, canvas: Int) -> Int {
        min(kbps, max(4_000, kbps * pixels * 2 / canvas))
    }

    init(width: Int, height: Int, fps: Int, kbps: Int, tiered: Bool) throws {
        guard width > 0, height > 0, width <= 8192, height <= 8192, width % 2 == 0, height % 2 == 0 else {
            throw HostError.encoder("HEVC 局部更新不支持该尺寸")
        }
        self.width = width
        self.height = height
        self.tiered = tiered
        full = try Track(width: width, height: height, fps: fps, kbps: kbps)
        let version = tiered ? "UHR2" : "UHR1"
        log("encoder: HEVC \(version) \(width)x\(height)@\(fps), \(kbps)kbps")
    }

    private func atlasBuffer(_ size: UInt32) -> CVPixelBuffer? {
        if pools[size] == nil {
            let attrs: [String: Any] = [
                kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                kCVPixelBufferWidthKey as String: Int(size >> 16),
                kCVPixelBufferHeightKey as String: Int(size & 65535),
                kCVPixelBufferIOSurfacePropertiesKey as String: [:] as [String: Any],
            ]
            var pool: CVPixelBufferPool?
            guard CVPixelBufferPoolCreate(nil, nil, attrs as CFDictionary, &pool) == kCVReturnSuccess else { return nil }
            pools[size] = pool
        }
        var buffer: CVPixelBuffer?
        guard let pool = pools[size],
              CVPixelBufferPoolCreatePixelBuffer(nil, pool, &buffer) == kCVReturnSuccess else { return nil }
        return buffer
    }

    private func atlasTrack(_ size: UInt32, fps: Int, kbps: Int) -> Track? {
        if let i = tracks.firstIndex(where: { $0.size == size }) {
            let entry = tracks.remove(at: i)
            tracks.append(entry)
            return entry.track
        }
        if Clock.nowUs() < (retryAfter[size] ?? 0) { return nil }
        let w = Int(size >> 16), h = Int(size & 65535)
        // Some hardware admits fewer simultaneous sessions. Release the
        // oldest and retry creation before falling back to a masked frame.
        if tracks.count >= 3 { evictOldest() }
        while true {
            do {
                let track = try Track(width: w, height: h, fps: fps, kbps: kbps)
                tracks.append((size, track))
                retryAfter[size] = nil
                log("HEVC atlas opened \(w)x\(h) \(kbps)kbps")
                return track
            } catch {
                if tracks.isEmpty {
                    retryAfter[size] = Clock.nowUs() + 5_000_000
                    log("HEVC atlas \(w)x\(h) unavailable, masked fallback \(error)")
                    return nil
                }
                evictOldest()
            }
        }
    }

    private func evictOldest() {
        let old = tracks.removeFirst()
        old.track.encoder.close()
        pools[old.size] = nil
    }

    func close() {
        full.encoder.close()
        while !tracks.isEmpty { evictOldest() }
        pools.removeAll()
        reference = nil
    }

    func commit(_ pixels: CVPixelBuffer, id: UInt32) {
        reference = pixels
        base = id
    }

    private func plan(_ image: CVPixelBuffer, previous: CVPixelBuffer) -> (Route, [UInt8], CVPixelBuffer?) {
        if image === previous { return (.still, [], nil) }
        guard CVPixelBufferLockBaseAddress(previous, .readOnly) == kCVReturnSuccess else { return (.full, [], nil) }
        defer { CVPixelBufferUnlockBaseAddress(previous, .readOnly) }
        guard CVPixelBufferLockBaseAddress(image, .readOnly) == kCVReturnSuccess else { return (.full, [], nil) }
        defer { CVPixelBufferUnlockBaseAddress(image, .readOnly) }
        func ptr(_ pb: CVPixelBuffer, _ plane: Int) -> UnsafeMutablePointer<UInt8>? {
            CVPixelBufferGetBaseAddressOfPlane(pb, plane)?.assumingMemoryBound(to: UInt8.self)
        }
        func stride(_ pb: CVPixelBuffer, _ plane: Int) -> Int { CVPixelBufferGetBytesPerRowOfPlane(pb, plane) }
        guard let py = ptr(previous, 0), let puv = ptr(previous, 1),
              let y = ptr(image, 0), let uv = ptr(image, 1) else { return (.full, [], nil) }
        var kind: UInt8 = 0
        var size: UInt32 = 0
        var count = 0
        let bytes = uulan_region_prepare(
            py, stride(previous, 0), puv, stride(previous, 1),
            y, stride(image, 0), uv, stride(image, 1),
            UInt16(width), UInt16(height), base, tiered, &kind, &size, &count)
        guard let bytes else { return (kind == 1 ? .still : .full, [], nil) }
        defer { uulan_free_bytes(bytes, count) }
        guard count >= 18, let route = Route(rawValue: kind) else { return (.full, [], nil) }
        let metadata = Array(UnsafeBufferPointer(start: bytes, count: count))
        guard route == .atlas else { return (route, metadata, nil) }
        guard size != 0, Clock.nowUs() >= (retryAfter[size] ?? 0), let atlas = atlasBuffer(size),
              CVPixelBufferLockBaseAddress(atlas, []) == kCVReturnSuccess else { return (.atlas, metadata, nil) }
        defer { CVPixelBufferUnlockBaseAddress(atlas, []) }
        guard let ay = ptr(atlas, 0), let auv = ptr(atlas, 1),
              uulan_region_pack(bytes, count, base, y, stride(image, 0), uv, stride(image, 1),
                                UInt16(width), UInt16(height), ay, stride(atlas, 0), auv, stride(atlas, 1),
                                UInt16(CVPixelBufferGetWidth(atlas)), UInt16(CVPixelBufferGetHeight(atlas))) else {
            return (.atlas, metadata, nil)
        }
        return (.atlas, metadata, atlas)
    }

    // A full-size fallback still updates only the planned rectangles on the
    // canvas. Replace packed source offsets with the destination coordinates.
    private func masked(_ header: inout [UInt8]) {
        header[16] = Route.masked.rawValue
        header[17] = 0
        let moves = Int(header[12]) + 256 * Int(header[13])
        for offset in stride(from: 18 + 12 * moves, to: header.count, by: 12) {
            for i in 0..<4 { header[offset + i] = header[offset + 4 + i] }
        }
    }

    func encode(_ image: CVPixelBuffer, captureUs: UInt64, fps: Int, kbps: Int, forceKey: Bool) throws -> Packet? {
        guard CVPixelBufferGetWidth(image) == width, CVPixelBufferGetHeight(image) == height,
              CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
              CVPixelBufferGetPlaneCount(image) == 2 else { throw HostError.encoder("HEVC regions expect 420v") }
        let decision: (Route, [UInt8], CVPixelBuffer?)
        if !forceKey, let reference {
            decision = plan(image, previous: reference)
        } else {
            full.needsKey = true
            decision = (.full, [], nil)
        }
        var (route, bytes, atlas) = decision
        let prepared = Clock.nowUs()
        if route == .still { return nil }
        if route == .moves || route == .inlinePixels {
            return Packet(bytes: bytes, key: false, route: route, pixels: 0, preparedUs: prepared)
        }
        var buffer = image
        var track = full
        var rate = kbps
        if let atlas {
            let w = CVPixelBufferGetWidth(atlas), h = CVPixelBufferGetHeight(atlas)
            let budget = Self.atlasRate(kbps, pixels: w * h, canvas: width * height)
            if let small = atlasTrack(UInt32(w << 16 | h), fps: fps, kbps: budget) {
                track = small
                buffer = atlas
                rate = budget
            }
        }
        if route == .atlas && track === full {
            masked(&bytes)
            route = .masked
        }
        let pixels = CVPixelBufferGetWidth(buffer) * CVPixelBufferGetHeight(buffer)
        let p = try track.encode(buffer, captureUs: captureUs, fps: fps, kbps: rate)
        if route == .full {
            if p.key {
                for entry in tracks { entry.track.needsKey = true }
            }
            return Packet(bytes: p.bytes, key: p.key, route: route, pixels: pixels, preparedUs: prepared)
        }
        // Inner IDR preserves the tier bits and never resets the canvas.
        if p.key { bytes[17] |= 1 }
        bytes.append(contentsOf: p.bytes)
        return Packet(bytes: bytes, key: false, route: route, pixels: pixels, preparedUs: prepared)
    }
}
