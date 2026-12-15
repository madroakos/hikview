//! Read the visible frame dimensions from an HEVC sequence parameter set.

pub fn dimensions(sps_payload: &[u8]) -> Option<(i32, i32)> {
    // Drop emulation prevention bytes before reading the RBSP syntax.
    let rbsp: Vec<_> = sps_payload
        .iter()
        .enumerate()
        .filter_map(|(i, &byte)| {
            (byte != 3 || i < 2 || sps_payload[i - 2..i] != [0, 0]).then_some(byte)
        })
        .collect();
    let mut bits = Bits {
        bytes: &rbsp,
        pos: 0,
    };
    bits.skip(4)?; // sps_video_parameter_set_id
    let layers = bits.read(3)? as usize; // sps_max_sub_layers_minus1
    bits.skip(1 + 96)?; // nesting flag and general profile_tier_level
    let mut layer_flags = [0; 7];
    for flags in &mut layer_flags[..layers] {
        *flags = bits.read(2)?;
    }
    if layers > 0 {
        bits.skip(2 * (8 - layers))?;
    }
    for flags in &layer_flags[..layers] {
        bits.skip(if flags & 2 != 0 { 88 } else { 0 })?;
        bits.skip(if flags & 1 != 0 { 8 } else { 0 })?;
    }

    bits.ue()?; // sps_seq_parameter_set_id
    let chroma = bits.ue()?;
    let (sub_width, sub_height) = match chroma {
        0 => (1, 1),
        1 => (2, 2),
        2 => (2, 1),
        3 => {
            bits.skip(1)?; // separate_colour_plane_flag
            (1, 1)
        }
        _ => return None,
    };
    let mut width = bits.ue()?;
    let mut height = bits.ue()?;
    if bits.read(1)? != 0 {
        let crop_width = bits.ue()?.checked_add(bits.ue()?)?.checked_mul(sub_width)?;
        let crop_height = bits
            .ue()?
            .checked_add(bits.ue()?)?
            .checked_mul(sub_height)?;
        width = width.checked_sub(crop_width)?;
        height = height.checked_sub(crop_height)?;
    }
    if width == 0 || height == 0 {
        return None;
    }
    Some((i32::try_from(width).ok()?, i32::try_from(height).ok()?))
}

struct Bits<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn skip(&mut self, count: usize) -> Option<()> {
        self.pos = self.pos.checked_add(count)?;
        (self.pos <= self.bytes.len() * 8).then_some(())
    }

    fn read(&mut self, count: usize) -> Option<u32> {
        let from = self.pos;
        self.skip(count)?;
        let mut result = 0;
        for i in from..self.pos {
            result = (result << 1) | u32::from((self.bytes[i / 8] >> (7 - i % 8)) & 1);
        }
        Some(result)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros >= 32 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.read(zeros)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_720p_dimensions_before_renderer_startup() {
        let sps = [
            0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
            0x00, 0x5d, 0xa0, 0x02, 0x80, 0x80, 0x2d, 0x16, 0x59, 0x59, 0x52, 0x93, 0x0b, 0xc0,
            0x5a, 0x81, 0x01, 0x02, 0x82, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00,
            0x30, 0x10,
        ];
        assert_eq!(dimensions(&sps), Some((1280, 720)));
        assert_eq!(dimensions(&sps[..18]), None);
    }
}
