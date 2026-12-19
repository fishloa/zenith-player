import CoreMedia
import UIKit
import ZenithMedia

/// Live subtitle check: per channel, turn on its first non hard-of-hearing
/// subtitle service and watch the overlay against the renderer's clock.
/// Snapshots of the overlay go to Library/Caches/subs.
@MainActor
enum SubtitleCheck {
    static func run(seconds: Int, log: (String) -> Void) async {
        let argv = ProcessInfo.processInfo.arguments
        guard let p = argv.firstIndex(of: "-playlist"), argv.indices.contains(p + 1),
              let list = URL(string: argv[p + 1]),
              let (data, _) = try? await URLSession.shared.data(from: list) else { log("SUBS no playlist"); log("SUBS DONE"); return }
        let only = argv.firstIndex(of: "-channels").flatMap { argv.indices.contains($0 + 1) ? Set(argv[$0 + 1].split(separator: ",").map(String.init)) : nil }
        let urls = String(decoding: data, as: UTF8.self).split(whereSeparator: \.isNewline).map(String.init)
            .filter { $0.lowercased().hasPrefix("http") }.compactMap(URL.init(string:))
            .filter { only?.contains($0.lastPathComponent) ?? true }
        let dir = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0].appendingPathComponent("subs")
        try? FileManager.default.removeItem(at: dir)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let renderer = PlayerHarness.renderer
        for url in urls {
            let id = url.lastPathComponent
            let c = PlayerController(renderer: renderer)
            c.play(url: url)
            let t0 = Date()
            while c.subtitleTracks.isEmpty, Date().timeIntervalSince(t0) < 10 { try? await Task.sleep(for: .milliseconds(100)) }
            let offered = c.subtitleTracks.map(\.label).joined(separator: "|")
            guard let pick = c.subtitleTracks.first(where: { !$0.hardOfHearing }) ?? c.subtitleTracks.first else {
                log("SUBS NONE \(id) offered=0"); c.stop(); continue
            }
            c.selectSubtitles(pick)
            var shows = 0, maxLag = 0.0, lastPTS: Int64?, snaps = 0, visibleTicks = 0
            while Date().timeIntervalSince(t0) < Double(seconds) {
                try? await Task.sleep(for: .milliseconds(50))
                guard let pts = renderer.subtitles.shownPTS else { lastPTS = nil; continue }
                visibleTicks += 1
                if pts != lastPTS {
                    lastPTS = pts; shows += 1
                    let lag = CMTimeGetSeconds(renderer.currentTime) - Double(pts) / 90_000
                    maxLag = max(maxLag, lag)
                    if snaps < 4, let png = snapshot(renderer.subtitles.layer) {
                        snaps += 1
                        try? png.write(to: dir.appendingPathComponent("\(id)-\(snaps).png"))
                    }
                    log(String(format: "SUBS SHOW %@ n=%d lag=%.3fs pieces=%d", id, shows, lag, renderer.subtitles.layer.sublayers?.count ?? 0))
                }
            }
            let s = c.stats
            c.stop()
            let pass = shows > 0 && maxLag <= 0.25
            log(String(format: "SUBS %@ %@ service=%@ offered=%@ shows=%d visible=%.1fs max_lag=%.3fs snapshots=%d first_frame=%.2fs",
                       pass ? "PASS" : (shows == 0 ? "NOCUES" : "FAIL"), id, pick.label, offered, shows,
                       Double(visibleTicks) * 0.05, maxLag, snaps, s.firstFrameAfter ?? -1))
        }
        log("SUBS DONE")
    }

    static func snapshot(_ layer: CALayer) -> Data? {
        let b = layer.bounds
        guard b.width > 0, b.height > 0 else { return nil }
        let img = UIGraphicsImageRenderer(bounds: b).image { ctx in
            UIColor.darkGray.setFill(); ctx.fill(b)
            layer.render(in: ctx.cgContext)
        }
        return img.pngData()
    }
}
