use std::collections::BTreeSet;

use dice::{Counts, counts_from_str};
use lexicon::{Lexicon, WordId};
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use solver::{Budget, key_text, list_solutions, reference};

const ALPHA: &[u8] = b"AERST";
/// Letter maxima for A, E, R, S, T.
const MAX: [(u8, usize); 5] = [(b'A', 2), (b'E', 2), (b'R', 3), (b'S', 2), (b'T', 3)];

fn all_strings(len: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    for _ in 0..len {
        out = out
            .iter()
            .flat_map(|s| ALPHA.iter().map(move |&c| format!("{s}{}", c as char)))
            .collect();
    }
    out
}

fn random_rack(rng: &mut ChaCha8Rng) -> String {
    loop {
        let size = rng.random_range(5..=9usize);
        let rack: String = (0..size)
            .map(|_| ALPHA[rng.random_range(0..ALPHA.len())] as char)
            .collect();
        let within = MAX
            .iter()
            .all(|&(c, m)| rack.bytes().filter(|&b| b == c).count() <= m);
        if within {
            return rack;
        }
    }
}

#[test]
fn dfs_equals_reference_on_random_dictionaries() {
    let threes = all_strings(3);
    let fours = all_strings(4);
    let (mut racks, mut unsolvable, mut solutions, mut cyclic) = (0usize, 0usize, 0usize, 0usize);

    for (p3, p4) in [(0.35, 0.08), (0.12, 0.03)] {
        for seed in 0..5u64 {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let mut dict: Vec<&str> = Vec::new();
            for w in &threes {
                if rng.random_bool(p3) {
                    dict.push(w);
                }
            }
            for w in &fours {
                if rng.random_bool(p4) {
                    dict.push(w);
                }
            }
            let lex = Lexicon::from_words(&dict);

            for _ in 0..30 {
                let rack_text = random_rack(&mut rng);
                let rack: Counts = counts_from_str(&rack_text).unwrap();
                let tiles = rack_text.len();

                let listing = list_solutions(&lex, &rack, &Budget::UNLIMITED);
                assert!(!listing.capped, "unlimited budget capped");
                let got: BTreeSet<Vec<WordId>> =
                    listing.solutions.iter().map(|(k, _)| k.clone()).collect();
                let want = reference::solve_reference(&lex, &rack);

                if got != want {
                    let (side, key) = match got.symmetric_difference(&want).next() {
                        Some(k) if got.contains(k) => ("search only", k.clone()),
                        Some(k) => ("reference only", k.clone()),
                        None => unreachable!(),
                    };
                    let grid = listing
                        .solutions
                        .iter()
                        .find(|(k, _)| *k == key)
                        .map(|(_, g)| g.clone())
                        .unwrap_or_else(|| "(search did not produce it)".into());
                    panic!(
                        "mismatch: rack {rack_text} seed {seed} density ({p3}, {p4})\n\
                         first key found by {side} only: {}\n\
                         search grid for it:\n{grid}",
                        key_text(&lex, &key)
                    );
                }

                racks += 1;
                solutions += got.len();
                if got.is_empty() {
                    unsolvable += 1;
                }
                cyclic += got
                    .iter()
                    .filter(|k| {
                        let total: usize =
                            k.iter().map(|&w| lex.words[w as usize].letters.len()).sum();
                        total - tiles > k.len() - 1
                    })
                    .count();
            }
        }
    }

    assert!(unsolvable >= 1, "no unsolvable rack in {racks} racks");
    assert!(
        cyclic >= 100,
        "only {cyclic} cyclic solutions ({solutions} total over {racks} racks, {unsolvable} unsolvable)"
    );
}
