//! wordfreq ranks and rarity buckets.

use std::path::Path;

use anyhow::{Context, Result, bail};
use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};

use crate::{Lexicon, UNRANKED};

/// Upper rank edges of the first nine rarity buckets.
pub const RARITY_EDGES: [u32; 9] = [1_000, 2_000, 3_000, 5_000, 10_000, 20_000, 30_000, 50_000, 100_000];
/// Nine edge buckets, then "any other ranked" and "unranked".
pub const N_BUCKETS: usize = 11;

/// First `i` with `rank <= RARITY_EDGES[i]`; 9 for other ranked words; 10 for `UNRANKED`.
pub fn bucket(rank: u32) -> usize {
    if rank == UNRANKED {
        return N_BUCKETS - 1;
    }
    RARITY_EDGES.iter().position(|&e| rank <= e).unwrap_or(RARITY_EDGES.len())
}

pub struct Ranks {
    pub by_word: FxHashMap<String, u32>,
    pub wordfreq_version: String,
    /// Lowercase hex SHA-256 of the file bytes.
    pub hash: String,
}

impl Ranks {
    pub fn from_pairs(pairs: &[(&str, u32)]) -> Ranks {
        Ranks {
            by_word: pairs.iter().map(|&(w, r)| (w.to_string(), r)).collect(),
            wordfreq_version: "test".into(),
            hash: String::new(),
        }
    }
}

/// Line 1 is `# wordfreq=<v> wordlist=large`, then `WORD<TAB>RANK` lines.
pub fn read_ranks(path: &Path) -> Result<Ranks> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = std::str::from_utf8(&bytes).with_context(|| format!("{} is not UTF-8", path.display()))?;
    let mut lines = text.lines();
    let header = lines.next().unwrap_or_default();
    let wordfreq_version = header
        .strip_prefix("# wordfreq=")
        .and_then(|h| h.split_whitespace().next())
        .with_context(|| format!("{}: bad header {header:?}", path.display()))?
        .to_string();
    let mut by_word = FxHashMap::default();
    for (i, line) in lines.enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let (word, rank) = line
            .split_once('\t')
            .and_then(|(w, r)| Some((w, r.trim().parse::<u32>().ok()?)))
            .with_context(|| format!("{}:{}: bad line {line:?}", path.display(), i + 2))?;
        by_word.insert(word.to_string(), rank);
    }
    Ok(Ranks { by_word, wordfreq_version, hash: hex::encode(Sha256::digest(&bytes)) })
}

impl Lexicon {
    /// Set each word's rank; errors naming a ranked word that is not in the lexicon.
    pub fn attach_ranks(&mut self, ranks: &Ranks) -> Result<()> {
        let mut by_text: FxHashMap<&str, usize> = FxHashMap::default();
        for (i, w) in self.words.iter().enumerate() {
            by_text.insert(w.text.as_str(), i);
        }
        let mut hits = Vec::with_capacity(ranks.by_word.len());
        for (word, &rank) in &ranks.by_word {
            match by_text.get(word.as_str()) {
                Some(&i) => hits.push((i, rank)),
                None => bail!("ranked word {word} is not in the dictionary (ranks file from a different word list?)"),
            }
        }
        for (i, rank) in hits {
            self.words[i].rank = rank;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Lexicon, UNRANKED};

    #[test]
    fn buckets() {
        for (rank, b) in [(1, 0), (1_000, 0), (1_001, 1), (60_000, 8), (100_000, 8), (100_001, 9), (150_775, 9), (UNRANKED, 10)] {
            assert_eq!(bucket(rank), b, "rank {rank}");
        }
    }

    #[test]
    fn attach_ranks_and_reject_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok.tsv");
        std::fs::write(&ok, "# wordfreq=3.1.1 wordlist=large\nCAT\t1\nDOG\t1\nACT\t3\n").unwrap();
        let ranks = read_ranks(&ok).unwrap();
        assert_eq!(ranks.wordfreq_version, "3.1.1");
        let mut lex = Lexicon::from_words(&["ACT", "CAT", "DOG", "TACT"]);
        lex.attach_ranks(&ranks).unwrap();
        assert_eq!(lex.words.iter().map(|w| w.rank).collect::<Vec<_>>(), [3, 1, 1, UNRANKED]);
        let bad = dir.path().join("bad.tsv");
        std::fs::write(&bad, "# wordfreq=3.1.1 wordlist=large\nZZZ\t5\n").unwrap();
        assert!(lex.attach_ranks(&read_ranks(&bad).unwrap()).unwrap_err().to_string().contains("ZZZ"));
    }

    #[test]
    #[ignore = "needs data/words.db and data/ranks.tsv"]
    fn real_ranks_attach() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/");
        let mut lex = Lexicon::load(std::path::Path::new(&format!("{root}words.db"))).unwrap();
        let ranks = read_ranks(std::path::Path::new(&format!("{root}ranks.tsv"))).unwrap();
        lex.attach_ranks(&ranks).unwrap();
    }
}
