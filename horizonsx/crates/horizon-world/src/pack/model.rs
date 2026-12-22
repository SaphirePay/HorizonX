//! A binary arithmetic coder and the bit predictor in front of it: several
//! guesses, each from its own view of what came before, mixed by weights that
//! learn as they go. Integers only, so every machine unpacks the same bits.
//! The numbers here are part of the file format: a change needs a new version.
use std::sync::OnceLock;

/// Coding and decoding share one walk over the data: `code` takes the bit to
/// write (ignored when reading) and returns the bit that was coded.
pub trait Coder {
    fn code(&mut self, bit: bool, p: u32) -> bool;
}

pub struct Encoder {
    low: u32,
    high: u32,
    out: Vec<u8>,
}
impl Encoder {
    pub fn new() -> Self {
        Self {
            low: 0,
            high: u32::MAX,
            out: Vec::new(),
        }
    }
    pub fn finish(mut self) -> Vec<u8> {
        self.out.extend_from_slice(&self.high.to_be_bytes());
        self.out
    }
}
/// Where the range splits for `p` = the chance of a set bit, of 65,536.
#[inline]
fn split(low: u32, high: u32, p: u32) -> u32 {
    low + ((u64::from(high - low) * u64::from(p)) >> 16) as u32
}
impl Coder for Encoder {
    #[inline]
    fn code(&mut self, bit: bool, p: u32) -> bool {
        let middle = split(self.low, self.high, p);
        if bit {
            self.high = middle;
        } else {
            self.low = middle + 1;
        }
        while (self.low ^ self.high) >> 24 == 0 {
            self.out.push((self.high >> 24) as u8);
            self.low <<= 8;
            self.high = self.high << 8 | 255;
        }
        bit
    }
}

pub struct Decoder<'a> {
    low: u32,
    high: u32,
    value: u32,
    data: std::slice::Iter<'a, u8>,
}
impl<'a> Decoder<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        let mut decoder = Self {
            low: 0,
            high: u32::MAX,
            value: 0,
            data: data.iter(),
        };
        for _ in 0..4 {
            decoder.shift();
        }
        decoder
    }
    fn shift(&mut self) {
        self.value = self.value << 8 | u32::from(self.data.next().copied().unwrap_or(0));
    }
}
impl Coder for Decoder<'_> {
    #[inline]
    fn code(&mut self, _: bool, p: u32) -> bool {
        let middle = split(self.low, self.high, p);
        let bit = self.value <= middle;
        if bit {
            self.high = middle;
        } else {
            self.low = middle + 1;
        }
        while (self.low ^ self.high) >> 24 == 0 {
            self.low <<= 8;
            self.high = self.high << 8 | 255;
            self.shift();
        }
        bit
    }
}

struct Tables {
    /// ln(p / (1 - p)) by the top 12 bits of p, in 256ths.
    stretch: [i16; 4096],
    /// Its inverse, for -2048..2048, of 65,536.
    squash: [u16; 4096],
    /// How far a guess moves to the bit seen, by how often it was asked.
    rate: [u16; 32],
}
fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        const KNOTS: [i32; 33] = [
            1, 2, 3, 6, 10, 16, 27, 45, 73, 120, 194, 310, 488, 747, 1101, 1546, 2047, 2549, 2994,
            3348, 3607, 3785, 3901, 3975, 4022, 4050, 4068, 4079, 4085, 4089, 4092, 4093, 4094,
        ];
        let squash = std::array::from_fn(|i| {
            let (knot, part) = (i >> 7, (i & 127) as i32);
            let value = KNOTS[knot] * (128 - part) + KNOTS[knot + 1] * part;
            ((value * 16 + 64) >> 7).clamp(16, 65_520) as u16
        });
        let mut stretch = [2047; 4096];
        let mut next = 0;
        for (x, &p) in squash.iter().enumerate() {
            while next <= usize::from(p) >> 4 {
                stretch[next] = x as i16 - 2048;
                next += 1;
            }
        }
        let rate = std::array::from_fn(|n| match n {
            0 => 32_768,
            n => (65_536 / (n as u32 * 2 + 3) * 2) as u16,
        });
        Tables {
            stretch,
            squash,
            rate,
        }
    })
}

#[derive(Clone, Copy)]
struct Guess {
    p: u16,
    seen: u8,
    check: u8,
}
const FRESH: Guess = Guess {
    p: 32_768,
    seen: 0,
    check: 0,
};

/// Predicts one bit from `N` contexts.
#[derive(Clone)]
pub struct Model<const N: usize> {
    guesses: Vec<Guess>,
    weights: Vec<[i32; N]>,
    /// The mixed chance corrected by what came of it before.
    corrections: Vec<[u16; 33]>,
    tables: &'static Tables,
}
impl<const N: usize> Model<N> {
    /// `1 << bits` guesses shared by the contexts, and `sets` mixers.
    pub fn new(bits: u32, sets: usize) -> Self {
        let tables = tables();
        Self {
            guesses: vec![FRESH; 1 << bits],
            weights: vec![[(131_072 / N as i32).min(65_536) / 2; N]; sets],
            corrections: vec![std::array::from_fn(|i| tables.squash[(i * 128).min(4095)]); sets],
            tables,
        }
    }
    #[inline]
    pub fn code(&mut self, c: &mut impl Coder, bit: bool, contexts: &[u32; N], set: usize) -> bool {
        const TRUST: [i32; 6] = [0, 10, 13, 14, 15, 16];
        let mask = self.guesses.len() - 1;
        let mut slots = [0; N];
        let mut votes = [0; N];
        for i in 0..N {
            let h = contexts[i].wrapping_mul(0x9E37_79B1) ^ (i as u32).wrapping_mul(0x85EB_CA6B);
            let h = (h ^ h >> 15).wrapping_mul(0xC2B2_AE35);
            let check = (h >> 24) as u8 ^ h as u8;
            slots[i] = (h >> 3) as usize & mask;
            let guess = &mut self.guesses[slots[i]];
            if guess.check != check {
                *guess = Guess { check, ..FRESH };
            }
            let trust = TRUST[usize::from(guess.seen).min(5)];
            votes[i] = (i32::from(self.tables.stretch[usize::from(guess.p) >> 4]) * trust) >> 4;
        }
        let weights = &mut self.weights[set];
        let sum: i32 = (0..N).map(|i| (weights[i] >> 4) * votes[i]).sum();
        let x = ((sum >> 12).clamp(-2047, 2047) + 2048) as usize;
        let mixed = i32::from(self.tables.squash[x]);
        let (knot, part) = (x >> 7, (x & 127) as i32);
        let correction = &mut self.corrections[set];
        let corrected = (i32::from(correction[knot]) * (128 - part)
            + i32::from(correction[knot + 1]) * part)
            >> 7;
        let bit = c.code(bit, ((mixed + corrected) / 2).clamp(24, 65_512) as u32);

        let target = if bit { 65_535 } else { 0 };
        let near = &mut correction[knot + usize::from(part >= 64)];
        *near = (i32::from(*near) + ((target - i32::from(*near)) >> 6)) as u16;
        let error = (target - mixed) >> 4;
        for i in 0..N {
            weights[i] =
                (weights[i] + ((votes[i] * error + 0x2000) >> 14)).clamp(-(1 << 20), 1 << 20);
        }
        for slot in slots {
            let guess = &mut self.guesses[slot];
            let p = i32::from(guess.p);
            let step = (i64::from(target - p)
                * i64::from(self.tables.rate[usize::from(guess.seen)]))
                >> 16;
            guess.p = (p + step as i32).clamp(32, 65_503) as u16;
            guess.seen = (guess.seen + 1).min(30);
        }
        bit
    }
}

/// Mix the parts of a context into one number.
#[inline]
pub fn hash<const N: usize>(parts: [u32; N]) -> u32 {
    let mut h = 0x811C_9DC5u32;
    for part in parts {
        h = (h ^ part).wrapping_mul(0x0100_0193).rotate_left(11) ^ part.wrapping_mul(0x9E37_79B1);
    }
    h
}

/// Numbers of up to 16 bits under two contexts.
pub struct Symbols(Model<3>);
impl Symbols {
    pub fn new(bits: u32) -> Self {
        Self(Model::new(bits, 1))
    }
    pub fn code(&mut self, c: &mut impl Coder, value: u16, width: u32, a: u32, b: u32) -> u16 {
        let mut node = 1u32;
        for i in (0..width).rev() {
            let contexts = [node, hash([node, a, 1]), hash([node, b, 2])];
            node = node << 1 | u32::from(self.0.code(c, value >> i & 1 != 0, &contexts, 0));
        }
        (node - (1 << width)) as u16
    }
}

/// Bytes after the bytes before them: the parts of a chunk with no shape of
/// their own. It starts out having read `sample.bin`, so the first chunk
/// already knows the names chunks are full of.
#[derive(Clone)]
pub struct Bytes {
    model: Model<7>,
    /// The last eight bytes, the latest lowest.
    recent: u64,
    history: Vec<u8>,
    /// Where the longest repeat of the recent bytes went on, and its length.
    repeat: usize,
    length: usize,
    last_seen: Vec<u32>,
}
const SEEN_BITS: u32 = 14;
impl Bytes {
    fn untaught() -> Self {
        Self {
            model: Model::new(18, 16),
            recent: 0,
            history: Vec::new(),
            repeat: 0,
            length: 0,
            last_seen: vec![0; 1 << SEEN_BITS],
        }
    }
    pub fn new() -> Self {
        struct Nowhere;
        impl Coder for Nowhere {
            fn code(&mut self, bit: bool, _: u32) -> bool {
                bit
            }
        }
        static TAUGHT: OnceLock<Bytes> = OnceLock::new();
        TAUGHT
            .get_or_init(|| {
                let mut bytes = Self::untaught();
                for &b in include_bytes!("sample.bin") {
                    bytes.code(&mut Nowhere, b);
                }
                bytes
            })
            .clone()
    }
    pub fn code(&mut self, c: &mut impl Coder, value: u8) -> u8 {
        let r = self.recent;
        let expected = (self.length > 0).then(|| u32::from(self.history[self.repeat]) | 256);
        let contexts: [u32; 6] = [
            0,
            hash([r as u32 & 0xff, 1]),
            hash([r as u32 & 0xffff, 2]),
            hash([r as u32 & 0xff_ffff, 3]),
            hash([r as u32, 4]),
            hash([r as u32, (r >> 32) as u32 & 0xffff, 6]),
        ];
        let mut node = 1u32;
        for i in (0..8).rev() {
            // The repeat's next bit, while the byte so far agrees with it.
            let next = expected
                .filter(|e| e >> (i + 1) == node)
                .map(|e| e >> i & 1);
            let length = self.length.min(15) as u32;
            let mut all = [0; 7];
            for (slot, context) in all.iter_mut().zip(contexts) {
                *slot = context.wrapping_add(node.wrapping_mul(0x5851_F42D));
            }
            all[6] = next.map_or(0, |bit| hash([bit, length, 7]));
            let set = if next.is_some() { length as usize } else { 0 };
            node = node << 1 | u32::from(self.model.code(c, value >> i & 1 != 0, &all, set));
        }
        let value = node as u8;
        if self.length > 0 && self.history[self.repeat] == value {
            self.length += 1;
            self.repeat += 1;
        } else {
            self.length = 0;
        }
        self.history.push(value);
        self.recent = r << 8 | u64::from(value);
        if self.history.len() >= 5 {
            let h = hash([self.recent as u32, (self.recent >> 32) as u32 & 0xff]);
            let seen = &mut self.last_seen[(h >> (32 - SEEN_BITS)) as usize];
            if self.length == 0 && *seen > 0 {
                self.repeat = *seen as usize;
                self.length = 1;
            }
            *seen = self.history.len() as u32;
        }
        value
    }
    pub fn number(&mut self, c: &mut impl Coder, value: u32) -> u32 {
        let (mut left, mut result) = (value, 0);
        for shift in (0..32).step_by(7) {
            let more = if left > 127 { 128 } else { 0 };
            let b = self.code(c, left as u8 & 127 | more);
            result |= u32::from(b & 127) << shift;
            left >>= 7;
            if b & 128 == 0 {
                break;
            }
        }
        result
    }
    pub fn signed(&mut self, c: &mut impl Coder, value: i32) -> i32 {
        let folded = self.number(c, (value << 1 ^ value >> 31) as u32);
        (folded >> 1) as i32 ^ -((folded & 1) as i32)
    }
    /// The length of a list that may not be there; `None` for one too long to be true.
    pub fn length(&mut self, c: &mut impl Coder, length: Option<usize>) -> Option<Option<usize>> {
        let n = self.number(c, length.map_or(0, |n| n as u32 + 1)) as usize;
        (n <= 1 << 24).then(|| n.checked_sub(1))
    }
    /// `value` when packing; the bytes read when unpacking, of any length up
    /// to `limit`.
    pub fn slice(&mut self, c: &mut impl Coder, value: &[u8], limit: usize) -> Option<Vec<u8>> {
        let length = self.number(c, value.len() as u32) as usize;
        (length <= limit).then(|| {
            (0..length)
                .map(|i| self.code(c, value.get(i).copied().unwrap_or(0)))
                .collect()
        })
    }
}
