//! Subtitle services of a track (from its PMT descriptors) and the decoder of
//! the chosen one (broadcast-subtitle: DVB EN 300 743 bitmaps, EN 300 706
//! teletext subtitle pages).

use broadcast_core::Profile;
use broadcast_subtitle::{Error, Item, SubtitleDecoder, SubtitleEvent, SubtitleLimits, SubtitleSource};
use dvb_si::descriptors::{AnyDescriptor, DescriptorLoop};
use dvb_vbi::teletext::{StyledCell, TeletextColour};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceKind {
    Dvb { composition_page_id: u16, ancillary_page_id: u16 },
    Teletext { magazine: u8, page: u8 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Service {
    pub kind: ServiceKind,
    pub language: String,
    pub hard_of_hearing: bool,
}

impl Service {
    fn source(&self) -> SubtitleSource {
        match self.kind {
            ServiceKind::Dvb { composition_page_id, ancillary_page_id } => {
                SubtitleSource::Dvb { composition_page_id, ancillary_page_id }
            }
            ServiceKind::Teletext { magazine, page } => SubtitleSource::Teletext { magazine, page },
        }
    }
}

pub fn services(descriptors: &[u8]) -> Vec<Service> {
    let mut out = Vec::new();
    for d in DescriptorLoop::new(descriptors).iter() {
        match d {
            Ok(AnyDescriptor::Subtitling(sub)) => {
                for e in &sub.entries {
                    if let Ok(SubtitleSource::Dvb { composition_page_id, ancillary_page_id }) =
                        SubtitleSource::from_subtitling_descriptor_entry(e)
                    {
                        out.push(Service {
                            kind: ServiceKind::Dvb { composition_page_id, ancillary_page_id },
                            language: e.language_code.as_str().into_owned(),
                            hard_of_hearing: (0x20..=0x26).contains(&e.subtitling_type.to_u8()),
                        });
                    }
                }
            }
            Ok(AnyDescriptor::Teletext(tel)) => {
                for e in &tel.entries {
                    if let Ok(SubtitleSource::Teletext { magazine, page }) =
                        SubtitleSource::from_teletext_descriptor_entry(e)
                    {
                        out.push(Service {
                            kind: ServiceKind::Teletext { magazine, page },
                            language: e.language_code.as_str().into_owned(),
                            hard_of_hearing: e.teletext_type.to_u8() == 0x05,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
    Bitmap { x: u16, y: u16, width: u16, height: u16, rgba: Vec<u8> },
    Text { row: u8, col: u8, double_height: bool, foreground: u8, background: u8, text: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cue {
    Show { pts: i64, timeout_us: Option<u64>, width: u16, height: u16, pieces: Vec<Piece> },
    Clear { pts: i64 },
}

impl Cue {
    pub fn pts(&self) -> i64 {
        match self {
            Cue::Show { pts, .. } | Cue::Clear { pts } => *pts,
        }
    }

    pub fn set_pts(&mut self, to: i64) {
        match self {
            Cue::Show { pts, .. } | Cue::Clear { pts } => *pts = to,
        }
    }
}

pub struct Decoder {
    pub track_id: u32,
    inner: SubtitleDecoder,
}

impl Decoder {
    pub fn new(track_id: u32, service: &Service) -> Self {
        Decoder {
            track_id,
            inner: SubtitleDecoder::new(service.source(), &SubtitleLimits::for_profile(Profile::Device)),
        }
    }

    pub fn push(&mut self, pts: u64, data: &[u8], out: &mut Vec<Cue>) {
        let mut retried = false;
        loop {
            match self.inner.push_pes(pts, data) {
                Err(Error::Full) if !retried => {
                    self.drain(out);
                    retried = true;
                }
                _ => break,
            }
        }
        self.drain(out);
        let _ = self.inner.take_damage();
    }

    fn drain(&mut self, out: &mut Vec<Cue>) {
        while let Some(ev) = self.inner.poll() {
            out.push(cue(ev));
        }
    }
}

fn colour_index(c: TeletextColour) -> u8 {
    match c {
        TeletextColour::Black => 0,
        TeletextColour::Red => 1,
        TeletextColour::Green => 2,
        TeletextColour::Yellow => 3,
        TeletextColour::Blue => 4,
        TeletextColour::Magenta => 5,
        TeletextColour::Cyan => 6,
        _ => 7,
    }
}

fn cue(ev: SubtitleEvent) -> Cue {
    match ev {
        SubtitleEvent::Show { pts, timeout, display, items } => {
            let mut pieces = Vec::new();
            for item in items {
                match item {
                    Item::Bitmap { x, y, width, height, rgba } => {
                        pieces.push(Piece::Bitmap { x, y, width, height, rgba })
                    }
                    Item::TextRow { row, double_height, spans } => {
                        for s in spans {
                            let text: String = s
                                .cells()
                                .iter()
                                .map(|c| match c {
                                    StyledCell::Char(ch) => *ch,
                                    _ => ' ',
                                })
                                .collect();
                            let style = s.style();
                            pieces.push(Piece::Text {
                                row,
                                col: s.start_col(),
                                double_height: double_height || style.double_height,
                                foreground: colour_index(style.foreground),
                                background: colour_index(style.background),
                                text,
                            });
                        }
                    }
                    _ => {}
                }
            }
            Cue::Show {
                pts: pts as i64,
                timeout_us: timeout.map(|d| d.as_micros() as u64),
                width: display.width,
                height: display.height,
                pieces,
            }
        }
        SubtitleEvent::Clear { pts } => Cue::Clear { pts: pts as i64 },
        other => Cue::Clear { pts: other.pts() as i64 },
    }
}
