//! Reading, normalizing and hashing the raw word list.

use std::path::Path;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// Raw words from a SQLite `.db` (`SELECT word FROM words`) or a text file
/// (one word per line, blank and `#` lines skipped).
pub fn read_words(path: &Path) -> Result<Vec<String>> {
    if path.extension().is_some_and(|e| e == "db") {
        let conn = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {}", path.display()))?;
        let mut stmt = conn.prepare("SELECT word FROM words")?;
        let words = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        Ok(words)
    } else {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Ok(text
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
            .map(str::to_owned)
            .collect())
    }
}

/// Trim, uppercase, drop empties, sort, deduplicate.
pub fn normalize(raw: Vec<String>) -> Vec<String> {
    let mut v: Vec<String> = raw.iter().map(|w| w.trim().to_uppercase()).filter(|w| !w.is_empty()).collect();
    v.sort();
    v.dedup();
    v
}

/// Lowercase hex SHA-256 of the normalized list, each word followed by `\n`.
pub fn dict_hash(normalized: &[String]) -> String {
    let mut h = Sha256::new();
    for w in normalized {
        h.update(w.as_bytes());
        h.update(b"\n");
    }
    hex::encode(h.finalize())
}
