//! Alphabet, dice table, rack identifiers and exhaustive rack enumeration.

use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};
use std::fmt;

pub const ALPHABET: &[u8; 25] = b"ABCDEFGHIJKLMNOPRSTUVWXYZ";
/// Index into [`ALPHABET`], 0..25.
pub type Letter = u8;
pub type Counts = [u8; 25];

/// The twelve dice (BABBLE.md section 3), die 1 first.
pub const DICE: [&[u8; 6]; 12] = [
    b"MMLLBY", b"VFGKPP", b"HHNNRR", b"DFRLLW", b"RRDLGG", b"XKBSZN",
    b"WHHTTP", b"CCBTJD", b"CCMTTS", b"OIINNY", b"AEIOUU", b"AAEEOO",
];

/// Letter index for an uppercase ASCII byte; `None` for Q and non-letters.
pub fn letter(b: u8) -> Option<Letter> {
    ALPHABET.iter().position(|&a| a == b).map(|i| i as Letter)
}

pub fn counts_of(letters: &[Letter]) -> Counts {
    let mut c = [0u8; 25];
    for &l in letters {
        c[l as usize] += 1;
    }
    c
}

/// Case-insensitive; the error names the first offending character.
pub fn counts_from_str(s: &str) -> Result<Counts, String> {
    let mut c = [0u8; 25];
    for ch in s.chars() {
        let up = ch.to_ascii_uppercase();
        match u8::try_from(up).ok().and_then(letter) {
            Some(l) => c[l as usize] += 1,
            None => return Err(format!("invalid character {ch:?}: letters A-Z except Q only")),
        }
    }
    Ok(c)
}

pub fn is_subset(a: &Counts, b: &Counts) -> bool {
    a.iter().zip(b).all(|(x, y)| x <= y)
}

pub fn total(c: &Counts) -> u32 {
    c.iter().map(|&n| n as u32).sum()
}

/// Number of vowels (A E I O U).
pub fn vowels(c: &Counts) -> u8 {
    b"AEIOU".iter().map(|&v| c[letter(v).unwrap() as usize]).sum()
}

/// Number of dice carrying each letter.
pub fn letter_max() -> Counts {
    let mut m = [0u8; 25];
    for die in DICE {
        let mut faces = die.to_vec();
        faces.sort();
        faces.dedup();
        for f in faces {
            m[letter(f).unwrap() as usize] += 1;
        }
    }
    m
}

/// SHA-256 hex of the 12 face strings, each followed by a newline.
pub fn dice_hash() -> String {
    let mut h = Sha256::new();
    for die in DICE {
        h.update(die);
        h.update(b"\n");
    }
    hex::encode(h.finalize())
}

/// A 12-letter rack: sorted letter indices, 5 bits each, first letter in bits 55-59.
/// Numeric order equals alphabetical order of the rack strings.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct RackId(pub u64);

impl RackId {
    pub fn from_counts(c: &Counts) -> RackId {
        let mut id = 0u64;
        let mut pos = 0;
        for (l, &n) in c.iter().enumerate() {
            for _ in 0..n {
                id |= (l as u64) << (55 - 5 * pos);
                pos += 1;
            }
        }
        debug_assert_eq!(pos, 12);
        RackId(id)
    }

    pub fn counts(self) -> Counts {
        let mut c = [0u8; 25];
        for pos in 0..12 {
            c[((self.0 >> (55 - 5 * pos)) & 31) as usize] += 1;
        }
        c
    }

    /// `None` unless `s` is exactly 12 valid letters (case-insensitive).
    pub fn parse(s: &str) -> Option<RackId> {
        let c = counts_from_str(s).ok()?;
        (total(&c) == 12).then(|| RackId::from_counts(&c))
    }
}

impl fmt::Display for RackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for pos in 0..12 {
            let l = ((self.0 >> (55 - 5 * pos)) & 31) as usize;
            write!(f, "{}", ALPHABET[l] as char)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RackEntry {
    pub id: RackId,
    /// Number of ordered dice outcomes producing this rack.
    pub weight: u32,
}

/// Every distinct rack with its weight, sorted by id, plus the number of
/// distinct partial states after each die.
pub fn enumerate_racks() -> (Vec<RackEntry>, Vec<usize>) {
    // Partial rack: 25 two-bit counters (letter i at bits 2i..2i+2); no letter exceeds 3.
    let mut states: FxHashMap<u64, u64> = FxHashMap::default();
    states.insert(0, 1);
    let mut sizes = Vec::with_capacity(DICE.len());
    for die in DICE {
        let mut faces: Vec<(u8, u64)> = Vec::new();
        for &f in die {
            let l = letter(f).unwrap();
            match faces.iter_mut().find(|(x, _)| *x == l) {
                Some((_, m)) => *m += 1,
                None => faces.push((l, 1)),
            }
        }
        let mut next: FxHashMap<u64, u64> = FxHashMap::default();
        next.reserve(states.len() * 3);
        for (&key, &w) in &states {
            for &(l, m) in &faces {
                *next.entry(key + (1u64 << (2 * l))).or_insert(0) += w * m;
            }
        }
        states = next;
        sizes.push(states.len());
    }
    let mut racks: Vec<RackEntry> = states
        .into_iter()
        .map(|(key, w)| {
            let mut c = [0u8; 25];
            for (l, n) in c.iter_mut().enumerate() {
                *n = ((key >> (2 * l)) & 3) as u8;
            }
            RackEntry { id: RackId::from_counts(&c), weight: w as u32 }
        })
        .collect();
    racks.sort_by_key(|r| r.id);
    (racks, sizes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test] fn letter_maxima_match_spec() {
        let s: Vec<String> = ALPHABET.iter().zip(letter_max()).map(|(b, n)| format!("{}{n}", *b as char)).collect();
        assert_eq!(s.join(" "), "A2 B3 C2 D3 E2 F2 G2 H2 I2 J1 K2 L3 M2 N3 O3 P2 R3 S2 T3 U1 V1 W2 X1 Y2 Z1");
    }
    #[test] fn rack_id_layout() {
        let id = RackId::parse("dfgllmoortuz").unwrap();
        assert_eq!(id.0, 113_939_482_778_552_952);
        assert_eq!(id.to_string(), "DFGLLMOORTUZ");
        assert_eq!(RackId::from_counts(&id.counts()), id);
        assert!(RackId::parse("AABBBCDDFHHI").unwrap() < id);
        assert!(RackId::parse("QABBBCDDFHHI").is_none() && RackId::parse("ABC").is_none());
    }
    #[test] fn counts_from_str_rejects_bad_input() {
        assert_eq!(counts_from_str("Cat"), counts_from_str("ACT"));
        assert!(counts_from_str("QAT").unwrap_err().contains('Q'));
        assert!(counts_from_str("CA7").unwrap_err().contains('7'));
    }
    #[test] fn dice_hash_is_pinned() {
        assert_eq!(dice_hash(), "9d8ea16d8e4a0c0abc7cd5332f46a25b185e01faed8a867fa2f5c207ffa7c44e");
    }
    #[test] fn enumeration_matches_spec() {
        let (racks, sizes) = enumerate_racks();
        assert_eq!(sizes, [4, 20, 60, 300, 984, 5_821, 22_001, 103_867, 361_535, 1_407_087, 6_673_900, 15_800_439]);
        assert_eq!(racks.iter().map(|r| r.weight as u64).sum::<u64>(), 6u64.pow(12));
        assert!(racks.windows(2).all(|w| w[0].id < w[1].id));
        let weight = |s: &str| racks[racks.binary_search_by_key(&RackId::parse(s).unwrap(), |r| r.id).unwrap()].weight;
        assert_eq!((weight("DFGLLMOORTUZ"), weight("ABCHILLNOPRT")), (160, 7_360));
        assert_eq!(racks.iter().map(|r| r.weight).min(), Some(4));
        assert_eq!((racks[0].id.to_string(), racks[0].weight), ("AABBBCDDFHHI".to_string(), 32));
        assert_eq!(racks[racks.len() - 1].id.to_string(), "ORRTTUVWWYYZ");
        let two = racks.iter().filter(|r| vowels(&r.id.counts()) == 2).count();
        assert_eq!((two, racks.len() - two), (8_208_204, 7_592_235));
        let combos: u64 = DICE.iter().map(|d| { let mut f = d.to_vec(); f.sort(); f.dedup(); f.len() as u64 }).product();
        assert_eq!(combos, 34_560_000);
    }
}
