import UulanAppleCore

extension VideoEncoder {
    struct IntervalStats {
        let encoded: Int
        let dropped: Int
        let superseded: Int
        let keyframes: Int
        let regionAtlas, regionInline, regionMasked, regionMoves, regionFull, regionPixels: Int
        let regionSizes: [String: Int]
        let desktopUpdates: Int
        let unchanged: Int
        let desktopPrepare: StageSummary
        let encQueue: StageSummary
        let encode: StageSummary
        let pipeline: StageSummary
    }
}

/// Accessed under VideoEncoder's queue lock.
struct EncoderMetrics {
    var encoded = 0
    var dropped = 0
    var superseded = 0
    var keyframes = 0
    var regionAtlas = 0, regionInline = 0, regionMasked = 0, regionMoves = 0, regionFull = 0, regionPixels = 0
    var regionSizes: [String: Int] = [:]
    var desktopUpdates = 0
    var unchanged = 0
    var desktopPrepare = StageSampler(capacity: 512)
    var encQueue = StageSampler(capacity: 512)
    var encode = StageSampler(capacity: 512)
    var pipeline = StageSampler(capacity: 512)

    mutating func take() -> VideoEncoder.IntervalStats {
        let result = VideoEncoder.IntervalStats(
            encoded: encoded, dropped: dropped, superseded: superseded, keyframes: keyframes,
            regionAtlas: regionAtlas, regionInline: regionInline, regionMasked: regionMasked, regionMoves: regionMoves,
            regionFull: regionFull, regionPixels: regionPixels, regionSizes: regionSizes,
            desktopUpdates: desktopUpdates, unchanged: unchanged,
            desktopPrepare: desktopPrepare.take(),
            encQueue: encQueue.take(), encode: encode.take(), pipeline: pipeline.take()
        )
        encoded = 0
        dropped = 0
        superseded = 0
        keyframes = 0
        regionAtlas = 0
        regionInline = 0
        regionMasked = 0
        regionMoves = 0
        regionFull = 0
        regionPixels = 0
        regionSizes.removeAll(keepingCapacity: true)
        desktopUpdates = 0
        unchanged = 0
        return result
    }
}
