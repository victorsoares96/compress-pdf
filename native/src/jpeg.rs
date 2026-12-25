//! JPEG output that every PDF viewer reads.
//!
//! `jpeg-encoder` can optimize its Huffman tables only when it writes each
//! color component in a scan of its own. That is valid, but Acrobat draws
//! garbage for it. So it writes one interleaved scan with the standard tables
//! here, and `optimize` swaps the tables. No pixel changes.

use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

/// Encode with a single scan. `pixels` has the layout `color` asks for.
pub(crate) fn encode(
    pixels: &[u8],
    width: u16,
    height: u16,
    color: ColorType,
    quality: u8,
    sampling: SamplingFactor,
) -> Option<Vec<u8>> {
    let mut jpeg = Vec::new();
    let mut encoder = Encoder::new(&mut jpeg, quality);
    encoder.set_sampling_factor(sampling);
    encoder.encode(pixels, width, height, color).ok()?;
    Some(optimize(&jpeg).filter(|smaller| smaller.len() < jpeg.len()).unwrap_or(jpeg))
}

/// Tables 0 and 1 are DC, 2 and 3 are AC.
const TABLES: usize = 4;
const SYMBOLS: usize = 256;

/// One 8x8 block of the repeating unit of a scan.
#[derive(Clone, Copy)]
struct Block {
    dc: usize,
    ac: usize,
}

struct Scan<'a> {
    data: &'a [u8],
    /// Blocks of one unit, in order, and how many units there are.
    unit: Vec<Block>,
    units: usize,
}

struct Component {
    id: u8,
    horizontal: usize,
    vertical: usize,
}

/// Rewrite a baseline JPEG that has one scan with the best Huffman tables for
/// it. `None` when the file is not of that kind.
fn optimize(jpeg: &[u8]) -> Option<Vec<u8>> {
    let mut lookups: [Option<Vec<u16>>; TABLES] = Default::default();
    let (mut width, mut height) = (0, 0);
    let mut components = Vec::new();
    let mut header = jpeg.get(..2)?.to_vec();
    let mut at = 2;
    let (scan, scan_header) = loop {
        let marker = *jpeg.get(at + 1)?;
        let length = usize::from(u16::from_be_bytes([*jpeg.get(at + 2)?, *jpeg.get(at + 3)?]));
        let segment = jpeg.get(at..at + 2 + length)?;
        let body = segment.get(4..)?;
        at += segment.len();
        match marker {
            0xC4 => {
                read_tables(body, &mut lookups)?;
                continue;
            }
            0xC0 => {
                height = usize::from(u16::from_be_bytes([*body.get(1)?, *body.get(2)?]));
                width = usize::from(u16::from_be_bytes([*body.get(3)?, *body.get(4)?]));
                components = body
                    .get(6..)?
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|c| Component {
                        id: c[0],
                        horizontal: usize::from(c[1] >> 4),
                        vertical: usize::from(c[1] & 15),
                    })
                    .collect();
            }
            // Another kind of frame, or restart markers.
            0xC1..=0xCF | 0xDD => return None,
            0xDA => {
                let data = jpeg.get(at..jpeg.len().checked_sub(2)?)?;
                break (scan_layout(body, data, &components, width, height)?, segment);
            }
            _ => {}
        }
        header.extend_from_slice(segment);
    };

    let mut counts = [[0u32; SYMBOLS]; TABLES];
    scan.walk(&lookups, |table, symbol, _, _| counts[table][usize::from(symbol)] += 1)?;

    let mut codes: [Vec<(u16, u8)>; TABLES] = Default::default();
    for (table, counts) in counts.iter().enumerate() {
        if counts.iter().all(|&count| count == 0) {
            continue;
        }
        let (lengths, symbols) = best_table(counts);
        codes[table] = assign_codes(&lengths, &symbols);
        header.extend_from_slice(&[0xFF, 0xC4]);
        header.extend_from_slice(&(19 + symbols.len() as u16).to_be_bytes());
        header.push((((table / 2) << 4) | (table % 2)) as u8);
        header.extend_from_slice(&lengths);
        header.extend_from_slice(&symbols);
    }
    header.extend_from_slice(scan_header);

    let mut writer = BitWriter { out: header, bits: 0, count: 0 };
    scan.walk(&lookups, |table, symbol, extra, extra_length| {
        let (code, length) = codes[table][usize::from(symbol)];
        writer.push(u32::from(code), u32::from(length));
        writer.push(extra, extra_length);
    })?;
    let mut out = writer.finish();
    out.extend_from_slice(&[0xFF, 0xD9]);
    Some(out)
}

/// Read a DHT segment into tables indexed by the next 16 bits. An entry is
/// the code length in the high byte and the symbol in the low one.
fn read_tables(mut body: &[u8], lookups: &mut [Option<Vec<u16>>; TABLES]) -> Option<()> {
    while !body.is_empty() {
        let table = usize::from(body[0] >> 4) * 2 + usize::from(body[0] & 15);
        let lengths = body.get(1..17)?;
        let total = lengths.iter().map(|&n| usize::from(n)).sum::<usize>();
        let symbols = body.get(17..17 + total)?;
        let mut lookup = vec![0u16; 1 << 16];
        for (symbol, &(code, length)) in assign_codes(lengths, symbols).iter().enumerate() {
            if length > 0 {
                let first = usize::from(code) << (16 - length);
                let entry = (u16::from(length) << 8) | symbol as u16;
                lookup.get_mut(first..first + (1 << (16 - length)))?.fill(entry);
            }
        }
        *lookups.get_mut(table)? = Some(lookup);
        body = &body[17 + total..];
    }
    Some(())
}

/// Code and length of each symbol; a length of 0 means it has none.
fn assign_codes(lengths: &[u8], symbols: &[u8]) -> Vec<(u16, u8)> {
    let mut codes = vec![(0, 0); SYMBOLS];
    let mut symbols = symbols.iter();
    let mut code = 0u32;
    for (length, &count) in (1u8..).zip(lengths) {
        for &symbol in symbols.by_ref().take(usize::from(count)) {
            codes[usize::from(symbol)] = (code as u16, length);
            code += 1;
        }
        code <<= 1;
    }
    codes
}

fn scan_layout<'a>(
    body: &[u8],
    data: &'a [u8],
    components: &[Component],
    width: usize,
    height: usize,
) -> Option<Scan<'a>> {
    let count = usize::from(*body.first()?);
    if count == 0 || count != components.len() {
        return None;
    }
    // A single component is not interleaved: its unit is one block.
    let alone = count == 1;
    let mut unit = Vec::new();
    for (component, selector) in components.iter().zip(body.get(1..)?.as_chunks::<2>().0) {
        if component.id != selector[0] {
            return None;
        }
        let block = Block {
            dc: usize::from(selector[1] >> 4),
            ac: 2 + usize::from(selector[1] & 15),
        };
        if block.dc > 1 || block.ac > 3 {
            return None;
        }
        let blocks = if alone { 1 } else { component.horizontal * component.vertical };
        unit.extend(std::iter::repeat_n(block, blocks));
    }
    let across = if alone { 1 } else { components.iter().map(|c| c.horizontal).max()? };
    let down = if alone { 1 } else { components.iter().map(|c| c.vertical).max()? };
    if across == 0 || down == 0 {
        return None;
    }
    let units = width.div_ceil(8 * across) * height.div_ceil(8 * down);
    Some(Scan { data, unit, units })
}

impl Scan<'_> {
    /// Call `visit(table, symbol, extra bits, their count)` for every code.
    fn walk(
        &self,
        lookups: &[Option<Vec<u16>>; TABLES],
        mut visit: impl FnMut(usize, u8, u32, u32),
    ) -> Option<()> {
        let mut reader = BitReader { data: self.data, at: 0, bits: 0, count: 0 };
        for _ in 0..self.units {
            for block in &self.unit {
                let (dc, ac) = (lookups[block.dc].as_ref()?, lookups[block.ac].as_ref()?);
                let symbol = reader.symbol(dc)?;
                let length = u32::from(symbol);
                visit(block.dc, symbol, reader.take(length)?, length);
                let mut position = 1;
                while position < 64 {
                    let symbol = reader.symbol(ac)?;
                    let (zeros, length) = (usize::from(symbol >> 4), u32::from(symbol & 15));
                    visit(block.ac, symbol, reader.take(length)?, length);
                    if length == 0 && zeros < 15 {
                        break;
                    }
                    position += zeros + 1;
                }
            }
        }
        Some(())
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    at: usize,
    bits: u64,
    count: u32,
}

impl BitReader<'_> {
    fn fill(&mut self) {
        while self.count <= 48 {
            // Past the end, ones: the padding a scan ends with.
            let byte = self.data.get(self.at).copied().unwrap_or(0xFF);
            // A zero follows each 0xFF of the data.
            self.at += if byte == 0xFF { 2 } else { 1 };
            self.bits = (self.bits << 8) | u64::from(byte);
            self.count += 8;
        }
    }

    fn symbol(&mut self, lookup: &[u16]) -> Option<u8> {
        if self.count < 16 {
            self.fill();
        }
        let entry = lookup[usize::from((self.bits >> (self.count - 16)) as u16)];
        let length = u32::from(entry >> 8);
        self.count -= length;
        (length > 0).then_some(entry as u8)
    }

    fn take(&mut self, length: u32) -> Option<u32> {
        if length > 16 {
            return None;
        }
        if self.count < length {
            self.fill();
        }
        self.count -= length;
        Some((self.bits >> self.count) as u32 & ((1 << length) - 1))
    }
}

struct BitWriter {
    out: Vec<u8>,
    bits: u64,
    count: u32,
}

impl BitWriter {
    fn push(&mut self, value: u32, length: u32) {
        self.bits = (self.bits << length) | u64::from(value);
        self.count += length;
        while self.count >= 8 {
            self.count -= 8;
            let byte = (self.bits >> self.count) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0);
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.count > 0 {
            let padding = 8 - self.count;
            self.push((1 << padding) - 1, padding);
        }
        self.out
    }
}

/// Number of codes of each length (1 to 16) and the symbols in code order,
/// as in sections K.2 and K.3 of the JPEG standard.
fn best_table(counts: &[u32; SYMBOLS]) -> ([u8; 16], Vec<u8>) {
    // One more symbol, the rarest, takes the code of only ones, which JPEG
    // does not allow.
    let mut weights = [0u64; SYMBOLS + 1];
    for (weight, &count) in weights.iter_mut().zip(counts) {
        *weight = u64::from(count);
    }
    weights[SYMBOLS] = 1;
    let mut sizes = [0usize; SYMBOLS + 1];
    let mut group: Vec<usize> = (0..=SYMBOLS).collect();
    loop {
        // The two lightest groups; on a tie, the later symbol.
        let mut lightest = [None::<usize>; 2];
        for (i, &weight) in weights.iter().enumerate().filter(|(_, &weight)| weight > 0) {
            if lightest[0].is_none_or(|a| weight <= weights[a]) {
                lightest = [Some(i), lightest[0]];
            } else if lightest[1].is_none_or(|b| weight <= weights[b]) {
                lightest[1] = Some(i);
            }
        }
        let [Some(a), Some(b)] = lightest else { break };
        weights[b] += weights[a];
        weights[a] = 0;
        for symbol in 0..=SYMBOLS {
            if group[symbol] == a || group[symbol] == b {
                group[symbol] = b;
                sizes[symbol] += 1;
            }
        }
    }

    let mut lengths = [0usize; SYMBOLS + 2];
    for &size in sizes.iter().filter(|&&size| size > 0) {
        lengths[size] += 1;
    }
    // No code may be longer than 16 bits.
    for length in (17..lengths.len()).rev() {
        while lengths[length] > 0 {
            let mut shorter = length - 2;
            while lengths[shorter] == 0 {
                shorter -= 1;
            }
            lengths[length] -= 2;
            lengths[length - 1] += 1;
            lengths[shorter + 1] += 2;
            lengths[shorter] -= 1;
        }
    }
    // Drop the extra symbol, which has the longest code.
    if let Some(longest) = (1..=16).rev().find(|&length| lengths[length] > 0) {
        lengths[longest] -= 1;
    }

    let mut symbols: Vec<u8> = (0..=255).filter(|&symbol| sizes[usize::from(symbol)] > 0).collect();
    symbols.sort_by_key(|&symbol| sizes[usize::from(symbol)]);
    (std::array::from_fn(|i| lengths[i + 1] as u8), symbols)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(width: u16, height: u16, channels: usize) -> Vec<u8> {
        let mut seed = 7u32;
        (0..usize::from(width) * usize::from(height) * channels)
            .map(|i| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let x = i / channels % usize::from(width);
                ((x * (2 + i % channels)) as u32 + (seed >> 16) % 40) as u8
            })
            .collect()
    }

    fn decode(jpeg: &[u8]) -> Vec<u8> {
        jpeg_decoder::Decoder::new(jpeg).decode().unwrap()
    }

    /// Acrobat needs every component in the same scan.
    #[test]
    fn writes_one_scan_and_changes_no_pixel() {
        for (width, height) in [(1, 1), (8, 8), (17, 9), (278, 31), (64, 48), (333, 250)] {
            for (color, channels) in [(ColorType::Luma, 1), (ColorType::Rgb, 3), (ColorType::CmykAsYcck, 4)] {
                for sampling in [SamplingFactor::R_4_2_0, SamplingFactor::R_4_4_4] {
                    let pixels = picture(width, height, channels);
                    let mut plain = Vec::new();
                    let mut encoder = Encoder::new(&mut plain, 60);
                    encoder.set_sampling_factor(sampling);
                    encoder.encode(&pixels, width, height, color).unwrap();

                    let best = optimize(&plain).unwrap();
                    assert_eq!(decode(&best), decode(&plain), "{width}x{height} {channels}");
                    let used = encode(&pixels, width, height, color, 60, sampling).unwrap();
                    assert!(used.len() <= plain.len());
                    let scans: Vec<_> = used.windows(2).enumerate().filter(|(_, w)| w == &[0xFF, 0xDA]).collect();
                    assert_eq!(scans.len(), 1);
                    assert_eq!(usize::from(used[scans[0].0 + 4]), channels);
                }
            }
        }
    }

    #[test]
    fn keeps_codes_within_16_bits() {
        // Fibonacci weights give the deepest tree.
        let mut counts = [0u32; SYMBOLS];
        let (mut a, mut b) = (1u32, 1u32);
        for count in counts.iter_mut().take(40) {
            *count = a;
            (a, b) = (b, a + b);
        }
        let (lengths, symbols) = best_table(&counts);
        assert_eq!(symbols.len(), 40);
        assert_eq!(lengths.iter().map(|&n| usize::from(n)).sum::<usize>(), 40);
        let space: u32 = (1u32..).zip(lengths).map(|(length, n)| u32::from(n) << (16 - length)).sum();
        assert!(space < 1 << 16, "the code of only ones must stay free");
    }

    #[test]
    fn leaves_other_files_alone() {
        assert!(optimize(b"").is_none());
        assert!(optimize(&[0xFF, 0xD8, 0xFF, 0xD9]).is_none());
        let mut progressive = Vec::new();
        let mut encoder = Encoder::new(&mut progressive, 60);
        encoder.set_progressive(true);
        encoder.encode(&picture(40, 40, 3), 40, 40, ColorType::Rgb).unwrap();
        assert!(optimize(&progressive).is_none());
    }
}
