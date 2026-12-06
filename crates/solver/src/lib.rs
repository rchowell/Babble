use lexicon::{Lexicon, WordId};

pub mod reference;

/// The words of a solution key, joined by single spaces.
pub fn key_text(lex: &Lexicon, key: &[WordId]) -> String {
    key.iter()
        .map(|&id| lex.words[id as usize].text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}
