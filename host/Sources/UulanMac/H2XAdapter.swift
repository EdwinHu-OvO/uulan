import CoreMedia
import CoreVideo
import Foundation
import H2X
import UulanAppleCore

/// Policy deciding when the Mac host advertises and activates the standalone `H2X`
/// encoder module. Supports `UULAN_H2X=0|1|auto|haar|mode1|interleaved`.
enum H2XPolicy {
    enum Override {
        case auto
        case disabled
        case force(H2XLayout?)
    }

    static var envOverride: Override {
        guard let raw = getenv("UULAN_H2X") else { return .auto }
        switch String(cString: raw).trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "", "auto":
            return .auto
        case "0", "off", "false", "no":
            return .disabled
        case "1", "on", "true", "yes":
            return .force(nil)
        case "haar":
            return .force(.haar)
        case "mode1", "interleaved":
            return .force(.interleaved)
        default:
            return .auto
        }
    }

    /// True if this Mac should advertise `CAP_H2X` in HelloAck.caps.
    static var hostSupported: Bool {
        if case .disabled = envOverride { return false }
        return H2XCapabilities.isHardwareEncodeSupported()
    }

    /// Resolves the negotiated `STREAM_CAP_H2X_*` bitmask into a layout.
    static func resolveLayout(negotiated: UInt32) -> H2XLayout? {
        guard hostSupported else { return nil }
        if (negotiated & P.streamCapH2XHaar) != 0 { return .haar }
        if (negotiated & P.streamCapH2XInterleaved) != 0 { return .interleaved }
        return nil
    }

    /// Whether to activate H2X for this `(width, height, fps)` stream.
    ///
    /// In `auto` mode, activates for large resolutions where Apple Silicon's 4:2:0 Media Engine
    /// approaches or hits its single-core ceiling (4K / 1944p / 1800p at any fps, or >2560x1600
    /// at >=90 fps), while keeping <=2560x1600 on native 4:2:0.
    static func shouldActivate(width: Int, height: Int, fps: Int, layout: H2XLayout?) -> Bool {
        guard layout != nil, H2XCapabilities.isValidDimensions(width: width, height: height) else {
            return false
        }
        switch envOverride {
        case .disabled:
            return false
        case .force:
            return true
        case .auto:
            let area = width * height
            return area >= 3200 * 1800 || (area > 2560 * 1600 && fps >= 90)
        }
    }
}

/// Thin `FrameEncoder` adapter bridging the standalone `H2XEncoder` module into
/// `HostSessionAdapter`. Capture remains standard 0%-GPU `420v` NV12 (`chroma444 == false`).
final class H2XFrameEncoder: FrameEncoder {
    let width: Int
    let height: Int
    let chroma444 = false
    let layout: H2XLayout

    private let encoder: H2XEncoder

    var nextId: UInt32 { encoder.nextFrameId }

    var sendBacklogUs: (() -> UInt64)? {
        get { encoder.sendBacklogUs }
        set { encoder.sendBacklogUs = newValue }
    }

    init(width: Int, height: Int, fps: Int, bitrateKbps: Int, layout: H2XLayout,
         firstFrameId: UInt32 = 1, output: @escaping VideoEncoder.Output) throws {
        self.width = width
        self.height = height
        self.layout = layout
        let cfg = H2XConfig(
            width: width,
            height: height,
            fps: fps,
            bitrateKbps: bitrateKbps,
            layout: layout
        )
        self.encoder = try H2XEncoder(config: cfg, firstFrameId: firstFrameId) { frame in
            output(frame.annexB, frame.isKeyFrame, frame.captureUs, frame.encodeDoneUs, frame.frameId)
        }
        log("encoder: HEVC H2X (\(layout)) \(width)x\(height)->\(cfg.encodedWidth)x\(cfg.encodedHeight)@\(fps) \(bitrateKbps)kbps hw=yes (0% GPU NEON)")
    }

    func submit(_ pixelBuffer: CVPixelBuffer, pts: CMTime, captureUs: UInt64) {
        encoder.submit(pixelBuffer, pts: pts, captureUs: captureUs)
    }

    func updateRate(fps: Int?, bitrateKbps: Int?) {
        encoder.updateRate(fps: fps, bitrateKbps: bitrateKbps)
    }

    func requestKeyframe() {
        encoder.requestKeyframe()
    }

    func takeIntervalStats() -> VideoEncoder.IntervalStats {
        let s = encoder.takeIntervalStats()
        func map(_ st: H2XStageSummary) -> StageSummary {
            StageSummary(count: Int(st.count), sumUs: st.sumUs, avgUs: st.avgUs, p95Us: st.p95Us, maxUs: st.maxUs)
        }
        return VideoEncoder.IntervalStats(
            encoded: s.encoded,
            dropped: s.dropped,
            superseded: s.superseded,
            keyframes: s.keyframes,
            encQueue: map(s.encQueue),
            encode: map(s.encode),
            pipeline: map(s.pipeline)
        )
    }

    func invalidate() {
        encoder.invalidate()
    }
}
