//! A QR Code encoder (ISO/IEC 18004), byte mode, versions 1 to 10: enough for an RTMP URL with
//! its stream key (up to 213 bytes at level M, 271 at L). No dependency: Reed–Solomon over GF(256), the function
//! patterns, the zigzag placement and the eight masks are written out here, after the
//! specification (the structure follows Project Nayuki's MIT-licensed reference encoder).

/// How much of the code can be damaged and still read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ecc {
    #[cfg_attr(not(test), allow(dead_code))]
    Low,
    Medium,
    Quartile,
    High,
}

impl Ecc {
    fn index(self) -> usize {
        self as usize
    }

    /// The two bits that name it in the format information.
    fn format_bits(self) -> u32 {
        match self {
            Self::Low => 1,
            Self::Medium => 0,
            Self::Quartile => 3,
            Self::High => 2,
        }
    }
}

pub const MAX_VERSION: usize = 10;

/// Error-correction codewords per block, by level then version (index 0 unused).
const ECC_PER_BLOCK: [[usize; MAX_VERSION + 1]; 4] = [
    [0, 7, 10, 15, 20, 26, 18, 20, 24, 30, 18],
    [0, 10, 16, 26, 18, 24, 16, 18, 22, 22, 26],
    [0, 13, 22, 18, 26, 18, 24, 18, 22, 20, 24],
    [0, 17, 28, 22, 16, 22, 28, 26, 26, 24, 28],
];

/// Error-correction blocks, by level then version.
const BLOCKS: [[usize; MAX_VERSION + 1]; 4] = [
    [0, 1, 1, 1, 1, 1, 2, 2, 2, 2, 4],
    [0, 1, 1, 1, 2, 2, 4, 4, 4, 5, 5],
    [0, 1, 1, 2, 2, 4, 4, 6, 6, 8, 8],
    [0, 1, 1, 2, 4, 4, 4, 5, 6, 8, 8],
];

/// A finished code: `size` × `size` modules, dark ones `true`, row by row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QrCode {
    pub version: usize,
    pub size: usize,
    pub ecc: Ecc,
    pub mask: u8,
    modules: Vec<bool>,
}

impl QrCode {
    /// Whether the module at column `x`, row `y` is dark (outside: light, the quiet zone).
    pub fn dark(&self, x: usize, y: usize) -> bool {
        x < self.size && y < self.size && self.modules[y * self.size + x]
    }

    /// `text` in the smallest version that holds it at `ecc` at least (a higher level when it
    /// still fits that version). `None` if it is too long.
    pub fn encode(text: &str, ecc: Ecc) -> Option<Self> {
        let data = text.as_bytes();
        let (version, used) = (1..=MAX_VERSION).find_map(|v| {
            let used = 4 + count_bits(v) + data.len() * 8;
            (used <= data_codewords(v, ecc) * 8).then_some((v, used))
        })?;
        let ecc = [Ecc::High, Ecc::Quartile, Ecc::Medium].into_iter().find(|&e| e > ecc && used <= data_codewords(version, e) * 8).unwrap_or(ecc);

        let capacity = data_codewords(version, ecc) * 8;
        let mut bits = Bits::default();
        bits.push(0b0100, 4);
        bits.push(data.len() as u32, count_bits(version));
        for &b in data {
            bits.push(u32::from(b), 8);
        }
        bits.push(0, (capacity - bits.len()).min(4));
        bits.push(0, (8 - bits.len() % 8) % 8);
        for pad in [0xEC, 0x11].into_iter().cycle() {
            if bits.len() >= capacity {
                break;
            }
            bits.push(pad, 8);
        }
        let codewords = add_ecc_and_interleave(&bits.bytes(), version, ecc);

        let mut qr = Builder::new(version);
        qr.function_patterns(ecc);
        qr.codewords(&codewords);
        let mask = (0..8u8)
            .min_by_key(|&m| {
                qr.apply_mask(m);
                qr.format_bits(ecc, m);
                let penalty = qr.penalty();
                qr.apply_mask(m);
                penalty
            })
            .unwrap_or(0);
        qr.apply_mask(mask);
        qr.format_bits(ecc, mask);
        Some(Self { version, size: qr.size, ecc, mask, modules: qr.modules })
    }
}

/// Bits of the character count in byte mode.
fn count_bits(version: usize) -> usize {
    if version <= 9 { 8 } else { 16 }
}

/// Modules left for data and error correction once the function patterns are placed.
fn raw_data_modules(version: usize) -> usize {
    let v = version;
    let mut result = (16 * v + 128) * v + 64;
    if v >= 2 {
        let align = v / 7 + 2;
        result -= (25 * align - 10) * align - 55;
        if v >= 7 {
            result -= 36;
        }
    }
    result
}

fn data_codewords(version: usize, ecc: Ecc) -> usize {
    raw_data_modules(version) / 8 - ECC_PER_BLOCK[ecc.index()][version] * BLOCKS[ecc.index()][version]
}

#[derive(Default)]
struct Bits(Vec<bool>);

impl Bits {
    fn push(&mut self, value: u32, n: usize) {
        self.0.extend((0..n).rev().map(|i| (value >> i) & 1 != 0));
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn bytes(&self) -> Vec<u8> {
        self.0.chunks(8).map(|c| c.iter().fold(0u8, |b, &bit| (b << 1) | u8::from(bit))).collect()
    }
}

/// The data split into blocks, each followed by its Reed–Solomon codewords, interleaved.
fn add_ecc_and_interleave(data: &[u8], version: usize, ecc: Ecc) -> Vec<u8> {
    let blocks = BLOCKS[ecc.index()][version];
    let ecc_len = ECC_PER_BLOCK[ecc.index()][version];
    let raw = raw_data_modules(version) / 8;
    let short_blocks = blocks - raw % blocks;
    let short_len = raw / blocks;
    let divisor = rs_divisor(ecc_len);
    let mut split = Vec::with_capacity(blocks);
    let mut at = 0;
    for i in 0..blocks {
        let len = short_len - ecc_len + usize::from(i >= short_blocks);
        let mut block = data[at..at + len].to_vec();
        at += len;
        let ecc_bytes = rs_remainder(&block, &divisor);
        if i < short_blocks {
            block.push(0);
        }
        block.extend(ecc_bytes);
        split.push(block);
    }
    let mut out = Vec::with_capacity(raw);
    for i in 0..split[0].len() {
        for (j, block) in split.iter().enumerate() {
            // The short blocks' placeholder byte is skipped.
            if i != short_len - ecc_len || j >= short_blocks {
                out.push(block[i]);
            }
        }
    }
    out
}

/// Multiplication in GF(2⁸) modulo x⁸ + x⁴ + x³ + x² + 1.
fn gf_mul(x: u8, y: u8) -> u8 {
    let mut z: u32 = 0;
    for i in (0..8).rev() {
        z = (z << 1) ^ ((z >> 7) * 0x11D);
        z ^= u32::from((y >> i) & 1) * u32::from(x);
    }
    z as u8
}

/// The generator polynomial of `degree`, leading coefficient left out.
fn rs_divisor(degree: usize) -> Vec<u8> {
    let mut result = vec![0u8; degree];
    result[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            result[j] = gf_mul(result[j], root);
            if j + 1 < degree {
                result[j] ^= result[j + 1];
            }
        }
        root = gf_mul(root, 0x02);
    }
    result
}

fn rs_remainder(data: &[u8], divisor: &[u8]) -> Vec<u8> {
    let mut result = vec![0u8; divisor.len()];
    for &b in data {
        let factor = b ^ result.remove(0);
        result.push(0);
        for (r, &d) in result.iter_mut().zip(divisor) {
            *r ^= gf_mul(d, factor);
        }
    }
    result
}

struct Builder {
    version: usize,
    size: usize,
    modules: Vec<bool>,
    function: Vec<bool>,
}

impl Builder {
    fn new(version: usize) -> Self {
        let size = version * 4 + 17;
        Self { version, size, modules: vec![false; size * size], function: vec![false; size * size] }
    }

    fn set_function(&mut self, x: usize, y: usize, dark: bool) {
        self.modules[y * self.size + x] = dark;
        self.function[y * self.size + x] = true;
    }

    fn function_patterns(&mut self, ecc: Ecc) {
        let size = self.size;
        for i in 0..size {
            self.set_function(6, i, i % 2 == 0);
            self.set_function(i, 6, i % 2 == 0);
        }
        for (x, y) in [(3, 3), (size - 4, 3), (3, size - 4)] {
            self.finder(x, y);
        }
        let align = alignment_positions(self.version);
        let last = align.len().saturating_sub(1);
        for (i, &ay) in align.iter().enumerate() {
            for (j, &ax) in align.iter().enumerate() {
                let corner = (i == 0 && j == 0) || (i == 0 && j == last) || (i == last && j == 0);
                if !corner {
                    self.alignment(ax, ay);
                }
            }
        }
        // Reserved now, written with the chosen mask at the end.
        self.format_bits(ecc, 0);
        self.version_bits();
    }

    fn finder(&mut self, cx: usize, cy: usize) {
        for dy in -4i32..=4 {
            for dx in -4i32..=4 {
                let (x, y) = (cx as i32 + dx, cy as i32 + dy);
                if (0..self.size as i32).contains(&x) && (0..self.size as i32).contains(&y) {
                    let dist = dx.abs().max(dy.abs());
                    self.set_function(x as usize, y as usize, dist != 2 && dist != 4);
                }
            }
        }
    }

    fn alignment(&mut self, cx: usize, cy: usize) {
        for dy in -2i32..=2 {
            for dx in -2i32..=2 {
                self.set_function((cx as i32 + dx) as usize, (cy as i32 + dy) as usize, dx.abs().max(dy.abs()) != 1);
            }
        }
    }

    fn format_bits(&mut self, ecc: Ecc, mask: u8) {
        let bits = format_word(ecc, mask);
        let bit = |i: usize| (bits >> i) & 1 != 0;
        let size = self.size;
        for i in 0..=5 {
            self.set_function(8, i, bit(i));
        }
        self.set_function(8, 7, bit(6));
        self.set_function(8, 8, bit(7));
        self.set_function(7, 8, bit(8));
        for i in 9..15 {
            self.set_function(14 - i, 8, bit(i));
        }
        for i in 0..8 {
            self.set_function(size - 1 - i, 8, bit(i));
        }
        for i in 8..15 {
            self.set_function(8, size - 15 + i, bit(i));
        }
        self.set_function(8, size - 8, true);
    }

    fn version_bits(&mut self) {
        if self.version < 7 {
            return;
        }
        let bits = version_word(self.version);
        for i in 0..18 {
            let dark = (bits >> i) & 1 != 0;
            let (a, b) = (self.size - 11 + i % 3, i / 3);
            self.set_function(a, b, dark);
            self.set_function(b, a, dark);
        }
    }

    /// The codewords in the two-column zigzag, from the bottom-right corner.
    fn codewords(&mut self, data: &[u8]) {
        let size = self.size;
        let mut i = 0;
        let mut right = size as i32 - 1;
        while right >= 1 {
            if right == 6 {
                right = 5;
            }
            for vert in 0..size {
                for j in 0..2 {
                    let x = (right - j) as usize;
                    let upward = (right + 1) & 2 == 0;
                    let y = if upward { size - 1 - vert } else { vert };
                    if !self.function[y * size + x] && i < data.len() * 8 {
                        self.modules[y * size + x] = (data[i >> 3] >> (7 - (i & 7))) & 1 != 0;
                        i += 1;
                    }
                }
            }
            right -= 2;
        }
    }

    /// Flips the data modules where `mask` says; applying it twice undoes it.
    fn apply_mask(&mut self, mask: u8) {
        for y in 0..self.size {
            for x in 0..self.size {
                if !self.function[y * self.size + x] && mask_bit(mask, x, y) {
                    self.modules[y * self.size + x] ^= true;
                }
            }
        }
    }

    /// The specification's penalty: runs, 2 × 2 blocks, finder-like patterns, imbalance.
    fn penalty(&self) -> usize {
        let size = self.size;
        let at = |x: usize, y: usize| self.modules[y * size + x];
        let mut score = 0;
        for transpose in [false, true] {
            for a in 0..size {
                let line: Vec<bool> = (0..size).map(|b| if transpose { at(a, b) } else { at(b, a) }).collect();
                let mut run = 1;
                for b in 1..=size {
                    if b < size && line[b] == line[b - 1] {
                        run += 1;
                    } else {
                        if run >= 5 {
                            score += 3 + (run - 5);
                        }
                        run = 1;
                    }
                }
                const FINDER: [bool; 11] = [true, false, true, true, true, false, true, false, false, false, false];
                for w in line.windows(11) {
                    if w == FINDER || w.iter().rev().copied().eq(FINDER) {
                        score += 40;
                    }
                }
            }
        }
        for y in 0..size - 1 {
            for x in 0..size - 1 {
                let c = at(x, y);
                if c == at(x + 1, y) && c == at(x, y + 1) && c == at(x + 1, y + 1) {
                    score += 3;
                }
            }
        }
        let dark = self.modules.iter().filter(|&&m| m).count();
        let total = size * size;
        let off = (dark * 20).abs_diff(total * 10);
        score + off.div_ceil(total).saturating_sub(1) * 10
    }
}

fn mask_bit(mask: u8, x: usize, y: usize) -> bool {
    match mask {
        0 => (x + y).is_multiple_of(2),
        1 => y.is_multiple_of(2),
        2 => x.is_multiple_of(3),
        3 => (x + y).is_multiple_of(3),
        4 => (x / 3 + y / 2).is_multiple_of(2),
        5 => x * y % 2 + x * y % 3 == 0,
        6 => (x * y % 2 + x * y % 3).is_multiple_of(2),
        _ => ((x + y) % 2 + x * y % 3).is_multiple_of(2),
    }
}

/// The 15-bit format word: level and mask, BCH(15,5), XORed with 101010000010010.
fn format_word(ecc: Ecc, mask: u8) -> u32 {
    let data = (ecc.format_bits() << 3) | u32::from(mask);
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ ((rem >> 9) * 0x537);
    }
    ((data << 10) | (rem & 0x3FF)) ^ 0x5412
}

/// The 18-bit version word, BCH(18,6).
fn version_word(version: usize) -> u32 {
    let mut rem = version as u32;
    for _ in 0..12 {
        rem = (rem << 1) ^ ((rem >> 11) * 0x1F25);
    }
    ((version as u32) << 12) | (rem & 0xFFF)
}

/// The centres of the alignment patterns along each axis.
fn alignment_positions(version: usize) -> Vec<usize> {
    if version == 1 {
        return Vec::new();
    }
    let count = version / 7 + 2;
    let size = version * 4 + 17;
    let step = (version * 4 + count * 2 + 1) / (count * 2 - 2) * 2;
    let mut out: Vec<usize> = (0..count - 1).map(|i| size - 7 - i * step).collect();
    out.push(6);
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn galois_field_and_generator_are_the_specifications() {
        assert_eq!(gf_mul(0x80, 0x02), 0x1D, "x⁸ reduces by 0x11D");
        assert_eq!(gf_mul(0x53, 0xCA), 0x8F);
        // The degree-7 generator polynomial of ISO 18004 Annex A: α⁰ α⁸⁷ α²²⁹ α¹⁴⁶ α¹⁴⁹ α²³⁸ α¹⁰² α²¹.
        assert_eq!(rs_divisor(7), vec![0x7F, 0x7A, 0x9A, 0xA4, 0x0B, 0x44, 0x75]);
    }

    /// The worked example of the specification (version 1-M, "01234567"): its data codewords give
    /// these error-correction codewords.
    #[test]
    fn reed_solomon_matches_the_worked_example() {
        let data = [0x10, 0x20, 0x0C, 0x56, 0x61, 0x80, 0xEC, 0x11, 0xEC, 0x11, 0xEC, 0x11, 0xEC, 0x11, 0xEC, 0x11];
        assert_eq!(rs_remainder(&data, &rs_divisor(10)), vec![0xA5, 0x24, 0xD4, 0xC1, 0xED, 0x36, 0xC7, 0x87, 0x2C, 0x55]);
    }

    #[test]
    fn format_and_version_words_are_the_specifications() {
        // Annex C: level M, mask 5 → 100000011001110; Annex D: version 7 → 000111110010010100.
        assert_eq!(format_word(Ecc::Medium, 5), 0b100000011001110);
        assert_eq!(version_word(7), 0b000111110010010100);
        assert_eq!(alignment_positions(2), vec![6, 18]);
        assert_eq!(alignment_positions(7), vec![6, 22, 38]);
        assert_eq!(alignment_positions(10), vec![6, 28, 50]);
        // Data codewords: 16 (v1-M), 216 (v10-M, 213 bytes once the mode and count are in).
        assert_eq!(data_codewords(1, Ecc::Medium), 16);
        assert_eq!(data_codewords(10, Ecc::Medium), 216);
        assert_eq!(data_codewords(5, Ecc::Quartile), 62);
    }

    /// Reads a code back the way a scanner does (format, unmask, zigzag, de-interleave, check
    /// every block's syndromes, then the bytes).
    fn read_back(qr: &QrCode) -> String {
        let size = qr.size;
        // Format information, first copy.
        let mut word = 0u32;
        let positions: Vec<(usize, usize)> =
            (0..=5).map(|i| (8, i)).chain([(8, 7), (8, 8), (7, 8)]).chain((9..15).map(|i| (14 - i, 8))).collect();
        for (i, &(x, y)) in positions.iter().enumerate() {
            word |= u32::from(qr.dark(x, y)) << i;
        }
        let (ecc, mask) = [Ecc::Low, Ecc::Medium, Ecc::Quartile, Ecc::High]
            .into_iter()
            .flat_map(|e| (0..8).map(move |m| (e, m)))
            .find(|&(e, m)| format_word(e, m) == word)
            .expect("a valid format word");
        assert_eq!((ecc, mask), (qr.ecc, qr.mask));
        // Second copy agrees.
        let mut second = 0u32;
        for i in 0..8 {
            second |= u32::from(qr.dark(size - 1 - i, 8)) << i;
        }
        for i in 8..15 {
            second |= u32::from(qr.dark(8, size - 15 + i)) << i;
        }
        assert_eq!(second, word);
        // The function modules, as a scanner knows them from the version.
        let mut template = Builder::new(qr.version);
        template.function_patterns(ecc);
        let mut bits = Vec::new();
        let mut right = size as i32 - 1;
        while right >= 1 {
            if right == 6 {
                right = 5;
            }
            for vert in 0..size {
                for j in 0..2 {
                    let x = (right - j) as usize;
                    let y = if (right + 1) & 2 == 0 { size - 1 - vert } else { vert };
                    if !template.function[y * size + x] {
                        bits.push(qr.dark(x, y) ^ mask_bit(mask, x, y));
                    }
                }
            }
            right -= 2;
        }
        let raw = raw_data_modules(qr.version) / 8;
        let bytes: Vec<u8> = bits.chunks(8).take(raw).map(|c| c.iter().fold(0u8, |b, &v| (b << 1) | u8::from(v))).collect();
        let blocks = BLOCKS[ecc.index()][qr.version];
        let ecc_len = ECC_PER_BLOCK[ecc.index()][qr.version];
        let short_blocks = blocks - raw % blocks;
        let short_len = raw / blocks;
        let mut split: Vec<Vec<u8>> = (0..blocks).map(|_| Vec::new()).collect();
        let mut it = bytes.iter();
        for i in 0..short_len + 1 {
            for (j, block) in split.iter_mut().enumerate() {
                if i == short_len - ecc_len && j < short_blocks {
                    continue;
                }
                block.push(*it.next().unwrap());
            }
        }
        let mut data = Vec::new();
        for block in &split {
            // A codeword polynomial has no remainder against the generator.
            let (d, e) = block.split_at(block.len() - ecc_len);
            assert_eq!(rs_remainder(d, &rs_divisor(ecc_len)), e, "block syndromes");
            data.extend_from_slice(d);
        }
        let bit = |i: usize| (data[i / 8] >> (7 - i % 8)) & 1;
        let num = |from: usize, n: usize| (from..from + n).fold(0usize, |v, i| (v << 1) | bit(i) as usize);
        assert_eq!(num(0, 4), 0b0100, "byte mode");
        let count = num(4, count_bits(qr.version));
        let start = 4 + count_bits(qr.version);
        String::from_utf8((0..count).map(|i| num(start + i * 8, 8) as u8).collect()).unwrap()
    }

    #[test]
    fn codes_read_back_to_their_text_at_every_size() {
        for text in [
            "rtmp://192.168.1.20:1935/live/mirror",
            "rtmp://10.0.0.5:1935/live",
            "x",
            "rtmp://172.20.10.2:65535/live/abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-_abcdefghijklmnopqrstuvwxyz0123456789",
        ] {
            for ecc in [Ecc::Low, Ecc::Medium, Ecc::Quartile, Ecc::High] {
                let Some(qr) = QrCode::encode(text, ecc) else {
                    assert!(text.len() > 100, "{text} fits at {ecc:?}");
                    continue;
                };
                assert_eq!(qr.size, qr.version * 4 + 17);
                assert!(qr.ecc >= ecc);
                assert_eq!(read_back(&qr), text, "v{} {:?} mask {}", qr.version, qr.ecc, qr.mask);
            }
        }
    }

    #[test]
    fn finders_timing_and_the_dark_module_are_in_place() {
        let qr = QrCode::encode("rtmp://192.168.1.20:1935/live/mirror", Ecc::Medium).unwrap();
        let s = qr.size;
        for (ox, oy) in [(0, 0), (s - 7, 0), (0, s - 7)] {
            for d in 0..7 {
                assert!(qr.dark(ox + d, oy) && qr.dark(ox, oy + d) && qr.dark(ox + 6, oy + d) && qr.dark(ox + d, oy + 6), "finder ring");
            }
            assert!(!qr.dark(ox + 1, oy + 1) && qr.dark(ox + 3, oy + 3), "finder inside");
        }
        for i in 8..s - 8 {
            assert_eq!(qr.dark(i, 6), i % 2 == 0, "timing row");
            assert_eq!(qr.dark(6, i), i % 2 == 0, "timing column");
        }
        assert!(qr.dark(8, s - 8), "the dark module");
        assert!(!qr.dark(s, 0) && !qr.dark(0, s), "outside is the quiet zone");
    }

    /// Writes codes as PNG files into `LIVOX_QR_DIR`, to be read by an outside decoder
    /// (OpenCV's, say): `LIVOX_QR_DIR=… cargo test qr_pngs -- --ignored`.
    #[test]
    #[ignore = "writes files for an outside QR decoder"]
    fn qr_pngs_for_an_outside_decoder() {
        let dir = std::path::PathBuf::from(std::env::var("LIVOX_QR_DIR").expect("LIVOX_QR_DIR"));
        let texts = ["rtmp://192.168.1.20:1935/live/mirror", "rtmp://172.20.10.2:1935/live/Ab3xQ9", &format!("rtmp://10.0.0.5:1935/live/{}", "k".repeat(150))];
        for (n, text) in texts.iter().enumerate() {
            for ecc in [Ecc::Low, Ecc::Medium, Ecc::Quartile, Ecc::High] {
                let Some(qr) = QrCode::encode(text, ecc) else { continue };
                let (scale, quiet) = (8, 4);
                let side = (qr.size + 2 * quiet) * scale;
                let pixels: Vec<u8> = (0..side * side)
                    .map(|i| {
                        let (x, y) = ((i % side) / scale, (i / side) / scale);
                        let dark = x >= quiet && y >= quiet && qr.dark(x - quiet, y - quiet);
                        if dark { 0 } else { 255 }
                    })
                    .collect();
                let file = std::fs::File::create(dir.join(format!("qr{n}-{ecc:?}-v{}-m{}.png", qr.version, qr.mask))).unwrap();
                let mut png = png::Encoder::new(std::io::BufWriter::new(file), side as u32, side as u32);
                png.set_color(png::ColorType::Grayscale);
                png.write_header().unwrap().write_image_data(&pixels).unwrap();
                std::fs::write(dir.join(format!("qr{n}-{ecc:?}-v{}-m{}.txt", qr.version, qr.mask)), text).unwrap();
            }
        }
    }

    #[test]
    fn too_long_a_text_does_not_fit() {
        assert!(QrCode::encode(&"a".repeat(272), Ecc::Low).is_none());
        assert!(QrCode::encode(&"a".repeat(271), Ecc::Low).is_some_and(|q| q.version == 10));
        assert!(QrCode::encode(&"a".repeat(214), Ecc::Medium).is_none(), "M holds 213 bytes");
        assert!(QrCode::encode(&"a".repeat(213), Ecc::Medium).is_some_and(|q| (q.version, q.ecc) == (10, Ecc::Medium)));
    }
}
