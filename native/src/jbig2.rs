//! Lossless JBIG2 encoder (ITU-T T.88): one generic region, template 0,
//! arithmetic coded. That is all a PDF `/JBIG2Decode` stream needs, and it is
//! smaller than CCITT Group 4 on scanned text. No symbol matching: that is the
//! JBIG2 mode known for swapping similar characters.

use crate::bilevel::Bitmap;

/// Probability estimation table: (Qe, next if MPS, next if LPS, switch).
#[rustfmt::skip]
const QE: [(u32, u8, u8, bool); 47] = [
    (0x5601, 1, 1, true), (0x3401, 2, 6, false), (0x1801, 3, 9, false), (0x0AC1, 4, 12, false),
    (0x0521, 5, 29, false), (0x0221, 38, 33, false), (0x5601, 7, 6, true), (0x5401, 8, 14, false),
    (0x4801, 9, 14, false), (0x3801, 10, 14, false), (0x3001, 11, 17, false), (0x2401, 12, 18, false),
    (0x1C01, 13, 20, false), (0x1601, 29, 21, false), (0x5601, 15, 14, true), (0x5401, 16, 14, false),
    (0x5101, 17, 15, false), (0x4801, 18, 16, false), (0x3801, 19, 17, false), (0x3401, 20, 18, false),
    (0x3001, 21, 19, false), (0x2801, 22, 19, false), (0x2401, 23, 20, false), (0x2201, 24, 21, false),
    (0x1C01, 25, 22, false), (0x1801, 26, 23, false), (0x1601, 27, 24, false), (0x1401, 28, 25, false),
    (0x1201, 29, 26, false), (0x1101, 30, 27, false), (0x0AC1, 31, 28, false), (0x09C1, 32, 29, false),
    (0x08A1, 33, 30, false), (0x0521, 34, 31, false), (0x0441, 35, 32, false), (0x02A1, 36, 33, false),
    (0x0221, 37, 34, false), (0x0141, 38, 35, false), (0x0111, 39, 36, false), (0x0085, 40, 37, false),
    (0x0049, 41, 38, false), (0x0025, 42, 39, false), (0x0015, 43, 40, false), (0x0009, 44, 41, false),
    (0x0005, 45, 42, false), (0x0001, 45, 43, false), (0x5601, 46, 46, false),
];

/// MQ arithmetic encoder (T.88 annex E).
struct Encoder {
    a: u32,
    c: u32,
    ct: u32,
    /// The first byte is a placeholder: a carry may touch the byte before.
    out: Vec<u8>,
    /// Per context: index into `QE`, and the more probable symbol.
    states: Vec<(u8, bool)>,
}

impl Encoder {
    fn new(contexts: usize) -> Self {
        Self { a: 0x8000, c: 0, ct: 12, out: vec![0], states: vec![(0, false); contexts] }
    }

    #[inline]
    fn encode(&mut self, context: usize, bit: bool) {
        let (index, mps) = self.states[context];
        let (qe, next_mps, next_lps, switch) = QE[usize::from(index)];
        self.a -= qe;
        if bit == mps {
            if self.a & 0x8000 != 0 {
                self.c += qe;
                return;
            }
            if self.a < qe {
                self.a = qe;
            } else {
                self.c += qe;
            }
            self.states[context].0 = next_mps;
        } else {
            if self.a < qe {
                self.c += qe;
            } else {
                self.a = qe;
            }
            self.states[context] = (next_lps, mps ^ switch);
        }
        loop {
            self.a <<= 1;
            self.c <<= 1;
            self.ct -= 1;
            if self.ct == 0 {
                self.byte_out();
            }
            if self.a & 0x8000 != 0 {
                break;
            }
        }
    }

    fn byte_out(&mut self) {
        let last = self.out.len() - 1;
        if self.out[last] != 0xFF && self.c >= 0x800_0000 {
            self.out[last] += 1;
            if self.out[last] == 0xFF {
                self.c &= 0x7FF_FFFF;
            }
        }
        if self.out[last] == 0xFF {
            // A byte after 0xFF carries 7 bits, so it cannot look like a marker.
            self.out.push((self.c >> 20) as u8);
            self.c &= 0xF_FFFF;
            self.ct = 7;
        } else {
            self.out.push((self.c >> 19) as u8);
            self.c &= 0x7_FFFF;
            self.ct = 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        let limit = self.c + self.a;
        self.c |= 0xFFFF;
        if self.c >= limit {
            self.c -= 0x8000;
        }
        self.c <<= self.ct;
        self.byte_out();
        self.c <<= self.ct;
        self.byte_out();
        if self.out.last() != Some(&0xFF) {
            self.out.push(0xFF);
        }
        self.out.push(0xAC);
        self.out.remove(0);
        self.out
    }
}

/// Context that says "this row repeats the one above" (template 0).
const SAME_ROW_CONTEXT: usize = 0x9B25;

fn generic_region(image: &Bitmap) -> Vec<u8> {
    let mut encoder = Encoder::new(1 << 16);
    let width = image.width as usize;
    // JBIG2 black is 1 and the PDF filter turns it into sample 0. Three pixels
    // of border on each side keep the context free of bounds checks.
    let blank = vec![0u8; width + 6];
    let (mut above2, mut above, mut row) = (blank.clone(), blank.clone(), blank);
    let mut was_same = false;
    for y in 0..image.height as usize {
        image.unpack_row(y, &mut row[3..3 + width]);
        row[3..3 + width].iter_mut().for_each(|sample| *sample ^= 1);
        let same = row == above;
        encoder.encode(SAME_ROW_CONTEXT, same != was_same);
        was_same = same;
        if !same {
            let bit = |line: &[u8], at: usize| usize::from(line[at]);
            // Sliding windows: 5 pixels two rows up, 7 one row up, 4 to the left.
            let mut top = bit(&above2, 3) << 1 | bit(&above2, 4);
            let mut middle = bit(&above, 3) << 2 | bit(&above, 4) << 1 | bit(&above, 5);
            let mut left = 0usize;
            for x in 0..width {
                top = (top << 1 | bit(&above2, x + 5)) & 0x1F;
                middle = (middle << 1 | above.get(x + 6).map_or(0, |b| usize::from(*b))) & 0x7F;
                let value = row[x + 3];
                encoder.encode(top << 11 | middle << 4 | left, value != 0);
                left = (left << 1 | usize::from(value)) & 0xF;
            }
        }
        std::mem::swap(&mut above2, &mut above);
        std::mem::swap(&mut above, &mut row);
    }
    encoder.finish()
}

fn segment(out: &mut Vec<u8>, number: u32, kind: u8, data: &[u8]) {
    out.extend_from_slice(&number.to_be_bytes());
    // Flags, no referred-to segments, page 1.
    out.extend_from_slice(&[kind, 0, 1]);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

/// Encode as an embedded JBIG2 page, ready to be a `/JBIG2Decode` stream.
pub fn encode(image: &Bitmap) -> Vec<u8> {
    const PAGE_INFORMATION: u8 = 48;
    const IMMEDIATE_LOSSLESS_GENERIC_REGION: u8 = 39;
    let size: Vec<u8> = [image.width, image.height].iter().flat_map(|n| n.to_be_bytes()).collect();

    // Unknown resolution (8 bytes), flags with bit 0 = lossless, no striping.
    let page = [&size[..], &[0; 8], &[1, 0, 0]].concat();
    // At (0, 0), OR; template 0 with row repeats; the four usual adaptive pixels.
    let header: [u8; 18] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0b1000, 3, 0xFF, 0xFD, 0xFF, 2, 0xFE, 0xFE, 0xFE];
    let region = [&size[..], &header, &generic_region(image)].concat();

    let mut out = Vec::with_capacity(region.len() + 48);
    segment(&mut out, 0, PAGE_INFORMATION, &page);
    segment(&mut out, 1, IMMEDIATE_LOSSLESS_GENERIC_REGION, &region);
    out
}
