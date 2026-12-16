// Run without a video session or Rust symbols from the repository root:
// swiftc host/Sources/UulanMac/AtlasPacer.swift host/Tests/AtlasPacerTests.swift -o target/test-pacer && target/test-pacer
@main
enum AtlasPacerTests {
    static func main() {
        var pacer = AtlasPacer()
        let size = 1024 * 768
        func observe(_ start: UInt64, _ end: UInt64, key: Bool = false) {
            pacer.observe(pixels: size, prepareUs: 1_000, submitUs: start, doneUs: end, key: key, fps: 144)
        }
        func admit(_ submit: UInt64, age: UInt64 = 0, backlog: UInt64 = 0) -> AtlasPacer.Admission {
            pacer.admission(pixels: size, submitUs: submit, nowUs: submit + age, fps: 144, backlogUs: backlog)
        }

        // No timing history on start, across a resize, or after an idle period.
        observe(0, 20_000, key: true)
        precondition(admit(20_000) == .now)
        for t in stride(from: UInt64(20_000), to: 36_000, by: 4_000) { observe(t, t + 4_000) }
        precondition(admit(36_000) == .now)
        precondition(admit(36_000, backlog: 4_000) == .afterUs(2_200))
        precondition(admit(36_000, age: 2_200, backlog: 4_000) == .now)
        precondition(admit(36_000, age: 14_000) == .onCompletion)
        precondition(admit(36_000, backlog: 7_000) == .onCompletion)
        precondition(pacer.admission(pixels: size / 2, submitUs: 36_000, nowUs: 36_000, fps: 144, backlogUs: 0) == .now)

        // Three slow overlapping pictures trigger one-at-a-time submission for six samples.
        for t in stride(from: UInt64(33_000), to: 45_000, by: 4_000) { observe(t, t + 7_000) }
        precondition(admit(48_000) == .onCompletion)
        for t in stride(from: UInt64(48_000), to: 72_000, by: 4_000) { observe(t, t + 4_000) }
        precondition(admit(72_000) == .now)
        precondition(admit(72_000, backlog: 4_000) == .afterUs(2_200))
        observe(200_000, 202_000)
        precondition(admit(202_000) == .now)
        print("AtlasPacer tests passed")
    }
}
