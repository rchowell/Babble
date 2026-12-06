use std::collections::BTreeMap;
use std::time::Duration;

use dice::Counts;
use lexicon::{Lexicon, N_BUCKETS, WordId};

pub mod reference;
mod search;
mod stats;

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

/// The features of one rack (one output row).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RackResult {
    /// Distinct solution keys found (a partial count when `capped`).
    pub n_solutions: u64,
    pub capped: bool,
    /// Fewest / most words in any solution; 0 when unsolvable.
    pub min_words: u8,
    pub max_words: u8,
    /// Smallest, over solutions, of the longest word; 0 when unsolvable.
    pub longest_word_min: u8,
    /// Smallest solution rarity (largest word rank in it); UNRANKED when
    /// unsolvable or when the best solution needs an unranked word.
    pub best_rarity: u32,
    pub best_solution: Option<String>,
    pub best_grid: Option<String>,
    pub rarity_hist: [u64; N_BUCKETS],
    pub search_nodes: u64,
    pub cand_us: u64,
    pub search_us: u64,
}

/// Solve `rack` and aggregate its features.
pub fn solve_rack(lex: &Lexicon, rack: &Counts, budget: &Budget) -> RackResult {
    let mut stats = stats::Stats::new();
    let out = search::search(lex, rack, budget, &mut |key, grid| stats.add(lex, key, grid));
    stats.finish(&out)
}
