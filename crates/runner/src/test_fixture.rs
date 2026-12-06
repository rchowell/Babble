//! Shared test fixture: a tiny lexicon and three racks.

use dice::{RackEntry, RackId};
use lexicon::Lexicon;

/// The lexicon `DOG GOD LUTZ ROOMFUL` and three racks sorted by id.
pub(crate) fn fixture() -> (Lexicon, Vec<RackEntry>) {
    let lex = Lexicon::from_words(&["DOG", "GOD", "LUTZ", "ROOMFUL"]);
    let mut racks: Vec<RackEntry> = [("AABBBCDDFHHI", 32), ("DFGLLMOORTUZ", 160), ("ORRTTUVWWYYZ", 32)]
        .iter()
        .map(|&(s, weight)| RackEntry { id: RackId::parse(s).unwrap(), weight })
        .collect();
    racks.sort_by_key(|e| e.id);
    (lex, racks)
}
