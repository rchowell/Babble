//! The playable-word index.

use std::path::Path;

use anyhow::Result;
use dice::{Counts, Letter, counts_of, is_subset, letter, letter_max};
use rustc_hash::FxHashMap;

use crate::UNRANKED;
use crate::load::{dict_hash, normalize, read_words};

pub type WordId = u32;

pub struct Word {
    pub text: String,
    pub letters: Box<[Letter]>,
    pub counts: Counts,
    /// Bit i set when letter i occurs.
    pub mask: u32,
    pub rank: u32,
}

/// Length 3-12, letters in the alphabet (no Q), counts within the dice maxima.
pub fn is_playable(word: &str) -> bool {
    letters_of(word).is_some()
}

fn letters_of(word: &str) -> Option<Vec<Letter>> {
    if !(3..=12).contains(&word.len()) {
        return None;
    }
    let letters = word.bytes().map(letter).collect::<Option<Vec<_>>>()?;
    is_subset(&counts_of(&letters), &letter_max()).then_some(letters)
}

fn mask_of(counts: &Counts) -> u32 {
    counts.iter().enumerate().fold(0, |m, (i, &n)| if n > 0 { m | 1 << i } else { m })
}

pub struct Lexicon {
    pub words: Vec<Word>,
    pub dict_hash: String,
    index: FxHashMap<Box<[Letter]>, WordId>,
}

impl Lexicon {
    /// Playable words of an already-normalized (sorted) list; `WordId` is the index.
    pub fn new(normalized: &[String]) -> Lexicon {
        let mut words = Vec::new();
        let mut index = FxHashMap::default();
        for text in normalized {
            let Some(letters) = letters_of(text) else { continue };
            let counts = counts_of(&letters);
            let letters: Box<[Letter]> = letters.into();
            index.insert(letters.clone(), words.len() as WordId);
            words.push(Word { text: text.clone(), letters, counts, mask: mask_of(&counts), rank: UNRANKED });
        }
        Lexicon { words, dict_hash: dict_hash(normalized), index }
    }

    pub fn from_words(words: &[&str]) -> Lexicon {
        Lexicon::new(&normalize(words.iter().map(|w| w.to_string()).collect()))
    }

    pub fn load(dict: &Path) -> Result<Lexicon> {
        Ok(Lexicon::new(&normalize(read_words(dict)?)))
    }

    pub fn lookup(&self, letters: &[Letter]) -> Option<WordId> {
        self.index.get(letters).copied()
    }

    /// Words formable from `rack`, in ascending id order.
    pub fn candidates(&self, rack: &Counts) -> Vec<WordId> {
        let rack_mask = mask_of(rack);
        self.words
            .iter()
            .enumerate()
            .filter(|(_, w)| w.mask & !rack_mask == 0 && is_subset(&w.counts, rack))
            .map(|(i, _)| i as WordId)
            .collect()
    }
}
