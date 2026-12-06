use std::collections::BTreeMap;
use std::time::Duration;

use dice::Counts;
use lexicon::{Lexicon, WordId};

pub mod reference;
mod search;

/// Per-rack search limits. Exceeding either sets `capped`.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub max_nodes: u64,
    pub max_time: Option<Duration>,
}

impl Budget {
    pub const UNLIMITED: Budget = Budget { max_nodes: u64::MAX, max_time: None };
}

/// Every solution found for a rack.
pub struct Listing {
    /// Sorted by key; the string is the render of the first grid found for it.
    pub solutions: Vec<(Vec<WordId>, String)>,
    pub capped: bool,
    pub nodes: u64,
}

/// Solve `rack` and keep one grid per solution key.
pub fn list_solutions(lex: &Lexicon, rack: &Counts, budget: &Budget) -> Listing {
    let mut found = BTreeMap::new();
    let out = search::search(lex, rack, budget, &mut |key, grid| {
        found.insert(key.to_vec(), grid.render());
    });
    Listing { solutions: found.into_iter().collect(), capped: out.capped, nodes: out.nodes }
}

/// The words of a solution key, joined by single spaces.
pub fn key_text(lex: &Lexicon, key: &[WordId]) -> String {
    key.iter()
        .map(|&id| lex.words[id as usize].text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}
