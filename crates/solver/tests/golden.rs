use dice::{Counts, counts_from_str};
use lexicon::{Lexicon, WordId};
use solver::{key_text, reference};

/// (name, rack, dictionary, expected solution keys as text, in key order)
const CASES: &[(&str, &str, &[&str], &[&str])] = &[
    ("single word", "ACT", &["CAT"], &["CAT"]),
    ("unused tile", "ACST", &["CAT"], &[]),
    ("repeated word", "OOTTT", &["TOT"], &["TOT TOT"]),
    ("end-to-end join", "ABCDEF", &["ABC", "DEF", "ABCDEF"], &["ABCDEF"]),
    ("extension", "AFOOSTT", &["FOOT", "FOOTS", "SAT"], &["FOOTS SAT"]),
    ("side-by-side two-letter runs", "ABCDEFGHI", &["ABC", "BHI", "CDE", "EFG"], &[]),
    ("3x3 cycle", "ABCDEFGHI", &["ABC", "DEF", "GHI", "ADG", "BEH", "CFI"], &["ABC ADG BEH CFI DEF GHI"]),
    ("3x4 block", "ABCDEFGHIJKL", &["ABCD", "EFGH", "IJKL", "AEI", "BFJ", "CGK", "DHL"], &["ABCD AEI BFJ CGK DHL EFGH IJKL"]),
    ("spec example", "DFGLLMOORTUZ", &["DOG", "GOD", "LUTZ", "ROOMFUL"], &["DOG LUTZ ROOMFUL", "GOD LUTZ ROOMFUL"]),
    ("staircase (BABBLE.md §7.3)", "DFGLLMOORTUZ", &["DOG", "DOL", "FOR", "FUTZ", "LOR", "MUG"], &["DOG DOL FOR FUTZ LOR MUG"]),
];

/// Run every golden case through `solve` (which returns keys in ascending order).
pub fn check(solve: impl Fn(&Lexicon, &Counts) -> Vec<Vec<WordId>>) {
    for (name, rack, dict, expected) in CASES {
        let lex = Lexicon::from_words(dict);
        let got: Vec<String> = solve(&lex, &counts_from_str(rack).unwrap())
            .iter()
            .map(|k| key_text(&lex, k))
            .collect();
        assert_eq!(got, *expected, "{name}");
    }
}

#[test]
fn reference_matches_golden() {
    check(|lex, rack| reference::solve_reference(lex, rack).into_iter().collect());
}
