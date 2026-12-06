use lexicon::Lexicon;
use solver::{Budget, solve_rack};

#[test]
#[ignore = "needs data/words.db"]
fn dfgllmoortuz_has_1982_solutions() {
    let lex = Lexicon::load(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/words.db"))).unwrap();
    let rack = dice::counts_from_str("DFGLLMOORTUZ").unwrap();
    let r = solve_rack(&lex, &rack, &Budget::UNLIMITED);
    assert!(!r.capped);
    assert_eq!(r.n_solutions, 1_982);
}
