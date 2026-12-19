import CoreMedia
import XCTest
@testable import ZenithMedia

final class SubtitleTests: XCTestCase {
    private final class Collected: @unchecked Sendable {
        let lock = NSLock()
        var cues: [SubtitleCue] = []
        func add(_ e: [ClientEvent]) {
            lock.lock()
            for ev in e { if case .subtitle(let c) = ev { cues.append(c) } }
            lock.unlock()
        }
        var all: [SubtitleCue] { lock.lock(); defer { lock.unlock() }; return cues }
    }

    private func tf1Options() throws -> [SubtitleOption] {
        Fixtures.tracks(try Fixtures.events("streams/tf-1.raw.ts")).flatMap { t in
            SubtitleService.services(in: t.descriptors).map { SubtitleOption(trackID: t.trackID, service: $0) }
        }
    }

    func testTf1OffersFrenchDvbAndHardOfHearing() throws {
        let opts = try tf1Options()
        XCTAssertTrue(opts.contains { $0.language == "fra" && !$0.hardOfHearing })
        XCTAssertTrue(opts.contains { $0.language == "fra" && $0.hardOfHearing })
        XCTAssertTrue(opts.allSatisfy { if case .dvb = $0.service.kind { return true }; return false })
    }

    func testChosenDvbServiceDeliversBitmapCues() async throws {
        let bytes = try Fixtures.data("streams/tf-1.raw.ts")
        let pick = try XCTUnwrap(tf1Options().first { !$0.hardOfHearing })
        let chunks = stride(from: 0, to: bytes.count, by: 188 * 700).map { bytes.subdata(in: $0..<min($0 + 188 * 700, bytes.count)) }
        let s = try LoopbackHTTPServer { _ in TestResponse(status: 200, headers: ["Content-Type": "video/mp2t"], chunks: chunks) }
        defer { s.stop() }
        let c = Collected()
        let url = try await s.baseURL().appendingPathComponent("tf-1.ts")
        let src = try XCTUnwrap(ClientSource(url: url, onEvents: c.add))
        src.selectSubtitles(pick)
        src.start()
        for _ in 0..<500 where !c.all.contains(where: { !$0.pieces.isEmpty }) { try await Task.sleep(for: .milliseconds(20)) }
        src.close()
        let shown = try XCTUnwrap(c.all.first { !$0.pieces.isEmpty })
        XCTAssertGreaterThan(shown.display.width, 0)
        for p in shown.pieces {
            guard case .bitmap(let image, let rect) = p else { return XCTFail("DVB gives bitmaps") }
            XCTAssertEqual(image.width, Int(rect.width))
            XCTAssertLessThanOrEqual(rect.maxX, shown.display.width)
            XCTAssertLessThanOrEqual(rect.maxY, shown.display.height)
        }
    }

    private func cue(_ seconds: Double, timeout: Double? = nil, clear: Bool = false) -> SubtitleCue {
        let img = CGImage(width: 1, height: 1, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: 4,
                          space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
                          provider: CGDataProvider(data: Data(count: 4) as CFData)!, decode: nil, shouldInterpolate: false, intent: .defaultIntent)!
        return SubtitleCue(pts: Int64(seconds * 90_000), timeout: timeout, display: CGSize(width: 720, height: 576),
                           pieces: clear ? [] : [.bitmap(img, CGRect(x: 0, y: 0, width: 1, height: 1))])
    }

    private func at(_ s: Double) -> CMTime { CMTime(seconds: s, preferredTimescale: 90_000) }

    func testCueShowsFromItsPtsUntilTheNextClear() {
        let cues = [cue(10), cue(12, clear: true)]
        XCTAssertNil(SubtitleOverlay.current(cues, at: at(9.9)))
        XCTAssertEqual(SubtitleOverlay.current(cues, at: at(10))?.visible, true)
        XCTAssertEqual(SubtitleOverlay.current(cues, at: at(11.9))?.index, 0)
        XCTAssertEqual(SubtitleOverlay.current(cues, at: at(12))?.visible, false)
    }

    func testPageTimeoutHidesTheCue() {
        let cues = [cue(10, timeout: 3)]
        XCTAssertEqual(SubtitleOverlay.current(cues, at: at(12.9))?.visible, true)
        XCTAssertEqual(SubtitleOverlay.current(cues, at: at(13.1))?.visible, false)
    }
}
