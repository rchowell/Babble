//! Word list: load, normalize, hash, filter to playable words, index.

mod lexicon;
mod load;
mod ranks;

pub use lexicon::{Lexicon, Word, WordId, is_playable};
pub use load::{dict_hash, normalize, read_words};
pub use ranks::{N_BUCKETS, RARITY_EDGES, Ranks, bucket, read_ranks};

/// Rank of a word that has no frequency data.
pub const UNRANKED: u32 = u32::MAX;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn normalize_and_hash() {
        let n = normalize(vec![" cat".into(), "ABC".into(), "CAT".into(), "".into()]);
        assert_eq!(n, ["ABC", "CAT"]);
        assert_eq!(dict_hash(&n), "f18fa17d555b4cea094755a3b203f49f83ad9cbaa2f12b8e8aa87e3f71dc7eba");
    }

    #[test]
    fn playable_rules() {
        for w in ["CAT", "ROOMFUL", "ABCDEFGHIJKL"] {
            assert!(is_playable(w), "{w}");
        }
        for w in ["AA", "ABCDEFGHIJKLM", "QAT", "JJS", "LLLL"] {
            assert!(!is_playable(w), "{w}");
        }
    }

    #[test]
    fn lookup_and_candidates() {
        let lex = Lexicon::from_words(&["CAT", "ACT", "TACT", "AT", "DOG"]);
        let texts: Vec<&str> = lex.words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(texts, ["ACT", "CAT", "DOG", "TACT"]);
        let l = |s: &str| s.bytes().map(|b| dice::letter(b).unwrap()).collect::<Vec<_>>();
        assert_eq!((lex.lookup(&l("CAT")), lex.lookup(&l("TAC"))), (Some(1), None));
        assert_eq!(lex.candidates(&dice::counts_from_str("CATS").unwrap()), [0, 1]);
    }

    #[test]
    fn read_plain_text_skips_blank_and_comments() {
        let p = std::env::temp_dir().join(format!("lexicon-test-{}.txt", std::process::id()));
        std::fs::write(&p, "cat\n\n# note\ndog\n").unwrap();
        let w = read_words(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert_eq!(w, ["cat", "dog"]);
    }

    #[test]
    #[ignore = "needs data/words.db"]
    fn real_dictionary() {
        let raw = read_words(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/words.db"))).unwrap();
        assert_eq!(raw.len(), 196_601);
        let n = normalize(raw);
        assert_eq!(dict_hash(&n), "7ced912101628ad7f80a38553fa79a5e6c2a163dd871d7251ca4cef10b12b97f");
        assert_eq!(Lexicon::new(&n).words.len(), 150_775);
    }
}
