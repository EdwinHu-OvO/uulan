import CoreMedia
import CoreVideo
import Foundation
import H2X

func fail(_ msg: String) -> Never {
    fputs("FAIL: \(msg)\n", stderr)
    exit(1)
}

func assertTrue(_ cond: Bool, _ msg: String) {
    if !cond { fail(msg) }
}

func makeNV12(width: Int, height: Int, seed: Int = 0) -> CVPixelBuffer {
    var pb: CVPixelBuffer?
    let attrs: [String: Any] = [
        kCVPixelBufferIOSurfacePropertiesKey as String: [:] as [String: Any],
    ]
    let st = CVPixelBufferCreate(
        nil, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, attrs as CFDictionary, &pb
    )
    assertTrue(st == kCVReturnSuccess, "CVPixelBufferCreate NV12 failed (\(st))")
    let buf = pb!
    CVPixelBufferLockBaseAddress(buf, [])
    defer { CVPixelBufferUnlockBaseAddress(buf, []) }
    let yPtr = CVPixelBufferGetBaseAddressOfPlane(buf, 0)!.assumingMemoryBound(to: UInt8.self)
    let yStride = CVPixelBufferGetBytesPerRowOfPlane(buf, 0)
    for y in 0..<height {
        for x in 0..<width {
            // Smooth luma gradient + crisp 1px UI/text bars (realistic desktop/game signal).
            let bg = 24 + ((x * 160) / max(width, 1)) + ((y * 40) / max(height, 1))
            let bar = ((x + seed * 3) % 64 < 2 && (y % 16 < 10)) ? 225 : bg
            yPtr[y * yStride + x] = UInt8(min(235, max(16, bar)))
        }
    }
    let uvPtr = CVPixelBufferGetBaseAddressOfPlane(buf, 1)!.assumingMemoryBound(to: UInt8.self)
    let uvStride = CVPixelBufferGetBytesPerRowOfPlane(buf, 1)
    for y in 0..<(height / 2) {
        for x in stride(from: 0, to: width, by: 2) {
            let u = 80 + (((x + seed * 4) * 90) / max(width, 1))
            let v = 80 + (((y + seed * 2) * 90) / max(height / 2, 1))
            uvPtr[y * uvStride + x] = UInt8(min(240, max(16, u)))
            uvPtr[y * uvStride + x + 1] = UInt8(min(240, max(16, v)))
        }
    }
    H2XPixelBuffer.attachBT709(buf)
    return buf
}

func make444v(width: Int, height: Int) -> CVPixelBuffer {
    var pb: CVPixelBuffer?
    let attrs: [String: Any] = [
        kCVPixelBufferIOSurfacePropertiesKey as String: [:] as [String: Any],
    ]
    let st = CVPixelBufferCreate(
        nil, width, height / 2, kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange, attrs as CFDictionary, &pb
    )
    assertTrue(st == kCVReturnSuccess, "CVPixelBufferCreate 444v failed (\(st))")
    return pb!
}

func psnrNV12(_ a: CVPixelBuffer, _ b: CVPixelBuffer) -> (y: Double, uv: Double, maxYErr: Int, maxUVErr: Int) {
    let w = CVPixelBufferGetWidth(a)
    let h = CVPixelBufferGetHeight(a)
    assertTrue(w == CVPixelBufferGetWidth(b) && h == CVPixelBufferGetHeight(b), "dimension mismatch")
    CVPixelBufferLockBaseAddress(a, .readOnly)
    CVPixelBufferLockBaseAddress(b, .readOnly)
    defer {
        CVPixelBufferUnlockBaseAddress(b, .readOnly)
        CVPixelBufferUnlockBaseAddress(a, .readOnly)
    }
    let ay = CVPixelBufferGetBaseAddressOfPlane(a, 0)!.assumingMemoryBound(to: UInt8.self)
    let by = CVPixelBufferGetBaseAddressOfPlane(b, 0)!.assumingMemoryBound(to: UInt8.self)
    let ays = CVPixelBufferGetBytesPerRowOfPlane(a, 0)
    let bys = CVPixelBufferGetBytesPerRowOfPlane(b, 0)
    var sseY: Double = 0
    var maxY = 0
    for y in 0..<h {
        for x in 0..<w {
            let d = abs(Int(ay[y * ays + x]) - Int(by[y * bys + x]))
            if d > maxY { maxY = d }
            sseY += Double(d * d)
        }
    }
    let auv = CVPixelBufferGetBaseAddressOfPlane(a, 1)!.assumingMemoryBound(to: UInt8.self)
    let buv = CVPixelBufferGetBaseAddressOfPlane(b, 1)!.assumingMemoryBound(to: UInt8.self)
    let auvs = CVPixelBufferGetBytesPerRowOfPlane(a, 1)
    let buvs = CVPixelBufferGetBytesPerRowOfPlane(b, 1)
    var sseUV: Double = 0
    var maxUV = 0
    for y in 0..<(h / 2) {
        for x in 0..<w {
            let d = abs(Int(auv[y * auvs + x]) - Int(buv[y * buvs + x]))
            if d > maxUV { maxUV = d }
            sseUV += Double(d * d)
        }
    }
    let psnr = { (sse: Double, n: Double) -> Double in
        sse == 0 ? 99.9 : 10.0 * log10((255.0 * 255.0) / (sse / n))
    }
    return (psnr(sseY, Double(w * h)), psnr(sseUV, Double(w * h / 2)), maxY, maxUV)
}

// 1. NEON pack/unpack exactness tests across multiple resolutions & alignments (incl. width % 4 == 2, odd H/2, ultrawide, portrait, 5K).
let neonSizes = [
    (66, 34), (68, 34), (640, 360), (1280, 720), (1282, 722),
    (1920, 1080), (2074, 1166), (2560, 1440), (3440, 1440),
    (1440, 2560), (3574, 2010), (3840, 2160), (5120, 2880),
]
for (w, h) in neonSizes {
    let src = makeNV12(width: w, height: h, seed: w)
    let packed = make444v(width: w, height: h)
    let dst = makeNV12(width: w, height: h, seed: 99)

    assertTrue(H2XPixelBuffer.pack(nv12: src, into: packed, layout: .interleaved), "interleaved pack failed")
    assertTrue(H2XPixelBuffer.unpack(h2x444: packed, into: dst, layout: .interleaved), "interleaved unpack failed")
    let mi = psnrNV12(src, dst)
    assertTrue(mi.maxYErr == 0 && mi.maxUVErr == 0, "interleaved not bit-exact for \(w)x\(h): \(mi)")

    assertTrue(H2XPixelBuffer.pack(nv12: src, into: packed, layout: .haar), "haar pack failed")
    assertTrue(H2XPixelBuffer.unpack(h2x444: packed, into: dst, layout: .haar), "haar unpack failed")
    let mh = psnrNV12(src, dst)
    assertTrue(mh.maxYErr <= 1 && mh.maxUVErr == 0 && mh.y > 50.0, "haar accuracy failed for \(w)x\(h): \(mh)")
}
print("OK: NEON pack/unpack verified for interleaved (bit-exact) & haar (<=1 LSB, >50 dB) across \(neonSizes.count) resolutions (66x34..5120x2880)")

// 2. Hardware encode -> Annex B -> hardware decode round-trip across multiple resolutions.
assertTrue(H2XCapabilities.isHardwareEncodeSupported(), "HW HEVC Main 4:4:4 encode unsupported")
assertTrue(H2XCapabilities.isHardwareDecodeSupported(), "HW HEVC Main 4:4:4 decode unsupported")

let hwCases: [(Int, Int, Int, [H2XLayout])] = [
    (640, 360, 15_000, [.haar]),
    (1280, 720, 30_000, H2XLayout.allCases),
    (1920, 1080, 45_000, H2XLayout.allCases),
    (2560, 1440, 60_000, H2XLayout.allCases),
    (3440, 1440, 70_000, [.haar]),
    (1440, 2560, 60_000, [.haar]),
    (3574, 2010, 80_000, H2XLayout.allCases),
    (3840, 2160, 80_000, H2XLayout.allCases),
    (5120, 2880, 120_000, [.haar]),
]
for (w, h, kbps, layouts) in hwCases {
    for layout in layouts {
        let cfg = H2XConfig(width: w, height: h, fps: 144, bitrateKbps: kbps, layout: layout)
        let decoder = H2XDecoder(layout: layout)
        let group = DispatchGroup()
        var received: [H2XEncodedFrame] = []
        let lock = NSLock()
        let encoder = try H2XEncoder(config: cfg, firstFrameId: 10) { frame in
            lock.lock()
            received.append(frame)
            lock.unlock()
            group.leave()
        }
        defer { encoder.invalidate() }

        let n = 6
        var sources: [CVPixelBuffer] = []
        for i in 0..<n {
            let pb = makeNV12(width: w, height: h, seed: i)
            sources.append(pb)
            group.enter()
            let pts = CMTime(value: CMTimeValue(i), timescale: 144)
            let capUs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000
            encoder.submit(pb, pts: pts, captureUs: capUs)
            // Wait for each frame in the accuracy test so newest-frame-wins coalescing doesn't skip one.
            let wr = group.wait(timeout: .now() + 5)
            if wr != .success {
                let st = encoder.takeIntervalStats()
                fail("encode timeout \(w)x\(h) \(layout) at frame \(i): received=\(received.count)/\(n) stats=\(st)")
            }
        }
        assertTrue(received.count == n, "expected \(n) frames, got \(received.count)")
        assertTrue(received[0].isKeyFrame && received[0].frameId == 10, "first frame must be keyframe id=10")

        var minY = 999.0, minUV = 999.0
        for (idx, frame) in received.enumerated() {
            let pb = try decoder.decode(annexB: frame.annexB, isKeyFrame: frame.isKeyFrame)
            assertTrue(pb != nil, "nil decoded frame \(idx)")
            let out = pb!
            assertTrue(CVPixelBufferGetWidth(out) == w && CVPixelBufferGetHeight(out) == h, "wrong decoded size")
            assertTrue(CVPixelBufferGetPixelFormatType(out) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, "wrong pixel format")
            assertTrue(H2XDecoder.makeDisplaySampleBuffer(from: out) != nil, "display sample buffer failed")
            let m = psnrNV12(sources[idx], out)
            minY = min(minY, m.y)
            minUV = min(minUV, m.uv)
        }
        let stats = encoder.takeIntervalStats()
        print(String(format: "OK: %dx%d %@ -> %d frames, packAvg=%.2f ms, encAvg=%.2f ms, pipeAvg=%.2f ms, minPSNR Y=%.1f dB UV=%.1f dB",
                     w, h, "\(layout)", stats.encoded,
                     Double(stats.pack.avgUs) / 1000.0, Double(stats.encode.avgUs) / 1000.0,
                     Double(stats.pipeline.avgUs) / 1000.0, minY, minUV))
        assertTrue(minY > 28.0 && minUV > 28.0, "PSNR too low: Y=\(minY) UV=\(minUV)")
    }
}

// 3. 4K 144Hz sustained burst throughput sanity test (Haar, 120 frames paced at 144 Hz after 1 warmup IDR).
do {
    let w = 3840, h = 2160
    let cfg = H2XConfig(width: w, height: h, fps: 144, bitrateKbps: 80_000, layout: .haar)
    let lock = NSLock()
    var outCount = 0
    let encoder = try H2XEncoder(config: cfg, firstFrameId: 1) { _ in
        lock.lock()
        outCount += 1
        lock.unlock()
    }
    defer { encoder.invalidate() }
    let pool = [makeNV12(width: w, height: h, seed: 1), makeNV12(width: w, height: h, seed: 2),
                makeNV12(width: w, height: h, seed: 3), makeNV12(width: w, height: h, seed: 4)]

    // Warm up the first cold IDR.
    encoder.submit(pool[0], pts: CMTime(value: 0, timescale: 144), captureUs: clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000)
    let warmEnd = Date().addingTimeInterval(2.0)
    while Date() < warmEnd {
        lock.lock(); let c = outCount; lock.unlock()
        if c >= 1 { break }
        usleep(500)
    }
    _ = encoder.takeIntervalStats()
    lock.lock(); outCount = 0; lock.unlock()

    let total = 120
    let startNs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
    for i in 1...total {
        let targetNs = startNs + UInt64(i - 1) * 1_000_000_000 / 144
        while clock_gettime_nsec_np(CLOCK_UPTIME_RAW) < targetNs {
            usleep(100)
        }
        let nowUs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000
        encoder.submit(pool[i % pool.count], pts: CMTime(value: CMTimeValue(i), timescale: 144), captureUs: nowUs)
    }
    let drainEnd = Date().addingTimeInterval(2.0)
    while Date() < drainEnd {
        lock.lock(); let c = outCount; lock.unlock()
        if c >= total { break }
        usleep(500)
    }
    let elapsedS = Double(clock_gettime_nsec_np(CLOCK_UPTIME_RAW) - startNs) / 1e9
    let stats = encoder.takeIntervalStats()
    let fps = Double(stats.encoded) / elapsedS
    print(String(format: "OK: 4K144 Haar paced burst -> %.1f fps (%d/%d, drop=%d), pack=%.2f ms (p95=%.2f), enc=%.2f ms (p95=%.2f), pipe=%.2f ms (p95=%.2f)",
                 fps, stats.encoded, total, stats.dropped,
                 Double(stats.pack.avgUs) / 1000.0, Double(stats.pack.p95Us) / 1000.0,
                 Double(stats.encode.avgUs) / 1000.0, Double(stats.encode.p95Us) / 1000.0,
                 Double(stats.pipeline.avgUs) / 1000.0, Double(stats.pipeline.p95Us) / 1000.0))
    assertTrue(fps > 130.0 && stats.dropped == 0, "4K144 throughput below target: \(fps) fps, dropped=\(stats.dropped)")
}
print("ALL H2X VERIFICATION CHECKS PASSED!")
