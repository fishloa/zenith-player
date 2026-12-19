use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};

pub static RECORD_BUFFER_INPUTS: AtomicBool = AtomicBool::new(false);

use broadcast_client::{Config, ConnId, Error as BcError, Event as BcEvent, Session, SourceKind};
use broadcast_common::clock33::Clock27;
use broadcast_core::ids::TrackId;
use broadcast_core::stage::Instant as Timestamp;
use broadcast_core::Profile;
use std::time::Duration;
use transmux::TrackSpec;

use crate::demux::{Converter, Event as DemuxEvent};

#[derive(Debug, Clone, PartialEq)]
pub enum Buffer {
    Start { at_27mhz: u64 },
    Pause { hold_at_27mhz: u64, starving_track: Option<u32>, reason: u32 },
    Resume { at_27mhz: u64 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    Media(crate::demux::Event),
    Status(broadcast_client::Status),
    AuthRequired {
        scheme: String,
        realm: Option<String>,
        origin: String,
        resource_metadata: Option<String>,
    },
    AuthRejected(http::StatusCode),
    Forbidden(http::StatusCode),
    ServerRefused {
        status: http::StatusCode,
        retry_after: Option<Duration>,
        reason: Option<String>,
    },
    Error {
        name: String,
        fatal: bool,
    },
    Starved {
        with_data: bool,
    },
    Finite {
        expected_bytes: u64,
    },
    Buffer(Buffer),
    Variants {
        chosen: usize,
        lines: Vec<String>,
    },
    Subtitle(crate::subtitles::Cue),
}

pub fn pause_reason_code(r: &broadcast_client::PauseReason) -> u32 {
    match r {
        broadcast_client::PauseReason::NoData => 1,
        broadcast_client::PauseReason::DataArriving => 2,
        broadcast_client::PauseReason::Discontinuity => 3,
        broadcast_client::PauseReason::Reprime => 4,
        _ => 0,
    }
}

pub(crate) fn micros_u64(d: Duration) -> u64 {
    d.as_micros().try_into().unwrap_or(u64::MAX)
}

fn client_config(start_us: u64) -> Config {
    let mut config = Config::for_profile(Profile::Device, SourceKind::Auto);
    if start_us > 0 {
        let p = &mut config.buffer.policy;
        p.initial = Duration::from_micros(start_us).clamp(p.min, p.max);
    }
    config.segment_inactivity_timeout = Duration::from_micros(4_000_000);
    config.record_buffer_inputs = RECORD_BUFFER_INPUTS.load(Ordering::Relaxed);
    config
}

pub struct Client {
    session: Session,
    conv: Converter,
    known: BTreeMap<u32, TrackSpec>,
    pending: VecDeque<ClientEvent>,
    now_us: u64,
    inputs: Vec<buffering_runtime::input_log::Input>,
    subtitles: Option<crate::subtitles::Decoder>,
    media_pts: Option<i64>,
}

impl Client {
    pub fn open(url: &str, now_us: u64) -> Result<Client, BcError> {
        Self::open_with(url, now_us, 0, 0, 0)
    }

    pub fn open_with_memory(url: &str, now_us: u64, peak_us: u64, age_us: u64) -> Result<Client, BcError> {
        Self::open_with(url, now_us, 0, peak_us, age_us)
    }

    /// `start_us`: cold-start buffer target (0 = crate default); `peak_us`/`age_us`:
    /// stall memory of the previous session on this path (both 0 = none).
    pub fn open_with(url: &str, now_us: u64, start_us: u64, peak_us: u64, age_us: u64) -> Result<Client, BcError> {
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")
            || lower.starts_with("rtsp://") || lower.starts_with("rtsps://"))
        {
            return Err(BcError::InvalidUrl(format!("unsupported scheme: {url}")));
        }
        let parsed = url::Url::parse(url).map_err(|e| BcError::InvalidUrl(e.to_string()))?;
        let config = client_config(start_us);
        let seed = (peak_us > 0).then(|| {
            buffering_runtime::StallMemorySnapshot::new(
                Duration::from_micros(peak_us),
                Duration::from_micros(age_us),
            )
        });
        let session = Session::open_with_memory(parsed, config, Timestamp::from_micros(now_us), seed)?;
        Ok(Client {
            session,
            conv: Converter::new(),
            known: BTreeMap::new(),
            pending: VecDeque::new(),
            now_us,
            inputs: Vec::new(),
            subtitles: None,
            media_pts: None,
        })
    }

    pub fn poll_action(&mut self, now_us: u64) -> Option<broadcast_client::Action> {
        self.now_us = now_us;
        self.session.poll(Timestamp::from_micros(now_us))
    }

    pub fn poll_event(&mut self) -> Option<ClientEvent> {
        while let Some(ev) = self.session.next_event() {
            self.convert_event(ev);
        }
        self.inputs.extend(self.session.drain_buffer_inputs());
        self.pending.pop_front()
    }

    pub fn on_response(&mut self, conn: u32, status: u16, headers: &[(String, String)], now_us: u64) {
        self.now_us = now_us;
        let status = http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::BAD_REQUEST);
        let mut map = http::HeaderMap::new();
        for (k, v) in headers {
            if let (Ok(name), Ok(value)) = (http::HeaderName::try_from(k.as_str()), http::HeaderValue::try_from(v.as_str()))
            {
                map.append(name, value);
            }
        }
        self.session.on_response(ConnId::new(conn), status, &map, Timestamp::from_micros(now_us));
    }

    pub fn on_data(&mut self, conn: u32, bytes: &[u8], now_us: u64) {
        self.now_us = now_us;
        self.session.on_data(ConnId::new(conn), bytes, Timestamp::from_micros(now_us));
    }

    pub fn on_closed(&mut self, conn: u32, error: Option<String>, now_us: u64) {
        self.now_us = now_us;
        let error = error.map(|e| broadcast_client::TransportError::from(e.as_str()));
        self.session.on_closed(ConnId::new(conn), error, Timestamp::from_micros(now_us));
    }

    pub fn on_connected(&mut self, conn: u32) {
        self.session.on_connected(ConnId::new(conn));
    }

    pub fn write_input_log(&mut self, path: &str) -> bool {
        self.inputs.extend(self.session.drain_buffer_inputs());
        let log = buffering_runtime::input_log::InputLog::new(
            self.session.buffer_input_log_config(),
            self.session.buffer_input_log_seed(),
            self.inputs.clone(),
        );
        let mut text = String::new();
        log.write(&mut text).is_ok() && std::fs::write(path, text).is_ok()
    }

    pub fn set_credentials(&mut self, c: broadcast_auth::Credentials) -> bool {
        self.session.set_credentials(c, Timestamp::from_micros(self.now_us)).is_ok()
    }

    pub fn stall_memory(&self) -> (u64, u64) {
        let s = self.session.stall_memory();
        (micros_u64(s.peak), micros_u64(s.age))
    }

    pub fn buffer_stats(&self) -> broadcast_client::BufferStats {
        self.session.buffer_stats()
    }

    pub fn on_playback_position(&mut self, now_us: u64, pos: Option<u64>) {
        self.now_us = now_us;
        let pos = pos.map(Clock27::from_27mhz_wrapping);
        self.session.on_playback_position(pos, Timestamp::from_micros(now_us));
    }

    pub fn set_rendered_tracks(&mut self, now_us: u64, ids: &[u32]) {
        self.now_us = now_us;
        let tracks: Vec<TrackId> = ids.iter().copied().map(TrackId::new).collect();
        self.session.set_rendered_tracks(&tracks, Timestamp::from_micros(now_us));
    }

    pub fn hint(&mut self, code: u32) {
        let h = match code {
            1 => buffering_runtime::Hint::InputDegraded,
            2 => buffering_runtime::Hint::InputRecovered,
            3 => buffering_runtime::Hint::SyncLoss,
            4 => buffering_runtime::Hint::PcrDiscontinuity,
            _ => return,
        };
        self.session.hint(h, Timestamp::from_micros(self.now_us));
    }

    pub fn select_variant(&mut self, index: usize) -> bool {
        self.session.select_variant(index, Timestamp::from_micros(self.now_us)).is_ok()
    }

    pub fn reconnect(&mut self, now_us: u64) {
        self.now_us = now_us;
        self.session.reconnect(Timestamp::from_micros(now_us));
    }

    pub fn rejoin(&mut self, track_id: u32) {
        self.session.rejoin(Timestamp::from_micros(self.now_us));
        self.conv.rejoin(track_id);
    }

    pub fn select_subtitles(&mut self, choice: Option<(u32, crate::subtitles::Service)>) {
        self.subtitles = choice.map(|(track, service)| crate::subtitles::Decoder::new(track, &service));
    }

    pub fn close(&mut self) {
        self.session.close(Timestamp::from_micros(self.now_us));
        self.pending.clear();
    }

    fn convert_event(&mut self, ev: BcEvent) {
        match ev {
            BcEvent::Tracks(set) => {
                let new_ids: std::collections::BTreeSet<u32> =
                    set.iter().map(|s| s.track_id.value()).collect();
                let mut removed: Vec<u32> =
                    self.known.keys().copied().filter(|id| !new_ids.contains(id)).collect();
                removed.sort();
                for id in removed {
                    self.conv.removed(id);
                    self.pending
                        .push_back(ClientEvent::Media(DemuxEvent::TrackRemoved(id)));
                    self.known.remove(&id);
                }
                let mut sorted: Vec<TrackSpec> = set.into_iter().collect();
                sorted.sort_by_key(|s| s.track_id.value());
                for spec in sorted {
                    let id = spec.track_id.value();
                    let is_new = !self.known.contains_key(&id);
                    let changed = match self.known.get(&id) {
                        Some(prev) => format!("{prev:?}") != format!("{spec:?}"),
                        None => false,
                    };
                    if is_new {
                        if let Some(ti) = self.conv.track(&spec) {
                            self.pending
                                .push_back(ClientEvent::Media(DemuxEvent::TrackAdded(ti)));
                        }
                    } else if changed {
                        if let Some(ti) = self.conv.track(&spec) {
                            self.pending
                                .push_back(ClientEvent::Media(DemuxEvent::TrackUpdated(ti)));
                        }
                    }
                    self.known.insert(id, spec);
                }
            }
            BcEvent::Sample { track, sample, join } => {
                if let Some(d) = self.subtitles.as_mut().filter(|d| d.track_id == track.value()) {
                    if let Some(pts) = sample.timing.and_then(|t| t.pts()) {
                        let mut cues = Vec::new();
                        d.push(pts as u64, &sample.data, &mut cues);
                        let media = self.media_pts;
                        self.pending.extend(cues.into_iter().map(|mut c| {
                            if let Some(m) = media {
                                c.set_pts(on_media_clock(c.pts(), m));
                            }
                            ClientEvent::Subtitle(c)
                        }));
                    }
                    return;
                }
                if let Some(so) = self.conv.sample(track.value(), &sample, join) {
                    if self.known.get(&track.value()).is_some_and(|t| t.timescale.get() == 90_000) {
                        self.media_pts = Some(so.pts);
                    }
                    self.pending
                        .push_back(ClientEvent::Media(DemuxEvent::Sample(so)));
                }
            }
            BcEvent::DisplayChanged { track, pts, display } => {
                let e = self.conv.display_changed(track.value(), pts, display.geometry.as_ref());
                self.pending.push_back(ClientEvent::Media(e));
            }
            BcEvent::Discontinuity => {
                self.pending
                    .push_back(ClientEvent::Media(DemuxEvent::Discontinuity(None)));
            }
            BcEvent::Finite { expected_bytes } => {
                self.pending
                    .push_back(ClientEvent::Finite { expected_bytes });
            }
            BcEvent::Status(s) => {
                self.pending.push_back(ClientEvent::Status(s));
            }
            BcEvent::Starved(k) => {
                let with_data = matches!(k, broadcast_client::StarveKind::Data);
                self.pending
                    .push_back(ClientEvent::Starved { with_data });
            }
            BcEvent::AuthRequired {
                scheme,
                realm,
                origin,
                resource_metadata,
            } => {
                self.pending.push_back(ClientEvent::AuthRequired {
                    scheme: scheme.name().to_lowercase(),
                    realm,
                    origin: origin.to_string(),
                    resource_metadata: resource_metadata.map(|u| u.to_string()),
                });
            }
            BcEvent::AuthRejected { status } => {
                self.pending
                    .push_back(ClientEvent::AuthRejected(status));
            }
            BcEvent::Forbidden { status } => {
                self.pending.push_back(ClientEvent::Forbidden(status));
            }
            BcEvent::Buffer(be) => {
                let b = match be {
                    broadcast_client::BufferEvent::Start { at_27mhz } => {
                        Buffer::Start { at_27mhz }
                    }
                    broadcast_client::BufferEvent::Pause {
                        hold_at_27mhz,
                        starving_track,
                        reason,
                    } => Buffer::Pause {
                        hold_at_27mhz,
                        starving_track,
                        reason: pause_reason_code(&reason),
                    },
                    broadcast_client::BufferEvent::Resume { at_27mhz } => {
                        Buffer::Resume { at_27mhz }
                    }
                    _ => return,
                };
                self.pending.push_back(ClientEvent::Buffer(b));
            }
            BcEvent::Variants(ms) => {
                let lines: Vec<String> = ms
                    .variants
                    .iter()
                    .map(|v| {
                        let bw = if v.variant.bandwidth == 0 {
                            String::new()
                        } else {
                            v.variant.bandwidth.to_string()
                        };
                        let res = v
                            .variant
                            .resolution
                            .map(|(w, h)| format!("{}x{}", w, h))
                            .unwrap_or_default();
                        let codecs = v.variant.codecs.clone().unwrap_or_default();
                        format!("{}\t{}\t{}", bw, res, codecs)
                    })
                    .collect();
                self.pending.push_back(ClientEvent::Variants {
                    chosen: ms.chosen,
                    lines,
                });
            }
            BcEvent::Error { kind, fatal } => {
                self.pending.push_back(ClientEvent::Error {
                    name: kind.name().to_string(),
                    fatal,
                });
            }
            BcEvent::ServerRefused { status, retry_after, reason } => {
                self.pending.push_back(ClientEvent::ServerRefused {
                    status,
                    retry_after,
                    reason,
                });
            }
            _ => {}
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::demux::{Demux, Event};
    use broadcast_client::Action;

    fn fixture() -> Option<Vec<u8>> {
        let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/streams/tf-1.ts");
        match std::fs::read(p) { Ok(b) => Some(b), Err(_) => { eprintln!("skip: {p} missing"); None } }
    }

    fn first_request(c: &mut Client) -> (u32, String, Vec<(String, String)>) {
        loop {
            match c.poll_action(0).expect("an action") {
                Action::HttpRequest { conn, url, headers, .. } => {
                    let headers = headers
                        .iter()
                        .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or_default().to_string()))
                        .collect();
                    return (conn.get(), url.to_string(), headers);
                }
                _ => continue,
            }
        }
    }

    fn media(c: &mut Client) -> Vec<Event> {
        let mut out = vec![];
        while let Some(e) = c.poll_event() { if let ClientEvent::Media(m) = e { out.push(m) } }
        out
    }

    #[test]
    fn tracks_diff_matches_demux() {
        let Some(bytes) = fixture() else { return };
        let mut d = Demux::new();
        d.feed(&bytes);
        let mut old = vec![];
        while let Some(e) = d.poll() { old.push(e) }

        let mut c = Client::open("http://h/stream/ts/tf-1", 0).unwrap();
        let (conn, _, _) = first_request(&mut c);
        c.on_response(conn, 200, &[("Content-Type".into(), "video/mp2t".into())], 0);
        for chunk in bytes.chunks(64 * 1024) { c.on_data(conn, chunk, 1) }
        let new = media(&mut c);

        let added = |v: &[Event]| v.iter().filter_map(|e| if let Event::TrackAdded(t) = e { Some(t.track_id) } else { None }).collect::<Vec<_>>();
        assert_eq!(added(&old), added(&new));
        let samples = |v: &[Event], id: u32| v.iter().filter(|e| matches!(e, Event::Sample(s) if s.track_id == id)).count();
        for id in added(&old) {
            let (a, b) = (samples(&old, id), samples(&new, id));
            assert_eq!(a, b, "track {id}: demux {a} samples, session {b}");
        }
    }

    #[test]
    fn redirect_issues_the_next_request() {
        let mut c = Client::open("http://a.example/live.ts", 0).unwrap();
        let (conn, _, _) = first_request(&mut c);
        c.on_response(conn, 302, &[("Location".into(), "http://b.example/live.ts".into())], 0);
        let (_, url, _) = first_request(&mut c);
        assert_eq!(url, "http://b.example/live.ts");
    }

    #[test]
    fn buffer_start_arrives_on_a_paced_feed() {
        let Some(bytes) = fixture() else { return };
        let mut c = Client::open("http://h/stream/ts/tf-1", 0).unwrap();
        let (conn, _, _) = first_request(&mut c);
        c.on_response(conn, 200, &[("Content-Type".into(), "video/mp2t".into())], 0);
        let mut started = false;
        let mut now = 0u64;
        for chunk in bytes.chunks(188 * 70) {
            now += 40_000;
            c.on_data(conn, chunk, now);
            c.on_playback_position(now, None);
            while let Some(e) = c.poll_event() {
                if let ClientEvent::Buffer(Buffer::Start { .. }) = e { started = true }
            }
            while c.poll_action(now).is_some() {}
            if started { break }
        }
        assert!(started, "a Buffer Start for a live TS feed");
    }

    #[test]
    fn m3u8_urls_open_an_hls_session() {
        let mut c = Client::open("http://h/live/index.m3u8", 0).unwrap();
        let (_, url, _) = first_request(&mut c);
        assert!(url.ends_with(".m3u8"), "first request is the playlist, got {url}");
    }

    #[test]
    fn first_request_after_credentials_is_authorized() {
        let mut c = Client::open("http://a.example/live.ts", 0).unwrap();
        let (conn, _, _) = first_request(&mut c);
        c.on_response(conn, 401, &[("WWW-Authenticate".into(), "Basic realm=\"tv\"".into())], 0);
        while c.poll_event().is_some() {}
        c.set_credentials(broadcast_auth::Credentials::new("u", "p"));
        let (_, _, headers) = first_request(&mut c);
        assert!(headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v.starts_with("Basic ")));
    }

    #[test]
    fn set_credentials_rejects_crlf_injection() {
        let mut c = Client::open("http://example.invalid/x.ts", 0).unwrap();
        assert!(!c.set_credentials(broadcast_auth::Credentials::new("u", "p\r\nX: y")));
        assert!(c.set_credentials(broadcast_auth::Credentials::new("u", "p")));
    }

    #[test]
    fn open_accepts_rtsp() {
        assert!(Client::open("rtsp://h/x", 0).is_ok());
    }

    #[test]
    fn open_rejects_ftp() {
        assert!(Client::open("ftp://h/x", 0).is_err());
    }

    #[test]
    fn client_config_stalls_after_4s() {
        assert_eq!(client_config(0).segment_inactivity_timeout, Duration::from_micros(4_000_000));
    }

    #[test]
    fn client_config_keeps_start_buffer() {
        let c = client_config(3_000_000);
        let p = &c.buffer.policy;
        assert_eq!(p.initial, Duration::from_micros(3_000_000).clamp(p.min, p.max));
    }

    #[test]
    fn server_refused_carries_reason() {
        let mut c = Client::open("http://h/stream/ts/orf1", 0).unwrap();
        let (conn, _, _) = first_request(&mut c);
        c.on_response(conn, 503, &[
            ("Content-Type".into(), "text/plain; charset=utf-8".into()),
            ("Retry-After".into(), "30".into()),
            ("Content-Length".into(), "40".into()),
        ], 0);
        c.on_data(conn, b"descrambler busy: all 4 CAM slots in use", 0);
        c.on_closed(conn, None, 0);
        let mut refused = Vec::new();
        loop {
            while let Some(e) = c.poll_event() {
                if let ClientEvent::ServerRefused { .. } = e { refused.push(e); }
            }
            if !refused.is_empty() { break; }
            if c.poll_action(0).is_none() { break; }
        }
        assert_eq!(refused, vec![ClientEvent::ServerRefused {
            status: http::StatusCode::SERVICE_UNAVAILABLE,
            retry_after: Some(Duration::from_secs(30)),
            reason: Some("descrambler busy: all 4 CAM slots in use".to_string()),
        }]);
    }

    #[test]
    fn pause_reason_codes() {
        assert_eq!(pause_reason_code(&broadcast_client::PauseReason::NoData), 1);
        assert_eq!(pause_reason_code(&broadcast_client::PauseReason::DataArriving), 2);
        assert_eq!(pause_reason_code(&broadcast_client::PauseReason::Discontinuity), 3);
        assert_eq!(pause_reason_code(&broadcast_client::PauseReason::Reprime), 4);
    }

    #[test]
    fn subtitle_pts_follows_the_media_timeline_across_the_wrap() {
        let pts = 6_876_831_877;
        let media = 6_876_891_676 - (1 << 33);
        assert_eq!(on_media_clock(pts, media), media + (6_876_831_877 - 6_876_891_676));
    }

    #[test]
    fn subtitle_pts_on_the_same_base_is_unchanged() {
        assert_eq!(on_media_clock(900_000, 905_000), 900_000);
    }

    #[test]
    fn far_off_subtitle_pts_is_not_snapped() {
        assert_eq!(on_media_clock(900_000 + 3_600 * 90_000, 900_000), 900_000 + 3_600 * 90_000);
    }
}

/// A subtitle PTS (33-bit) placed on the media samples' timeline, which may
/// sit 2^33 below the raw value on streams just under the wrap.
fn on_media_clock(pts: i64, media: i64) -> i64 {
    const WRAP: i64 = 1 << 33;
    let d = (pts - media).rem_euclid(WRAP);
    let d = if d >= WRAP / 2 { d - WRAP } else { d };
    media + d
}
