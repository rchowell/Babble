//! Per-rack feature aggregation over distinct solution keys.

use grid::Grid;
use lexicon::{Lexicon, UNRANKED, WordId, bucket};

use crate::search::Outcome;
use crate::{RackResult, key_text};

pub(crate) struct Stats {
    r: RackResult,
    best_key: Vec<WordId>,
}

impl Stats {
    pub fn new() -> Stats {
        Stats { r: RackResult { best_rarity: UNRANKED, ..RackResult::default() }, best_key: Vec::new() }
    }

    /// Record one distinct solution key (called once per key).
    pub fn add(&mut self, lex: &Lexicon, key: &[WordId], grid: &Grid) {
        let r = &mut self.r;
        let words = key.len() as u8;
        let rarity = key.iter().map(|&id| lex.words[id as usize].rank).max().unwrap_or(0);
        let longest = key.iter().map(|&id| lex.words[id as usize].text.len()).max().unwrap_or(0) as u8;
        if r.n_solutions == 0 {
            r.min_words = words;
            r.max_words = words;
            r.longest_word_min = longest;
        } else {
            r.min_words = r.min_words.min(words);
            r.max_words = r.max_words.max(words);
            r.longest_word_min = r.longest_word_min.min(longest);
        }
        r.n_solutions += 1;
        r.rarity_hist[bucket(rarity)] += 1;
        if r.n_solutions == 1 || (rarity, key) < (r.best_rarity, self.best_key.as_slice()) {
            r.best_rarity = rarity;
            self.best_key = key.to_vec();
            r.best_solution = Some(key_text(lex, key));
            r.best_grid = Some(grid.render());
        }
    }

    pub fn finish(self, out: &Outcome) -> RackResult {
        let mut r = self.r;
        r.capped = out.capped;
        r.search_nodes = out.nodes;
        r.cand_us = out.cand_us;
        r.search_us = out.search_us;
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Budget, solve_rack};
    use dice::{Counts, counts_from_str};
    use lexicon::{N_BUCKETS, Ranks};

    fn ex(ranks: &[(&str, u32)]) -> (Lexicon, Counts) {
        let mut lex = Lexicon::from_words(&["DOG", "GOD", "LUTZ", "ROOMFUL"]);
        lex.attach_ranks(&Ranks::from_pairs(ranks)).unwrap();
        (lex, counts_from_str("DFGLLMOORTUZ").unwrap())
    }

    #[test]
    fn features_for_spec_example() {
        let (lex, rack) = ex(&[("DOG", 300), ("GOD", 500), ("LUTZ", 60_000), ("ROOMFUL", 40_000)]);
        let r = solve_rack(&lex, &rack, &Budget::UNLIMITED);
        assert_eq!((r.n_solutions, r.capped, r.min_words, r.max_words, r.longest_word_min), (2, false, 3, 3, 7));
        assert_eq!((r.best_rarity, r.best_solution.as_deref()), (60_000, Some("DOG LUTZ ROOMFUL")));
        let mut hist = [0; N_BUCKETS];
        hist[8] = 2;
        assert_eq!(r.rarity_hist, hist);
        let words = grid::validate(&Grid::parse(r.best_grid.as_deref().unwrap()).unwrap(), &rack, |l| {
            lex.lookup(l).is_some()
        });
        assert_eq!(words.unwrap().join(" "), "DOG LUTZ ROOMFUL");
    }

    #[test]
    fn rarity_beats_alphabetical_order() {
        let (lex, rack) = ex(&[("DOG", 5_000), ("GOD", 300), ("LUTZ", 200), ("ROOMFUL", 400)]);
        let r = solve_rack(&lex, &rack, &Budget::UNLIMITED);
        assert_eq!((r.best_rarity, r.best_solution.as_deref()), (400, Some("GOD LUTZ ROOMFUL")));
        let mut hist = [0; N_BUCKETS];
        hist[0] = 1;
        hist[3] = 1;
        assert_eq!(r.rarity_hist, hist);
    }

    #[test]
    fn unranked_word_goes_to_last_bucket() {
        let r = {
            let (lex, rack) = ex(&[("DOG", 300), ("GOD", 500), ("ROOMFUL", 400)]);
            solve_rack(&lex, &rack, &Budget::UNLIMITED)
        };
        assert_eq!((r.best_rarity, r.rarity_hist[10]), (UNRANKED, 2));
    }

    #[test]
    fn unsolvable_rack() {
        let r = solve_rack(&Lexicon::from_words(&["CAT"]), &counts_from_str("ACST").unwrap(), &Budget::UNLIMITED);
        assert_eq!((r.n_solutions, r.min_words, r.best_solution, r.rarity_hist), (0, 0, None, [0; N_BUCKETS]));
    }
}
