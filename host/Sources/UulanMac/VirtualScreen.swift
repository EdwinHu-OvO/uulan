import CoreGraphics
import CVirtualDisplay
import Foundation
import UulanAppleCore

/// A display of the host's own making for a Mac that has none: its monitor went into deep
/// standby and dropped off the bus (waking can't bring it back), or it's unplugged. macOS then
/// shows a 1920x1080 60 Hz placeholder, which sessions would otherwise stream. This one takes
/// the viewer's screen size and scale (Hello's screen trailer) and goes away 15 s after the last
/// session using it ends (a reconnect in between keeps it, and the windows on it).
final class VirtualScreen {
    struct Spec: Equatable, CustomStringConvertible {
        var pixelWidth: Int
        var pixelHeight: Int
        var hiDPI: Bool
        var hz: Int

        var logicalWidth: Int { hiDPI ? pixelWidth / 2 : pixelWidth }
        var logicalHeight: Int { hiDPI ? pixelHeight / 2 : pixelHeight }
        /// macOS remembers a display's resolution and arrangement by vendor and serial: one per
        /// spec (distinguishing 60 / 120 / 144 / 240 Hz), so another spec's never comes back.
        var serial: UInt32 {
            let hzBits: UInt32 = hz > 144 ? 3 : (hz > 120 ? 2 : (hz > 60 ? 1 : 0))
            return (hiDPI ? 1 << 31 : 0) | (hzBits << 29) | (UInt32(pixelWidth & 0x7FFF) << 14) | UInt32(pixelHeight & 0x3FFF)
        }

        var description: String {
            "\(pixelWidth)x\(pixelHeight)" + (hiDPI ? " (HiDPI, looks like \(logicalWidth)x\(logicalHeight))" : "") + " \(hz)Hz"
        }
    }

    /// EDID vendor of ours: not a valid PNP ID, so no real monitor has it.
    static let vendor: UInt32 = 0x7575
    // macOS's placeholder for no display: vendor 'unkn', model 'virt'.
    private static let placeholderVendor: UInt32 = 0x756E_6B6E
    private static let placeholderModel: UInt32 = 0x7669_7274

    private static let lock = NSLock()
    private static var current: VirtualScreen?
    private static var users = 0
    private static var removal: DispatchWorkItem?
    private static let queue = DispatchQueue(label: "uulan.virtual-screen")

    private let handle: UnsafeMutableRawPointer
    let id: CGDirectDisplayID
    let requestedSpec: Spec
    let spec: Spec

    /// UULAN_VIRTUAL_DISPLAY=always: sessions stream the virtual display even with real ones
    /// around (it extends the desktop). For testing it, and the multi-display work it's meant for.
    static let forced = ProcessInfo.processInfo.environment["UULAN_VIRTUAL_DISPLAY"] == "always"

    /// The displays the Mac really has: active, neither macOS's placeholder nor ours.
    static func realDisplays() -> [CGDirectDisplayID] {
        lock.lock()
        let ours = current?.id
        lock.unlock()
        return activeDisplays().filter { $0 != ours && !isPlaceholder($0) && CGDisplayVendorNumber($0) != vendor }
    }

    static func isPlaceholder(_ id: CGDirectDisplayID) -> Bool {
        CGDisplayVendorNumber(id) == placeholderVendor && CGDisplayModelNumber(id) == placeholderModel
    }

    private static func activeDisplays() -> [CGDirectDisplayID] {
        var n: UInt32 = 0
        CGGetActiveDisplayList(0, nil, &n)
        var ids = [CGDirectDisplayID](repeating: 0, count: Int(n))
        CGGetActiveDisplayList(n, &ids, &n)
        return Array(ids.prefix(Int(n)))
    }

    /// The display for a viewer showing the session on `screen` (pixels, scale in percent);
    /// without one (older viewers), the requested stream size, else 1920x1080. When the viewer
    /// explicitly asked for a smaller fixed stream size (`reqW`/`reqH`), fit to it so the GPU
    /// doesn't render 4K only to downsample to 2K. Supports 60 / 120 / 144 / 240 Hz.
    static func spec(screen: (Int, Int, Int)?, reqW: Int, reqH: Int, fps: Int) -> Spec {
        var (w, h, scale) = screen ?? (reqW >= 640 && reqH >= 480 ? (reqW, reqH, 100) : (1920, 1080, 100))
        if reqW >= 640, reqH >= 480, (w > reqW || h > reqH) {
            let k = min(1, Double(reqW) / Double(w), Double(reqH) / Double(h))
            w = Int((Double(w) * k).rounded())
            h = Int((Double(h) * k).rounded())
            scale = max(100, Int((Double(scale) * k).rounded()))
        }
        // At most 8K; even sizes, so a HiDPI mode is exactly half.
        let fit = min(1, 7680 / Double(w), 4320 / Double(h))
        w = max(640, Int(Double(w) * fit)) & ~1
        h = max(480, Int(Double(h) * fit)) & ~1
        // 2x HiDPI for Retina / phone scales (>= 175%, so 2K@150% isn't forced down to 1280x720)
        // and past 3440x1800 (which macOS won't show at 1x on a virtual display), keeping logical
        // height usable on ultrawides like 3840x1080.
        let hiDPI = (scale >= 175 && w / 2 >= 960 && h / 2 >= 540)
            || ((w > 3440 || h > 1800) && h / 2 >= 600)
        let hz = fps > 144 ? 240 : (fps > 120 ? 144 : (fps > 60 ? 120 : 60))
        return Spec(pixelWidth: w, pixelHeight: h, hiDPI: hiDPI, hz: hz)
    }

    /// The virtual display for a session starting while the Mac has no display of its own: made,
    /// or the one still there from the last session (remade if it's idle and `spec` differs).
    /// Held until `release()`. Nil if it can't be made.
    static func acquire(_ spec: Spec) -> CGDirectDisplayID? {
        lock.lock()
        defer { lock.unlock() }
        removal?.cancel()
        removal = nil
        // (Gone if macOS dropped it.)
        if let cur = current, cur.requestedSpec == spec || users > 0, activeDisplays().contains(cur.id) {
            users += 1
            return cur.id
        }
        if let old = current {
            current = nil
            log("virtual display \(old.id) removed (remade as \(spec))")
        }
        guard let made = VirtualScreen(spec) else { return nil }
        current = made
        users += 1
        return made.id
    }

    /// A session that `acquire`d ended: the display goes 15 s after the last one.
    static func release() {
        lock.lock()
        defer { lock.unlock() }
        users = max(0, users - 1)
        guard users == 0, current != nil else { return }
        let work = DispatchWorkItem {
            lock.lock()
            defer { lock.unlock() }
            guard users == 0, let cur = current else { return }
            current = nil
            log("virtual display \(cur.id) removed (no session)")
        }
        removal = work
        queue.asyncAfter(deadline: .now() + 15, execute: work)
    }

    private init?(_ spec: Spec) {
        var displayId: CGDirectDisplayID = 0
        var actualHz: UInt32 = 0
        guard let handle = uulan_vd_create(
            "uulan 虚拟屏幕", UInt32(spec.pixelWidth), UInt32(spec.pixelHeight), spec.hiDPI, UInt32(spec.hz),
            Self.vendor, spec.serial, &displayId, &actualHz
        ) else {
            log("virtual display: could not be made (\(spec))")
            return nil
        }
        var effectiveSpec = spec
        if actualHz > 0 && Int(actualHz) != spec.hz {
            effectiveSpec.hz = Int(actualHz)
            log("virtual display \(displayId): requested \(spec.hz)Hz, fell back to \(actualHz)Hz")
        }
        self.handle = handle
        self.id = displayId
        self.requestedSpec = spec
        self.spec = effectiveSpec
        // It comes online asynchronously.
        let deadline = Date().addingTimeInterval(3)
        while !Self.activeDisplays().contains(id) && Date() < deadline {
            Thread.sleep(forTimeInterval: 0.05)
        }
        guard Self.activeDisplays().contains(id) else {
            log("virtual display \(id) did not come online within 3 s")
            return nil
        }
        let mode = Self.configure(id, effectiveSpec)
        log("virtual display \(id) made: \(effectiveSpec), mode \(mode)")
    }

    deinit {
        uulan_vd_destroy(handle)
    }

    /// Makes the display the main one if macOS's placeholder is still around (not when there are
    /// real displays: forced). Its mode needs nothing: it has only the one asked for. Returns what
    /// it shows, for the log (this process may never see the modes of a display it made after
    /// using CoreGraphics: then the spec is all there is).
    private static func configure(_ id: CGDirectDisplayID, _ spec: Spec) -> String {
        if CGDisplayIsMain(id) == 0 && activeDisplays().allSatisfy({ $0 == id || isPlaceholder($0) }) {
            var cfg: CGDisplayConfigRef?
            if CGBeginDisplayConfiguration(&cfg) == .success {
                // The main display is the one at the origin.
                CGConfigureDisplayOrigin(cfg, id, 0, 0)
                for other in activeDisplays() where other != id {
                    CGConfigureDisplayOrigin(cfg, other, Int32(spec.logicalWidth), 0)
                }
                CGCompleteDisplayConfiguration(cfg, .forSession)
            }
        }
        let main = CGDisplayIsMain(id) != 0 ? ", main" : ""
        guard let now = CGDisplayCopyDisplayMode(id) else { return "not listed in this process\(main)" }
        return "\(now.pixelWidth)x\(now.pixelHeight) as \(now.width)x\(now.height) \(Int(now.refreshRate))Hz\(main)"
    }

    /// The spec of the display this process made, if `id` is it (for when CoreGraphics doesn't
    /// list its mode here).
    static func spec(of id: CGDirectDisplayID) -> Spec? {
        lock.lock()
        defer { lock.unlock() }
        return current.flatMap { $0.id == id ? $0.spec : nil }
    }
}
