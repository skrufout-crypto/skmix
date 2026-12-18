//! Some hardware drivers signal HRD and emit timing SEI and filler even with
//! padding disabled. Keep their VBV intact. Strip only that signalling for
//! the shared stream, from both `GLOBAL_HEADER` and in-band parameter sets.
use skmix_core::MediaError;

#[derive(Default)]
pub(crate) struct Cleaner {
    had_hrd: bool,
    output: Vec<u8>,
    rbsp: Vec<u8>,
}

impl Cleaner {
    pub fn clean<'a>(&'a mut self, bytes: &'a [u8]) -> Result<&'a [u8], MediaError> {
        self.output.clear();
        let mut copied = 0;
        for (span, nal) in super::units(bytes) {
            let replace = match nal[0] & 31 {
                7 => {
                    unescape(&nal[1..], &mut self.rbsp);
                    self.had_hrd =
                        remove_hrd(&mut self.rbsp).ok_or(MediaError::UnsupportedFormat)?;
                    if !self.had_hrd {
                        continue;
                    }
                    true
                }
                6 if self.had_hrd || nal.get(1) == Some(&3) => {
                    unescape(&nal[1..], &mut self.rbsp);
                    if !strip_sei(&mut self.rbsp, self.had_hrd)
                        .ok_or(MediaError::UnsupportedFormat)?
                    {
                        continue;
                    }
                    !self.rbsp.is_empty()
                }
                12 => false,
                _ => continue,
            };
            // Timing SEI before a slice and filler after it can be removed
            // by borrowing a sub-slice. Avoid a frame-sized scratch buffer
            // whose high-water mark would change on every larger IDR.
            if !replace && span.end == bytes.len() && self.output.is_empty() {
                return Ok(&bytes[copied..span.start]);
            }
            self.output.extend_from_slice(&bytes[copied..span.start]);
            if replace {
                self.output.extend_from_slice(&[0, 0, 0, 1, nal[0]]);
                escape(&self.rbsp, &mut self.output);
            }
            copied = span.end;
        }
        if self.output.is_empty() {
            return Ok(&bytes[copied..]);
        }
        self.output.extend_from_slice(&bytes[copied..]);
        Ok(&self.output)
    }
}

fn unescape(ebsp: &[u8], dest: &mut Vec<u8>) {
    dest.clear();
    let mut zeros = 0;
    for &byte in ebsp {
        if zeros == 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        dest.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
}

fn escape(rbsp: &[u8], dest: &mut Vec<u8>) {
    let mut zeros = 0;
    for &byte in rbsp {
        if zeros == 2 && byte <= 3 {
            dest.push(3);
            zeros = 0;
        }
        dest.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
}

// SEI message payload type and size use repeated ff bytes, per H.264 §7.3.2.3.
fn sei_field(data: &[u8], pos: &mut usize) -> Option<usize> {
    let mut n = 0_usize;
    loop {
        let byte = *data.get(*pos)?;
        *pos += 1;
        n = n.checked_add(usize::from(byte))?;
        if byte != 255 {
            return Some(n);
        }
    }
}

fn strip_sei(data: &mut Vec<u8>, hrd: bool) -> Option<bool> {
    let end = data.strip_suffix(&[0x80])?.len();
    let (mut read, mut write) = (0, 0);
    while read < end {
        let start = read;
        let kind = sei_field(data, &mut read)?;
        let size = sei_field(data, &mut read)?;
        read = read.checked_add(size)?;
        if read > end {
            return None;
        }
        // buffering_period and pic_timing refer to the removed CPB. Keep
        // unrelated messages, including registered and unregistered data.
        if kind != 3 && !(hrd && kind <= 1) {
            data.copy_within(start..read, write);
            write += read - start;
        }
    }
    data.truncate(write);
    if write != 0 {
        data.push(0x80);
    }
    Some(write != end)
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<bool> {
        let set = self.data.get(self.pos / 8)? & (128 >> (self.pos % 8)) != 0;
        self.pos += 1;
        Some(set)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut len = 0;
        while !self.bit()? {
            len += 1;
            if len > 31 {
                return None;
            }
        }
        let mut value = 1;
        for _ in 0..len {
            value = (value << 1) | u32::from(self.bit()?);
        }
        Some(value - 1)
    }

    fn scaling_list(&mut self, length: usize) -> Option<()> {
        let mut scale = 8;
        for _ in 0..length {
            let code = i32::try_from(self.ue()?).ok()?;
            if code > 256 {
                return None;
            }
            let delta = if code % 2 == 0 {
                -code / 2
            } else {
                (code + 1) / 2
            };
            scale = (scale + delta).rem_euclid(256);
            if scale == 0 {
                break;
            }
        }
        Some(())
    }

    // seq_parameter_set_data() through vui_parameters_present_flag.
    fn has_vui(&mut self) -> Option<bool> {
        let profile = *self.data.first()?;
        self.pos = 24;
        self.ue()?;
        if matches!(
            profile,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            let chroma = self.ue()?;
            if chroma == 3 {
                self.pos += 1;
            }
            self.ue()?;
            self.ue()?;
            self.pos += 1;
            if self.bit()? {
                for i in 0..if chroma == 3 { 12 } else { 8 } {
                    if self.bit()? {
                        self.scaling_list(if i < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }
        self.ue()?;
        match self.ue()? {
            0 => {
                self.ue()?;
            }
            1 => {
                self.pos += 1;
                self.ue()?;
                self.ue()?;
                let cycle = self.ue()?;
                if cycle > 255 {
                    return None;
                }
                for _ in 0..cycle {
                    self.ue()?;
                }
            }
            2 => {}
            _ => return None,
        }
        self.ue()?;
        self.pos += 1;
        self.ue()?;
        self.ue()?;
        if !self.bit()? {
            self.pos += 1;
        }
        self.pos += 1;
        if self.bit()? {
            for _ in 0..4 {
                self.ue()?;
            }
        }
        self.bit()
    }

    // Skip aspect ratio, overscan, colour description, chroma and timing.
    fn skip_vui_prefix(&mut self) -> Option<()> {
        if self.bit()? {
            let mut extended = true;
            for _ in 0..8 {
                extended &= self.bit()?;
            }
            if extended {
                self.pos += 32;
            }
        }
        if self.bit()? {
            self.pos += 1;
        }
        if self.bit()? {
            self.pos += 4;
            if self.bit()? {
                self.pos += 24;
            }
        }
        if self.bit()? {
            self.ue()?;
            self.ue()?;
        }
        if self.bit()? {
            self.pos += 65;
        }
        Some(())
    }

    fn hrd(&mut self) -> Option<bool> {
        if !self.bit()? {
            return Some(false);
        }
        let count = self.ue()?;
        if count > 31 {
            return None;
        }
        self.pos += 8;
        for _ in 0..=count {
            self.ue()?;
            self.ue()?;
            self.pos += 1;
        }
        self.pos += 20;
        Some(true)
    }
}

fn remove_hrd(data: &mut Vec<u8>) -> Option<bool> {
    let mut bits = Bits { data, pos: 0 };
    if !bits.has_vui()? {
        return Some(false);
    }
    bits.skip_vui_prefix()?;
    let start = bits.pos;
    let nal = bits.hrd()?;
    let vcl = bits.hrd()?;
    if !nal && !vcl {
        return Some(false);
    }
    let end = bits.pos + 1; // low_delay_hrd_flag
    bits.pos = end + 1; // pic_struct_present_flag
    if bits.bit()? {
        bits.pos += 1; // motion_vectors_over_pic_boundaries_flag
        for _ in 0..6 {
            bits.ue()?;
        }
    }
    let nbits = (data.len() * 8).checked_sub(data.last()?.trailing_zeros() as usize)?;
    if !bits.bit()? || bits.pos != nbits {
        return None;
    }
    // Replace both HRD flags with zero. Preserve pic_struct_present_flag,
    // bitstream restrictions (including reorder depth) and rbsp_stop_one_bit.
    let new_len = start + 2 + nbits - end;
    for i in start..new_len.next_multiple_of(8) {
        let j = end + i - start - 2;
        let set = i >= start + 2 && j < nbits && data[j / 8] & (128 >> (j % 8)) != 0;
        let mask = 128 >> (i % 8);
        if set {
            data[i / 8] |= mask;
        } else {
            data[i / 8] &= !mask;
        }
    }
    data.truncate(new_len.div_ceil(8));
    Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Main 4.2, 1080p50, with the two different HRD payload lengths
    // generated by the same NVENC device at 8 and 4 Mbit/s.
    const HIGH: &[u8] = b"\0\0\0\x01\x67\x4d\x40\x2a\x96\x52\x80\xf0\x04\x4f\xcb\x80\x88\0\0\x1f\x40\0\x0c\x35\x07\0\0\x03\0\xf4\x24\0\0\x1e\x84\x83\x77\x94\x47\xc7\x0a\x65\x80";
    const LOW: &[u8] = b"\0\0\0\x01\x67\x4d\x40\x2a\x96\x52\x80\xf0\x04\x4f\xcb\x80\x88\0\0\x1f\x40\0\x0c\x35\x07\0\0\x03\x01\xe8\x48\0\0\xf4\x24\x37\x79\x44\x7c\x70\xa6\x58";

    #[test]
    fn hrd_removal_is_byte_stable_and_keeps_non_timing_sei_and_slices() {
        let mut clean = Cleaner::default();
        let normalized = clean.clean(HIGH).unwrap().to_vec();
        assert!(normalized.len() < HIGH.len());
        assert_eq!(clean.clean(&normalized).unwrap(), normalized);
        assert_eq!(clean.clean(LOW).unwrap(), normalized);
        // Combined timing, escaped user data and filler SEI, IDR and filler NAL.
        let packet = [
            0, 0, 1, 6, 1, 1, 0x44, 5, 3, 0, 0, 3, 1, 3, 1, 0xff, 0x80, 0, 0, 1, 0x65, 0xa0, 0, 0,
            0, 1, 12, 0xff, 0x80,
        ];
        assert_eq!(
            clean.clean(&packet).unwrap(),
            [0, 0, 0, 1, 6, 5, 3, 0, 0, 3, 1, 0x80, 0, 0, 1, 0x65, 0xa0]
        );
    }

    #[test]
    fn dropping_edge_filler_keeps_large_idrs_borrowed() {
        let mut clean = Cleaner::default();
        let filler = [0, 0, 1, 12, 0xff, 0x80];
        for size in [86_335, 111_838, 200_000] {
            let mut idr = vec![0, 0, 1, 0x65];
            idr.resize(size, 0xaa);
            for (head, tail) in [(true, true), (true, false), (false, true)] {
                let mut packet = Vec::new();
                if head {
                    packet.extend_from_slice(&filler);
                }
                let start = packet.len();
                packet.extend_from_slice(&idr);
                if tail {
                    packet.extend_from_slice(&filler);
                }
                let slice = clean.clean(&packet).unwrap();
                assert_eq!(slice, idr);
                assert_eq!(slice.as_ptr(), packet[start..].as_ptr());
            }
        }
        assert_eq!(clean.output.capacity(), 0);
    }

    #[test]
    fn truncated_hrd_and_sei_fail_closed_without_slicing_out_of_bounds() {
        for size in 5..HIGH.len() - 3 {
            assert!(Cleaner::default().clean(&HIGH[..size]).is_err());
        }
        let mut clean = Cleaner::default();
        clean.clean(HIGH).unwrap();
        for tail in [&[1, 255, 255, 128][..], &[0, 6, 3, 4, 128], &[255]] {
            let mut nal = vec![0, 0, 1, 6];
            nal.extend_from_slice(tail);
            assert!(clean.clean(&nal).is_err());
        }
    }
}
