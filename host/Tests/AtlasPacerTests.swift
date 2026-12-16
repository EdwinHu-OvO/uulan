// Run without a video session or Rust symbols from the repository root:
// swiftc host/Sources/UulanMac/AtlasPacer.swift host/Tests/AtlasPacerTests.swift -o target/test-pacer && target/test-pacer
@main
enum AtlasPacerTests {
    static func main() {
        var pacer = AtlasPacer()
        let medium = 1024 * 768
        let small = 256 * 192
        let large = 2048 * 1536

        func observe(px: Int, from start: UInt64, to end: UInt64, key: Bool = false) -> UInt64 {
            pacer.observe(pixels: px, pictures: 1, prepareUs: 1_000, submitUs: start, doneUs: end,
                          key: key, region: true, fps: 144)
        }
        func admit(px: Int, pictures: Int = 1, submit: UInt64, age: UInt64 = 0, backlog: UInt64 = 0) -> AtlasPacer.Admission {
            pacer.admission(inFlightPixels: px, inFlightPictures: pictures, submitUs: submit,
                            nextRegion: true, nowUs: submit + age, fps: 144, backlogUs: backlog)
        }

        // Cold start / IDR does not block the first P-frame probe.
        precondition(observe(px: medium, from: 0, to: 20_000, key: true) == 20_000)
        precondition(admit(px: medium, submit: 20_000) == .now)

        // Learn sustainable ASIC pixel bandwidth from 4 ms 1024x768 P-frames (~240 MP/s).
        for t in stride(from: UInt64(20_000), to: 36_000, by: 4_000) {
            precondition(observe(px: medium, from: t, to: t + 4_000) == 4_000)
        }
        precondition((210...270).contains(pacer.estimatedBandwidthMpps))
        if case .afterUs(let wait) = admit(px: medium, submit: 36_000) {
            precondition((2_100...2_600).contains(wait))
        } else {
            preconditionFailure("expected JIT delay for medium atlas")
        }
        precondition(admit(px: medium, submit: 36_000, age: 2_350) == .now)
        precondition(admit(px: medium, submit: 36_000, age: 14_000) == .onCompletion)
        precondition(admit(px: medium, submit: 36_000, backlog: 7_000) == .onCompletion)

        // Tier changes keep the learned ASIC bandwidth instead of resetting: tiny atlases submit
        // immediately, large / dual atlases scale up the predicted service time on frame 1.
        precondition(admit(px: small, submit: 36_000) == .now)
        if case .afterUs(let bigWait) = admit(px: large, submit: 36_000) {
            precondition(bigWait > 10_000)
        } else {
            preconditionFailure("expected scaled JIT delay for large atlas")
        }
        precondition(pacer.predictServiceUs(pixels: medium, pictures: 2) > pacer.predictServiceUs(pixels: medium, pictures: 1))

        // Four heavily queued overlapping submissions raise the headroom and drain one frame
        // (not six), then pipelined JIT pacing resumes by itself.
        let basePred = pacer.predictServiceUs(pixels: medium)
        var cursor: UInt64 = 36_000
        for _ in 0..<4 {
            let done = cursor + 4_500
            precondition(observe(px: medium, from: cursor - 3_000, to: done) == 4_500)
            cursor = done
        }
        precondition(pacer.predictServiceUs(pixels: medium) > basePred)
        precondition(admit(px: medium, submit: cursor) == .onCompletion)
        _ = observe(px: medium, from: cursor, to: cursor + 4_000)
        if case .afterUs = admit(px: medium, submit: cursor + 4_000) {} else {
            preconditionFailure("expected JIT pacing to resume after single-frame drain")
        }

        // An idle pause resets the pipeline timestamps but keeps the learned pixel bandwidth.
        _ = observe(px: small, from: 500_000, to: 501_000)
        precondition(admit(px: small, submit: 501_000) == .now)
        precondition((200...270).contains(pacer.estimatedBandwidthMpps))
        print("AtlasPacer tests passed")
    }
}
