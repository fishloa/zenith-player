mod support;
use support::*;
use zenith_media::demux::{Event, TrackInfo};
use zenith_media::subtitles::{services, Cue, Decoder, Piece, ServiceKind};

fn decode(capture: &str, pick: impl Fn(&TrackInfo, &[zenith_media::subtitles::Service]) -> Option<usize>) -> Vec<Cue> {
    let ev = demux_all(&fixture(capture));
    let mut dec: Option<Decoder> = None;
    let mut cues = Vec::new();
    for e in &ev {
        match e {
            Event::TrackAdded(t) if dec.is_none() => {
                let s = services(&t.descriptors);
                if let Some(i) = pick(t, &s) {
                    dec = Some(Decoder::new(t.track_id, &s[i]));
                }
            }
            Event::Sample(s) => {
                if let Some(d) = dec.as_mut().filter(|d| d.track_id == s.track_id) {
                    d.push(s.pts as u64, &s.data, &mut cues);
                }
            }
            _ => {}
        }
    }
    cues
}

#[test]
fn tf1_lists_french_dvb_services() {
    let ev = demux_all(&fixture("streams/tf-1.raw.ts"));
    let all: Vec<_> = ev
        .iter()
        .filter_map(|e| if let Event::TrackAdded(t) = e { Some(services(&t.descriptors)) } else { None })
        .flatten()
        .collect();
    assert!(all.iter().any(|s| s.language == "fra" && !s.hard_of_hearing && matches!(s.kind, ServiceKind::Dvb { .. })), "{all:?}");
    assert!(all.iter().any(|s| s.language == "fra" && s.hard_of_hearing), "{all:?}");
}

#[test]
fn tf1_dvb_shows_bitmaps_inside_the_display() {
    let cues = decode("streams/tf-1.raw.ts", |_, s| s.iter().position(|s| matches!(s.kind, ServiceKind::Dvb { .. })));
    let shows: Vec<_> = cues
        .iter()
        .filter_map(|c| if let Cue::Show { width, height, pieces, .. } = c { Some((*width, *height, pieces)) } else { None })
        .filter(|(_, _, p)| !p.is_empty())
        .collect();
    assert!(!shows.is_empty(), "no DVB subtitle shown: {} cues", cues.len());
    for (w, h, pieces) in shows {
        for p in pieces {
            let Piece::Bitmap { x, y, width, height, rgba } = p else { panic!("DVB gives bitmaps") };
            assert!(u32::from(*x) + u32::from(*width) <= u32::from(w) && u32::from(*y) + u32::from(*height) <= u32::from(h));
            assert_eq!(rgba.len(), usize::from(*width) * usize::from(*height) * 4);
        }
    }
}
