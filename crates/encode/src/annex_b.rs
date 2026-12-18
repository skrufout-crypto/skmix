//! H.264 Annex B. Parameter sets are compared as NALs, independent of start
//! code length, access unit delimiters and `trailing_zero_8bits`.
#[cfg(feature = "ffmpeg")]
mod clean;
#[cfg(feature = "ffmpeg")]
pub(crate) use clean::Cleaner;

fn units(data: &[u8]) -> impl Iterator<Item = (std::ops::Range<usize>, &[u8])> {
    let codes = data
        .windows(3)
        .enumerate()
        .filter(|(_, b)| *b == [0, 0, 1])
        .map(|(i, _)| {
            let extra = i > 0 && data[i - 1] == 0;
            (i - usize::from(extra), i + 3)
        });
    let mut codes = codes.peekable();
    std::iter::from_fn(move || loop {
        let (start, pos) = codes.next()?;
        let end = codes.peek().map_or(data.len(), |&(next, _)| next);
        let mut nal = data.get(pos..end)?;
        while let Some(bytes) = nal.strip_suffix(&[0]) {
            nal = bytes;
        }
        if !nal.is_empty() {
            return Some((start..end, nal));
        }
    })
}

/// Return SPS and PPS including each NAL header, excluding start codes.
/// The encoder emits a single pair per configuration, before the first slice.
#[must_use]
pub fn avc_parameter_sets(annex_b: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut sps = None;
    for (_, nal) in units(annex_b) {
        match nal[0] & 31 {
            7 if nal.len() >= 4 => sps = Some(nal),
            8 if nal.len() >= 2 => return Some((sps?, nal)),
            1..=5 => return None,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameter_sets_ignore_padding_but_compare_every_sps_and_pps_byte() {
        let header = [0, 0, 0, 1, 0x67, 100, 0, 42, 9, 0, 0, 1, 0x68, 0x80];
        let mut idr = vec![0, 0, 1, 9, 0xf0];
        idr.extend_from_slice(&header[1..]);
        idr.extend_from_slice(&[0, 0, 0, 0, 1, 0x65, 1]);
        let pair = avc_parameter_sets(&header).unwrap();
        assert_eq!(avc_parameter_sets(&idr), Some(pair));
        idr[12] ^= 2;
        assert_ne!(avc_parameter_sets(&idr), Some(pair));
        idr[12] ^= 2;
        idr[17] ^= 2;
        assert_ne!(avc_parameter_sets(&idr), Some(pair));
        for prefix in 0..header.len() {
            assert!(avc_parameter_sets(&header[..prefix]).is_none());
        }
    }
}
