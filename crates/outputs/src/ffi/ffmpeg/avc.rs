//! Adapt H.264 when copying into each output's own `AVPacket`. The shared
//! encoder packet stays Annex B. Neither the FLV conversion nor the TS
//! delimiter needs a second frame-sized allocation inside libavformat.
use super::Format;
use encode::avc_parameter_sets;
use skmix_core::{EncodedPacket, MediaError, StreamKind};

// Both three- and four-byte prefixes occur in the same access unit. Preserve
// NAL payloads, including escaped 00 00 03 sequences and trailing CABAC bytes.
fn starts(data: &[u8]) -> impl Iterator<Item = (usize, usize)> + '_ {
    data.windows(3)
        .enumerate()
        .filter(|(_, b)| *b == [0, 0, 1])
        .map(|(i, _)| (i - usize::from(i > 0 && data[i - 1] == 0), i + 3))
}

fn units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut codes = starts(data).peekable();
    std::iter::from_fn(move || {
        let (_, begin) = codes.next()?;
        let end = codes.peek().map_or(data.len(), |&(next, _)| next);
        data.get(begin..end)
    })
    .filter(|nal| !nal.is_empty())
}

// The encoder produces one SPS/PPS pair and 8-bit 4:2:0. For other
// configurations keep the native Annex B path, including any SPS extensions.
fn configuration(header: &[u8]) -> Option<Vec<u8>> {
    let (sps, pps) = avc_parameter_sets(header)?;
    let mut sets = units(header)
        .map(|nal| nal[0] & 31)
        .filter(|t| matches!(t, 7 | 8 | 13 | 15));
    if sets.next() != Some(7) || sets.next() != Some(8) || sets.next().is_some() {
        return None;
    }
    let extension: &[u8] = match sps[1] {
        66 | 77 | 88 => &[],
        // High profile with Exp-Golomb values 0,1,0,0 for SPS id,
        // chroma_format_idc, bit_depth_luma_minus8, bit_depth_chroma_minus8.
        100 if *sps.get(4)? & 0xfc == 0xac => &[0xfd, 0xf8, 0xf8, 0],
        _ => return None,
    };
    let sps_len = u16::try_from(sps.len()).ok()?;
    let pps_len = u16::try_from(pps.len()).ok()?;
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len() + extension.len());
    out.extend_from_slice(&[1, sps[1], sps[2], sps[3], 0xff, 0xe1]);
    out.extend_from_slice(&sps_len.to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1);
    out.extend_from_slice(&pps_len.to_be_bytes());
    out.extend_from_slice(pps);
    out.extend_from_slice(extension);
    Some(out)
}

#[cfg(feature = "srt")]
fn needs_delimiter(data: &[u8]) -> bool {
    for (_, begin) in starts(data) {
        match data.get(begin).map(|b| b & 31) {
            Some(9) => return false,
            Some(1..=5) => return true,
            _ => {}
        }
    }
    false
}

pub(super) enum Video {
    Passthrough,
    #[cfg(feature = "srt")]
    TransportStream,
    Flv {
        header: Vec<u8>,
        record: Option<Vec<u8>>,
    },
}

impl Video {
    pub(super) fn new(format: Format, header: &[u8]) -> Self {
        match format {
            Format::Flv => Self::Flv {
                header: header.to_vec(),
                record: configuration(header),
            },
            #[cfg(feature = "srt")]
            Format::Ts => Self::TransportStream,
            Format::Mkv | Format::Mp4 => Self::Passthrough,
        }
    }

    pub(super) fn initial<'a>(&'a self, original: &'a [u8]) -> &'a [u8] {
        match self {
            Self::Flv {
                record: Some(v), ..
            } => v,
            _ => original,
        }
    }

    // Remember what each connection has seen, independently across dropped
    // GOPs and reconnects. A header change and its first IDR must use the
    // same framing even while FFmpeg still holds older packets.
    pub(super) fn prepare(
        &mut self,
        packet: &EncodedPacket,
    ) -> Result<(Framing, Option<&[u8]>), MediaError> {
        if packet.kind == StreamKind::AudioAac {
            return Ok((Framing::Plain, None));
        }
        let data = &packet.data;
        match self {
            Self::Passthrough => Ok((Framing::Plain, None)),
            #[cfg(feature = "srt")]
            Self::TransportStream => Ok((
                if needs_delimiter(data) {
                    Framing::PrefixAud
                } else {
                    Framing::Plain
                },
                None,
            )),
            Self::Flv { header, record } => {
                let changed = packet.is_keyframe
                    && avc_parameter_sets(data)
                        .is_some_and(|pair| avc_parameter_sets(header) != Some(pair));
                if changed {
                    update(header, data)?;
                    *record = configuration(header);
                }
                let mode = if record.is_some() {
                    Framing::LengthPrefixed
                } else {
                    Framing::Plain
                };
                let extra = changed.then_some(record.as_deref().unwrap_or(header.as_slice()));
                Ok((mode, extra))
            }
        }
    }
}

fn update(header: &mut Vec<u8>, data: &[u8]) -> Result<(), MediaError> {
    header.clear();
    for nal in units(data) {
        match nal[0] & 31 {
            1..=5 => break,
            7 | 8 | 13 | 15 => {
                // Use the same hard limit as the encoder's global header.
                if nal.len() > usize::from(u16::MAX) || header.len() + 4 + nal.len() > 1_048_576 {
                    return Err(MediaError::UnsupportedFormat);
                }
                header.extend_from_slice(&[0, 0, 0, 1]);
                header.extend_from_slice(nal);
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Framing {
    Plain,
    LengthPrefixed,
    #[cfg(feature = "srt")]
    PrefixAud,
}

impl Framing {
    pub(super) fn parts(
        self,
        data: &[u8],
        mut emit: impl FnMut(&[u8]) -> Result<(), MediaError>,
    ) -> Result<(), MediaError> {
        match self {
            Self::Plain => emit(data),
            #[cfg(feature = "srt")]
            Self::PrefixAud => {
                // Same any-slice AUD as FFmpeg's MPEG-TS muxer.
                emit(&[0, 0, 0, 1, 9, 0xf0])?;
                emit(data)
            }
            Self::LengthPrefixed => {
                for nal in units(data) {
                    let len = u32::try_from(nal.len()).map_err(|_| MediaError::SizeOverflow)?;
                    emit(&len.to_be_bytes())?;
                    emit(nal)?;
                }
                Ok(())
            }
        }
    }

    pub(super) fn size(self, data: &[u8]) -> Result<usize, MediaError> {
        let mut size = 0_usize;
        self.parts(data, |part| {
            size = size
                .checked_add(part.len())
                .ok_or(MediaError::SizeOverflow)?;
            Ok(())
        })?;
        if size == 0 {
            return Err(MediaError::UnsupportedFormat);
        }
        Ok(size)
    }
}
