import AVFoundation
import CoreGraphics
import QuartzCore
import ZenithMediaFFI

public struct SubtitleService: Sendable, Hashable {
    public enum Kind: Sendable, Hashable {
        case dvb(composition: UInt16, ancillary: UInt16)
        case teletext(magazine: UInt8, page: UInt8)
    }
    public let kind: Kind
    public let language: String
    public let hardOfHearing: Bool

    public static func services(in descriptors: Data) -> [SubtitleService] {
        guard !descriptors.isEmpty else { return [] }
        var out = [zm_subtitle_service](repeating: zm_subtitle_service(), count: 16)
        let n = descriptors.withUnsafeBytes { raw in
            zm_subtitle_services(raw.bindMemory(to: UInt8.self).baseAddress, raw.count, &out, out.count)
        }
        return out.prefix(n).compactMap { s in
            let lang = withUnsafeBytes(of: s.language) { String(decoding: $0.prefix(while: { $0 != 0 }), as: UTF8.self) }
            switch s.kind {
            case 1: return SubtitleService(kind: .dvb(composition: s.page_a, ancillary: s.page_b), language: lang, hardOfHearing: s.hard_of_hearing)
            case 2: return SubtitleService(kind: .teletext(magazine: UInt8(s.page_a), page: UInt8(s.page_b)), language: lang, hardOfHearing: s.hard_of_hearing)
            default: return nil
            }
        }
    }

    var ffi: (kind: UInt32, a: UInt16, b: UInt16) {
        switch kind {
        case .dvb(let c, let a): (1, c, a)
        case .teletext(let m, let p): (2, UInt16(m), UInt16(p))
        }
    }
}

/// A subtitle service the viewer can choose.
public struct SubtitleOption: Sendable, Equatable, Identifiable {
    public let trackID: UInt32
    public let service: SubtitleService
    public var id: String { "\(trackID):\(service.ffi.kind):\(service.ffi.a):\(service.ffi.b)" }
    public var language: String { service.language }
    public var hardOfHearing: Bool { service.hardOfHearing }

    /// e.g. "Français", "Français · hard of hearing", "Deutsch · teletext".
    public var label: String {
        let lang = language.isEmpty ? "Unknown language"
            : (Locale.current.localizedString(forLanguageCode: language) ?? language).capitalized
        var parts = [lang]
        if case .teletext = service.kind { parts.append("teletext") }
        if hardOfHearing { parts.append("hard of hearing") }
        return parts.joined(separator: " · ")
    }
}

public struct SubtitleCue: @unchecked Sendable {
    public enum Piece {
        case bitmap(CGImage, CGRect)
        case text(row: Int, col: Int, doubleHeight: Bool, foreground: Int, background: Int, String)
    }
    /// 90 kHz, the video's time base.
    public let pts: Int64
    /// nil: shown until the next cue.
    public let timeout: Double?
    public let display: CGSize
    /// Empty: clear.
    public let pieces: [Piece]

    public var time: CMTime { CMTime(value: pts, timescale: 90_000) }
}

extension SubtitleCue.Piece {
    static func from(_ p: zm_subtitle_piece) -> SubtitleCue.Piece? {
        switch p.kind {
        case 1:
            guard let px = p.rgba, p.width > 0, p.height > 0,
                  p.rgba_len >= Int(p.width) * Int(p.height) * 4 else { return nil }
            let data = Data(bytes: px, count: Int(p.width) * Int(p.height) * 4) as CFData
            guard let provider = CGDataProvider(data: data),
                  let image = CGImage(width: Int(p.width), height: Int(p.height), bitsPerComponent: 8, bitsPerPixel: 32,
                                      bytesPerRow: Int(p.width) * 4, space: CGColorSpaceCreateDeviceRGB(),
                                      bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
                                      provider: provider, decode: nil, shouldInterpolate: true, intent: .defaultIntent)
            else { return nil }
            return .bitmap(image, CGRect(x: Int(p.x), y: Int(p.y), width: Int(p.width), height: Int(p.height)))
        case 2:
            let text = p.text.map { String(cString: $0) } ?? ""
            guard !text.trimmingCharacters(in: .whitespaces).isEmpty else { return nil }
            return .text(row: Int(p.row), col: Int(p.col), doubleHeight: p.double_height,
                         foreground: Int(p.foreground), background: Int(p.background), text)
        default:
            return nil
        }
    }
}

/// Shows subtitle cues on the renderer's clock. `layer` goes above the video
/// and is sized by the host to the picture's rect.
public final class SubtitleOverlay: @unchecked Sendable {
    public let layer = CALayer()
    private let lock = NSLock()
    private var cues: [SubtitleCue] = []
    private var shown: Int64?
    /// The PTS (90 kHz) of the cue on screen, nil when nothing is shown. Main queue.
    public var shownPTS: Int64? { shown }
    private var timer: DispatchSourceTimer?

    public init() {
        layer.masksToBounds = true
        #if os(macOS)
        layer.isGeometryFlipped = true
        #endif
    }

    /// Polls the clock: a periodic time observer fired once and then never
    /// again on live RAI 1, whose PTS sit just below the 33-bit wrap and so
    /// start the clock far below zero.
    func attach(to synchronizer: AVSampleBufferRenderSynchronizer) {
        let t = DispatchSource.makeTimerSource(queue: .main)
        t.schedule(deadline: .now(), repeating: .milliseconds(40))
        t.setEventHandler { [weak self, weak synchronizer] in
            guard let synchronizer, synchronizer.rate != 0 else { return }
            self?.tick(synchronizer.currentTime())
        }
        t.resume()
        timer = t
    }

    func add(_ cue: SubtitleCue) {
        lock.lock(); defer { lock.unlock() }
        cues.append(cue)
        cues.sort { $0.pts < $1.pts }
        if cues.count > 32 { cues.removeFirst(cues.count - 32) }
    }

    public func clear() {
        lock.lock(); cues = []; lock.unlock()
        DispatchQueue.main.async { [self] in
            shown = nil
            layer.sublayers = nil
        }
    }

    static func current(_ cues: [SubtitleCue], at t: CMTime) -> (index: Int, visible: Bool)? {
        guard let i = cues.lastIndex(where: { CMTimeCompare($0.time, t) <= 0 }) else { return nil }
        let c = cues[i]
        if c.pieces.isEmpty { return (i, false) }
        if let timeout = c.timeout, CMTimeGetSeconds(t) - CMTimeGetSeconds(c.time) > timeout { return (i, false) }
        return (i, true)
    }

    private func tick(_ t: CMTime) {
        lock.lock()
        let found = Self.current(cues, at: t)
        let cue = found.map { cues[$0.index] }
        if let i = found?.index, i > 0 { cues.removeFirst(i) }
        lock.unlock()
        guard let cue, found?.visible == true else {
            if shown != nil { shown = nil; layer.sublayers = nil }
            return
        }
        if shown == cue.pts, layer.sublayers?.isEmpty == false { return }
        shown = cue.pts
        render(cue)
    }

    public func layout() {
        lock.lock(); let pts = shown; let cue = cues.first { $0.pts == pts }; lock.unlock()
        if let cue { render(cue) }
    }

    private func render(_ cue: SubtitleCue) {
        CATransaction.begin(); CATransaction.setDisableActions(true)
        defer { CATransaction.commit() }
        let b = layer.bounds
        guard b.width > 0, b.height > 0, cue.display.width > 0, cue.display.height > 0 else { layer.sublayers = nil; return }
        let sx = b.width / cue.display.width, sy = b.height / cue.display.height
        var subs: [CALayer] = []
        for p in cue.pieces {
            switch p {
            case .bitmap(let image, let r):
                let l = CALayer()
                l.contents = image
                l.contentsGravity = .resize
                l.frame = CGRect(x: r.minX * sx, y: r.minY * sy, width: r.width * sx, height: r.height * sy)
                subs.append(l)
            case .text(let row, let col, let dh, let fg, let bg, let s):
                let cellW = b.width * 0.8 / 40, cellH = b.height * 0.9 / 25
                let l = CATextLayer()
                l.string = s
                l.fontSize = min(cellH * 0.85, cellW / 0.61)
                l.font = CGFont("Menlo-Regular" as CFString)
                l.foregroundColor = Self.teletext(fg)
                l.backgroundColor = Self.teletext(bg)
                l.contentsScale = 2
                l.anchorPoint = .zero
                l.bounds = CGRect(x: 0, y: 0, width: CGFloat(s.count) * cellW, height: cellH)
                l.position = CGPoint(x: b.width * 0.1 + CGFloat(col) * cellW, y: b.height * 0.05 + CGFloat(row) * cellH)
                if dh { l.transform = CATransform3DMakeScale(1, 2, 1) }
                subs.append(l)
            }
        }
        layer.sublayers = subs
    }

    static func teletext(_ i: Int) -> CGColor {
        let c: (CGFloat, CGFloat, CGFloat) = switch i {
        case 0: (0, 0, 0)
        case 1: (1, 0, 0)
        case 2: (0, 1, 0)
        case 3: (1, 1, 0)
        case 4: (0, 0, 1)
        case 5: (1, 0, 1)
        case 6: (0, 1, 1)
        default: (1, 1, 1)
        }
        return CGColor(red: c.0, green: c.1, blue: c.2, alpha: 1)
    }
}
