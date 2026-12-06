# Babble: Exhaustive Q-Less Solver Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `babble`, a Rust program that solves all 15,800,439 Q-Less racks against NWL2023 and writes one Parquet summary row per rack: exact solution counts plus rating features.

**Architecture:** A Cargo workspace with five library crates (`dice`, `lexicon`, `grid`, `solver`, `runner`) and one binary crate (`babble`, binary `babble`, with subcommands `racks`, `words`, `solve`, `run`, `retry`, `verify`, `pilot`). The solver is the spec's strategy A. It is a per-rack depth-first search that places whole words, allows incomplete runs that are pieces of candidate words, and skips grid states it has already seen (a visited set that ignores translation and transposition). It is checked against an independent brute-force reference that tries every polyomino. The runner splits racks by RackId into shards, solves each shard's racks in parallel with rayon, and writes each shard file atomically. *(One `babble` binary with subcommands, instead of the spec's three binaries, is Claude's call. It lets the commands share dictionary arguments.)*

**Tech Stack:** Rust 1.94 (edition 2024): rayon, arrow + parquet (ZSTD), rusqlite (`bundled`), rustc-hash, sha2 + hex, clap (derive), anyhow, indicatif, rand + rand_chacha (pilot and tests only), tempfile (dev). Python through `uv` for the wordfreq 3.1.1 export. DuckDB CLI for checks.

**Spec:** `BABBLE.md`. Read §2 (rules), §3 (dice), §4 (dictionary), §5 (outputs), §7.3 (search, including the partial-run rule), §10 (tests) and §11 (decisions) before starting.

## Global Constraints

- NWL2023 is licensed: never commit `data/`. `.gitignore`: `target/ data/ out/ pilot/ *.tmp`. Tests that read `data/words.db` carry `#[ignore = "needs data/words.db"]` and run with `-- --ignored`.
- Default inputs: `--dict data/words.db` (SQLite, `SELECT word FROM words`) and `--ranks data/ranks.tsv`.
- Alphabet: `ABCDEFGHIJKLMNOPRSTUVWXYZ` (no Q), indices 0–24. Letter maxima: `A2 B3 C2 D3 E2 F2 G2 H2 I2 J1 K2 L3 M2 N3 O3 P2 R3 S2 T3 U1 V1 W2 X1 Y2 Z1`.
- Playable word: length 3–12, letters in the alphabet, letter counts ≤ maxima. NWL2023 has 150,775. No blocklist.
- `dict_hash` = lowercase hex SHA-256 of the normalized list (trimmed, uppercased, deduplicated, sorted), each word followed by `\n`. For `data/words.db` it is `7ced912101628ad7f80a38553fa79a5e6c2a163dd871d7251ca4cef10b12b97f`.
- Rank 1 = most frequent. Tied words share a rank. Words wordfreq doesn't know are unranked: `UNRANKED = u32::MAX` in Rust, null in Parquet.
- Solution rarity = the largest rank among its words. `best_rarity` = the smallest solution rarity. Ties go to the alphabetically smallest sorted word list.
- `rarity_hist`: 11 buckets with upper edges 1,000 / 2,000 / 3,000 / 5,000 / 10,000 / 20,000 / 30,000 / 50,000 / 100,000 / any ranked / unranked.
- Solution key = sorted multiset of every maximal run (§2.1). Never the list of placed words.
- Determinism: no RNG in the solver; dictionary, candidates, seeds and racks all in sorted order. RNG only in the pilot sampler and tests: `ChaCha8Rng::seed_from_u64(seed)`.
- Totals: 15,800,439 racks; Σ weight = 6¹² = 2,176,782,336.
- Compute: this Mac only (M3, 8 cores, 16 GB). Long runs use `caffeinate -i`.
- Use `cargo test --release` for anything that enumerates every rack or runs the reference solver.
- **Progress:** every long-running subcommand (`run`, `run --dry-run`, `retry`, `verify`, `pilot`) reports progress as it goes, through `runner::progress::Progress`. On a terminal that's a live bar; in a log file, a line every 30 s.
- **Resume:** rerunning `babble run` with the same arguments continues where it stopped. It never redoes a complete shard, and it never loses more than the shard in progress.
- **Dry run:** `babble run --dry-run` (default 5 minutes) solves a stratified random sample of the racks that are still left, prints a total-time estimate with a 95% range, and writes nothing.

## Review Focus

1. **An interrupted run** (Ctrl-C, sleep, crash) can leave a `*.tmp` file or a truncated shard. A rerun must solve that shard again, never skip it. The test goes in Task 10.
2. **A rerun into an existing `out/`** with a different dictionary, ranks file or budget must stop with an error that names the mismatched field. It must never silently mix shards. The test goes in Task 10.
3. **A `data/ranks.tsv` exported from a different word list** must fail at load, naming a word that isn't in the dictionary, rather than silently leaving words unranked. The test goes in Task 4.
4. **A rack whose search explodes** must stop at the node budget with `capped = true` and a partial count, with no panic. The test goes in Task 7.
5. **A rack typed into `babble solve`:** lowercase is accepted, and Q, digits or symbols are rejected with a message naming the character. The test goes in Task 1 (`counts_from_str`).

---

## File Structure

```
Cargo.toml  .gitignore
crates/dice/src/lib.rs            alphabet, Counts, dice table, letter maxima, RackId, rack enumeration
crates/lexicon/src/{lib,load,lexicon,ranks}.rs
                                   read/normalize/hash/filter words; Lexicon (ids, lookup, candidates); ranks + buckets
crates/grid/src/lib.rs            Grid, Dir, Run, runs, connectivity, canonical key, render/parse, validate
crates/solver/src/lib.rs          Budget, Listing, RackResult, list_solutions, solve_rack, key_text
crates/solver/src/search.rs       the DFS
crates/solver/src/stats.rs        per-solution feature aggregation
crates/solver/src/reference.rs    polyomino brute force (tests only)
crates/solver/tests/{golden,cross_check}.rs
crates/runner/src/{lib,parquet_io,progress,schema,shard,verify,estimate}.rs
crates/babble/{build.rs,src/main.rs}  `babble` subcommands
scripts/wordfreq_ranks.py
```

---

### Task 1: Workspace, git and the `dice` crate

**Files:** Create `Cargo.toml`, `.gitignore`, `crates/dice/{Cargo.toml,src/lib.rs}`

**Interfaces — Produces:**
```rust
pub const ALPHABET: &[u8; 25] = b"ABCDEFGHIJKLMNOPRSTUVWXYZ";
pub type Letter = u8;                     // 0..25
pub type Counts = [u8; 25];
pub fn letter(b: u8) -> Option<Letter>;   // uppercase ASCII; None for Q and non-letters
pub fn counts_of(letters: &[Letter]) -> Counts;
pub fn counts_from_str(s: &str) -> Result<Counts, String>; // case-insensitive; Err names the bad char
pub fn is_subset(a: &Counts, b: &Counts) -> bool;
pub fn total(c: &Counts) -> u32;
pub fn vowels(c: &Counts) -> u8;          // A E I O U
pub const DICE: [&[u8; 6]; 12];           // BABBLE.md §3, die 1..12
pub fn letter_max() -> Counts;            // number of dice carrying each letter
pub fn dice_hash() -> String;             // sha256 hex of the 12 face strings, each + "\n"
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct RackId(pub u64);
impl RackId { pub fn from_counts(c: &Counts) -> RackId; pub fn counts(self) -> Counts; pub fn parse(s: &str) -> Option<RackId>; }
impl std::fmt::Display for RackId;        // sorted letters: "DFGLLMOORTUZ"
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RackEntry { pub id: RackId, pub weight: u32 }
pub fn enumerate_racks() -> (Vec<RackEntry>, Vec<usize>); // sorted by id; partial-state count after each die
```
RackId layout: the 12 sorted letter indices at 5 bits each, with the first letter in bits 55–59. Numeric order then equals alphabetical order of the rack strings. `parse` returns `None` unless it gets exactly 12 valid letters.

- [ ] **Step 1: Scaffold.** `git init`. Root `Cargo.toml`: `[workspace] resolver = "3"`, `members = ["crates/*"]`, plus `[workspace.package] edition = "2024"`. Write `.gitignore` as in Global Constraints. Then `cargo new --lib crates/dice` and `cargo add -p dice sha2 hex rustc-hash`.
- [ ] **Step 2: Write the failing tests** (`mod tests` in `crates/dice/src/lib.rs`):

```rust
#[test] fn letter_maxima_match_spec() {
    let s: Vec<String> = ALPHABET.iter().zip(letter_max()).map(|(b, n)| format!("{}{n}", *b as char)).collect();
    assert_eq!(s.join(" "), "A2 B3 C2 D3 E2 F2 G2 H2 I2 J1 K2 L3 M2 N3 O3 P2 R3 S2 T3 U1 V1 W2 X1 Y2 Z1");
}
#[test] fn rack_id_layout() {
    let id = RackId::parse("dfgllmoortuz").unwrap();
    assert_eq!(id.0, 113_939_482_778_552_952);
    assert_eq!(id.to_string(), "DFGLLMOORTUZ");
    assert_eq!(RackId::from_counts(&id.counts()), id);
    assert!(RackId::parse("AABBBCDDFHHI").unwrap() < id);
    assert!(RackId::parse("QABBBCDDFHHI").is_none() && RackId::parse("ABC").is_none());
}
#[test] fn counts_from_str_rejects_bad_input() {
    assert_eq!(counts_from_str("Cat"), counts_from_str("ACT"));
    assert!(counts_from_str("QAT").unwrap_err().contains('Q'));
    assert!(counts_from_str("CA7").unwrap_err().contains('7'));
}
#[test] fn dice_hash_is_pinned() {
    assert_eq!(dice_hash(), "9d8ea16d8e4a0c0abc7cd5332f46a25b185e01faed8a867fa2f5c207ffa7c44e");
}
#[test] fn enumeration_matches_spec() {
    let (racks, sizes) = enumerate_racks();
    assert_eq!(sizes, [4, 20, 60, 300, 984, 5_821, 22_001, 103_867, 361_535, 1_407_087, 6_673_900, 15_800_439]);
    assert_eq!(racks.iter().map(|r| r.weight as u64).sum::<u64>(), 6u64.pow(12));
    assert!(racks.windows(2).all(|w| w[0].id < w[1].id));
    let weight = |s: &str| racks[racks.binary_search_by_key(&RackId::parse(s).unwrap(), |r| r.id).unwrap()].weight;
    assert_eq!((weight("DFGLLMOORTUZ"), weight("ABCHILLNOPRT")), (160, 7_360));
    assert_eq!(racks.iter().map(|r| r.weight).min(), Some(4));
    assert_eq!((racks[0].id.to_string(), racks[0].weight), ("AABBBCDDFHHI".to_string(), 32));
    assert_eq!(racks[racks.len() - 1].id.to_string(), "ORRTTUVWWYYZ");
    let two = racks.iter().filter(|r| vowels(&r.id.counts()) == 2).count();
    assert_eq!((two, racks.len() - two), (8_208_204, 7_592_235));
    let combos: u64 = DICE.iter().map(|d| { let mut f = d.to_vec(); f.sort(); f.dedup(); f.len() as u64 }).product();
    assert_eq!(combos, 34_560_000);
}
```
- [ ] **Step 3:** `cargo test --release -p dice`. Expected: FAIL, because nothing is implemented yet.
- [ ] **Step 4: Implement.** Fold over the dice one at a time. Represent a partial rack as 25 two-bit counters in a `u64` (letter *i* at bits 2*i*..2*i*+2; a count is at most 3), in an `FxHashMap<u64, u64>`. For each distinct face with multiplicity *m*, add `1 << 2i` to the key and multiply the weight by *m*. Record the map size after each die. At the end, convert the keys to `RackId`s and sort.
- [ ] **Step 5:** `cargo test --release -p dice`. Expected: 5 passed.
- [ ] **Step 6: Commit.** `git add .gitignore Cargo.toml BABBLE.md docs crates/dice && git commit -m "feat(dice): dice table, RackId, rack enumeration"`. Check that `git status` doesn't list `data/`.

### Task 2: Parquet I/O and `babble racks`

**Files:** Create `crates/runner/{Cargo.toml,src/lib.rs,src/parquet_io.rs}`, `crates/babble/{Cargo.toml,build.rs,src/main.rs}`

**Interfaces — Produces:**
```rust
// runner::parquet_io
pub fn write_atomic(path: &Path, batch: &RecordBatch, meta: &[(String, String)]) -> anyhow::Result<()>; // writes "<path>.tmp", fsyncs, renames; ZSTD
pub fn read_parquet(path: &Path) -> anyhow::Result<(Vec<RecordBatch>, Vec<(String, String)>)>;       // batches + key-value metadata
```
`babble`: package `babble` (binary `babble`), a clap derive `enum Cmd`. `build.rs` sets `BABBLE_GIT_SHA` from `git rev-parse --short HEAD`, adding `-dirty` when `git status --porcelain` prints anything and falling back to `unknown`. It reruns when `.git/HEAD` or `.git/index` changes.
`babble racks --out <path>` writes `rack_id UInt64, rack Utf8, weight UInt32, vowels UInt8` sorted by `rack_id`, with metadata `babble.dice_hash`.

- [ ] **Step 1:** Create the runner crate: `cargo new --lib crates/runner`, then `cargo add -p runner arrow parquet anyhow`, `cargo add -p runner --dev tempfile`, and `cargo add -p runner dice --path crates/dice`.
- [ ] **Step 2: Write the failing test** in `parquet_io.rs`: `write_then_read_round_trips`. Write a 3-row `RecordBatch` (`x: UInt64`) with metadata `[("babble.k", "v")]` to a temp dir, then assert that `read_parquet` returns 3 rows, the metadata contains `("babble.k", "v")`, and `<path>.tmp` doesn't exist.
- [ ] **Step 3:** `cargo test -p runner`. Expected: FAIL to compile, because `write_atomic` isn't defined yet.
- [ ] **Step 4:** Implement both functions with `parquet::arrow::ArrowWriter` and `ParquetRecordBatchReaderBuilder`.
- [ ] **Step 5:** `cargo test -p runner`. Expected: PASS.
- [ ] **Step 6:** Create the binary crate (`cargo new --bin crates/babble`, then add clap with `derive`, anyhow, and path deps on dice and runner). Implement `racks`.
- [ ] **Step 7: Verify.** Run `cargo run --release -p babble -- racks --out out/racks.parquet`, then `duckdb -c "select count(*), sum(weight), min(rack), max(rack), max(weight) from 'out/racks.parquet'"`. Expected: `15800439 | 2176782336 | AABBBCDDFHHI | ORRTTUVWWYYZ | 7360`.
- [ ] **Step 8: Commit.** `git commit -m "feat: parquet io and babble racks"`.

### Task 3: `lexicon`: load, filter, hash, index, `babble words`

**Files:** Create `crates/lexicon/{Cargo.toml,src/lib.rs,src/load.rs,src/lexicon.rs}`. Modify `crates/babble/src/main.rs`.

**Interfaces — Consumes:** `dice::{Letter, Counts, letter, counts_of, is_subset, letter_max}`. **Produces:**
```rust
pub type WordId = u32;
pub const UNRANKED: u32 = u32::MAX;
pub fn read_words(path: &Path) -> anyhow::Result<Vec<String>>; // ".db": SELECT word FROM words; else one per line, skipping blank and '#' lines
pub fn normalize(raw: Vec<String>) -> Vec<String>;              // trim, uppercase, drop empty, sort, dedup
pub fn dict_hash(normalized: &[String]) -> String;
pub fn is_playable(word: &str) -> bool;
pub struct Word { pub text: String, pub letters: Box<[Letter]>, pub counts: Counts, pub mask: u32, pub rank: u32 }
pub struct Lexicon { pub words: Vec<Word>, pub dict_hash: String, /* private FxHashMap<Box<[Letter]>, WordId> */ }
impl Lexicon {
    pub fn new(normalized: &[String]) -> Lexicon;   // playable words only, sorted; WordId = index; rank = UNRANKED
    pub fn from_words(words: &[&str]) -> Lexicon;   // normalize + new (tests)
    pub fn load(dict: &Path) -> anyhow::Result<Lexicon>;
    pub fn lookup(&self, letters: &[Letter]) -> Option<WordId>;
    pub fn candidates(&self, rack: &Counts) -> Vec<WordId>; // ascending; mask ⊆ rack mask, then counts ⊆ rack
}
```
Because ids are assigned in sorted order, comparing two `Vec<WordId>` gives the same result as comparing the words alphabetically.

- [ ] **Step 1: Write the failing tests:**
```rust
#[test] fn normalize_and_hash() {
    let n = normalize(vec![" cat".into(), "ABC".into(), "CAT".into(), "".into()]);
    assert_eq!(n, ["ABC", "CAT"]);
    assert_eq!(dict_hash(&n), "f18fa17d555b4cea094755a3b203f49f83ad9cbaa2f12b8e8aa87e3f71dc7eba");
}
#[test] fn playable_rules() {
    for w in ["CAT", "ROOMFUL", "ABCDEFGHIJKL"] { assert!(is_playable(w), "{w}"); }
    for w in ["AA", "ABCDEFGHIJKLM", "QAT", "JJS", "LLLL"] { assert!(!is_playable(w), "{w}"); }
}
#[test] fn lookup_and_candidates() {
    let lex = Lexicon::from_words(&["CAT", "ACT", "TACT", "AT", "DOG"]);
    let texts: Vec<&str> = lex.words.iter().map(|w| w.text.as_str()).collect();
    assert_eq!(texts, ["ACT", "CAT", "DOG", "TACT"]);
    let l = |s: &str| s.bytes().map(|b| dice::letter(b).unwrap()).collect::<Vec<_>>();
    assert_eq!((lex.lookup(&l("CAT")), lex.lookup(&l("TAC"))), (Some(1), None));
    assert_eq!(lex.candidates(&dice::counts_from_str("CATS").unwrap()), [0, 1]);
}
#[test] #[ignore = "needs data/words.db"] fn real_dictionary() {
    let raw = read_words(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/words.db"))).unwrap();
    assert_eq!(raw.len(), 196_601);
    let n = normalize(raw);
    assert_eq!(dict_hash(&n), "7ced912101628ad7f80a38553fa79a5e6c2a163dd871d7251ca4cef10b12b97f");
    assert_eq!(Lexicon::new(&n).words.len(), 150_775);
}
```
- [ ] **Step 2:** `cargo test -p lexicon`. Expected: FAIL to compile.
- [ ] **Step 3: Implement.** Dependencies: `rusqlite --features bundled`, sha2, hex, rustc-hash, anyhow, and dice.
- [ ] **Step 4:** Run `cargo test -p lexicon`, then `cargo test -p lexicon -- --ignored`. Expected: 4 passed.
- [ ] **Step 5:** Add `babble words --dict data/words.db --out data/playable.txt`, which writes one playable word per line. Run it, then `wc -l data/playable.txt`. Expected: `150775`.
- [ ] **Step 6: Commit.** `git commit -m "feat(lexicon): load, normalize, hash, filter, candidates"`.

### Task 4: wordfreq ranks

**Files:** Create `scripts/wordfreq_ranks.py` and `crates/lexicon/src/ranks.rs`.

**Interfaces — Produces:**
```rust
pub struct Ranks { pub by_word: FxHashMap<String, u32>, pub wordfreq_version: String, pub hash: String } // hash = sha256 hex of file bytes
impl Ranks { pub fn from_pairs(pairs: &[(&str, u32)]) -> Ranks; }   // tests: version "test", hash ""
pub fn read_ranks(path: &Path) -> anyhow::Result<Ranks>;  // line 1 "# wordfreq=<v> wordlist=large", then WORD\tRANK
impl Lexicon { pub fn attach_ranks(&mut self, ranks: &Ranks) -> anyhow::Result<()>; } // Err names a ranked word that isn't playable
pub const RARITY_EDGES: [u32; 9] = [1_000, 2_000, 3_000, 5_000, 10_000, 20_000, 30_000, 50_000, 100_000];
pub const N_BUCKETS: usize = 11;
pub fn bucket(rank: u32) -> usize;  // first i with rank <= RARITY_EDGES[i]; 9 for other ranked; 10 for UNRANKED
```

- [ ] **Step 1: Write the script.** Its tie rule is the one exact behavior that matters here:
```python
# uv run --no-project --with wordfreq==3.1.1 python scripts/wordfreq_ranks.py data/playable.txt data/ranks.tsv
import sys
from importlib.metadata import version
from wordfreq import word_frequency
words = [w.strip() for w in open(sys.argv[1]) if w.strip()]
freq = {w: word_frequency(w.lower(), "en", wordlist="large") for w in words}
ranked = sorted((w for w in words if freq[w] > 0), key=lambda w: (-freq[w], w))
with open(sys.argv[2], "w") as out:
    out.write(f"# wordfreq={version('wordfreq')} wordlist=large\n")
    for i, w in enumerate(ranked):
        if i == 0 or freq[w] != freq[ranked[i - 1]]:
            rank = i + 1
        out.write(f"{w}\t{rank}\n")
```
- [ ] **Step 2: Write the failing tests:**
```rust
#[test] fn buckets() {
    for (rank, b) in [(1, 0), (1_000, 0), (1_001, 1), (60_000, 8), (100_000, 8), (100_001, 9), (150_775, 9), (UNRANKED, 10)] {
        assert_eq!(bucket(rank), b, "rank {rank}");
    }
}
#[test] fn attach_ranks_and_reject_mismatch() {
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
```
- [ ] **Step 3:** `cargo test -p lexicon`. Expected: FAIL. Then implement. Then `cargo test -p lexicon`. Expected: PASS.
- [ ] **Step 4: Generate the real file.** Run the script command from Step 1, then `head -2 data/ranks.tsv; wc -l data/ranks.tsv`. Expected: line 1 is `# wordfreq=3.1.1 wordlist=large`, line 2 is `THE	1`, and the line count is at most 150,776. Note the ranked count for the pilot report.
- [ ] **Step 5:** Add an ignored test, `real_ranks_attach`, that loads `data/words.db`, attaches `data/ranks.tsv`, and asserts `Ok`. Run it with `cargo test -p lexicon -- --ignored`. Expected: PASS.
- [ ] **Step 6: Commit.** `git commit -m "feat(lexicon): wordfreq ranks and rarity buckets"`.

### Task 5: `grid`

**Files:** Create `crates/grid/{Cargo.toml,src/lib.rs}` (dependency: dice).

**Interfaces — Produces:**
```rust
pub const SIZE: usize = 32;                 // board side; origin at cell (16, 16)
pub type Pos = (i8, i8);                    // (row, col) relative to origin
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)] pub enum Dir { Across, Down }
impl Dir { pub fn step(self) -> Pos; pub fn other(self) -> Dir; }
#[derive(Clone)] pub struct Grid { /* [u8; SIZE * SIZE], 0xFF = empty */ }
pub struct Run { pub start: Pos, pub dir: Dir, pub letters: Vec<Letter> }
impl Grid {
    pub fn new() -> Grid;
    pub fn get(&self, p: Pos) -> Option<Letter>;            // None when empty or off-board
    pub fn set(&mut self, p: Pos, l: Letter);
    pub fn clear(&mut self, p: Pos);
    pub fn tiles(&self) -> Vec<(Pos, Letter)>;              // row-major
    pub fn run_at(&self, p: Pos, dir: Dir) -> (Pos, usize); // maximal run through occupied p; length 1 if alone
    pub fn runs(&self) -> Vec<Run>;                          // all runs of length >= 2: Across first, then Down; each by row-major start
    pub fn is_connected(&self) -> bool;
    pub fn canonical(&self) -> Vec<u16>;
    pub fn render(&self) -> String;                          // bounding box, rows joined by '/', '.' = empty
    pub fn parse(s: &str) -> Option<Grid>;                   // inverse of render; top-left at (0, 0)
}
#[derive(PartialEq, Debug)] pub enum Invalid { WrongTiles, Disconnected, TwoLetterRun(String), NotAWord(String) }
pub fn validate(g: &Grid, rack: &Counts, is_word: impl Fn(&[Letter]) -> bool) -> Result<Vec<String>, Invalid>; // Ok(sorted words)
```
`canonical`: translate so the minimum row and column are 0, encode each tile as `(r << 9) | (c << 5) | letter`, and sort. Do the same for the transposed grid (swap r and c) and return the smaller vector. `validate` checks in this order: tiles equal the rack, then connected, then every run of length ≥2 (a 2-cell run → `TwoLetterRun`, a run that isn't a word → `NotAWord`).

- [ ] **Step 1: Write the failing tests** (`text(&[Letter]) -> String` is a test helper):
```rust
const EXAMPLE: &str = ".G...L./ROOMFUL/.D...T./.....Z.";
#[test] fn render_parse_round_trip() { assert_eq!(Grid::parse(EXAMPLE).unwrap().render(), EXAMPLE); }
#[test] fn runs_and_run_at() {
    let g = Grid::parse(EXAMPLE).unwrap();
    assert_eq!(g.runs().iter().map(|r| text(&r.letters)).collect::<Vec<_>>(), ["ROOMFUL", "GOD", "LUTZ"]);
    assert_eq!((g.run_at((1, 4), Dir::Across), g.run_at((1, 4), Dir::Down)), (((1, 0), 7), ((1, 4), 1)));
}
#[test] fn validate_rules() {
    let words = ["GOD", "LUTZ", "ROOMFUL", "CAT", "DOG"];
    let is_word = |l: &[Letter]| words.contains(&text(l).as_str());
    let v = |g: &str, rack: &str| validate(&Grid::parse(g).unwrap(), &counts_from_str(rack).unwrap(), is_word);
    assert_eq!(v(EXAMPLE, "DFGLLMOORTUZ"), Ok(vec!["GOD".into(), "LUTZ".into(), "ROOMFUL".into()]));
    assert_eq!(v(EXAMPLE, "DFGLLMOORTUS"), Err(Invalid::WrongTiles));
    assert_eq!(v("CAT/.../DOG", "ACDGOT"), Err(Invalid::Disconnected));
    assert_eq!(v("CAT/A..", "AACT"), Err(Invalid::TwoLetterRun("CA".into())));
    assert_eq!(v("CAT/O../W..", "ACOTW"), Err(Invalid::NotAWord("COW".into())));
}
#[test] fn canonical_ignores_translation_and_transpose() {
    let a = Grid::parse("CAT/O../W..").unwrap();
    let mut moved = Grid::new();
    for ((r, c), l) in a.tiles() { moved.set((r + 3, c - 5), l); }
    assert_eq!(a.canonical(), Grid::parse("COW/A../T..").unwrap().canonical());
    assert_eq!(a.canonical(), moved.canonical());
    assert_ne!(a.canonical(), Grid::parse("CAT/A../W..").unwrap().canonical());
}
```
- [ ] **Step 2:** `cargo test -p grid`. Expected: FAIL. Implement. `cargo test -p grid`. Expected: 4 passed.
- [ ] **Step 3: Commit.** `git commit -m "feat(grid): runs, validation, canonical key"`.

### Task 6: Reference solver and the golden cases

**Files:** Create `crates/solver/{Cargo.toml,src/lib.rs,src/reference.rs}` and `crates/solver/tests/golden.rs`.

**Interfaces — Consumes:** `Lexicon::{candidates, words}`, `dice::Counts`. **Produces:**
```rust
pub fn key_text(lex: &Lexicon, key: &[WordId]) -> String;  // words joined by ' '
pub mod reference {
    pub fn polyominoes(n: usize) -> Vec<Vec<(i8, i8)>>;     // fixed polyominoes, normalized, cells sorted, list sorted; cached per n
    pub fn solve_reference(lex: &Lexicon, rack: &Counts) -> BTreeSet<Vec<WordId>>;
}
```
How it works: grow each (n−1)-omino by one neighboring cell, normalize, and deduplicate. For each shape, collect its maximal horizontal and vertical segments. Skip the shape if any segment has length 2. Segments of length ≥3 are slots. Fill the slots longest first by backtracking over `lex.candidates(rack)` of matching length, requiring letters to agree where slots cross and the letters placed so far to fit within the rack. A complete fill uses exactly the rack, since the cells equal the tile count. Record its sorted word ids. **This module must not use `grid` or `search`.** Its independence is the whole point.

- [ ] **Step 1: Write the failing tests.** Unit test in `reference.rs`:
```rust
#[test] fn polyomino_counts() {
    let counts: Vec<usize> = (1..=10).map(|n| polyominoes(n).len()).collect();
    assert_eq!(counts, [1, 2, 6, 19, 63, 216, 760, 2_725, 9_910, 36_446]);
}
```
`tests/golden.rs`. Every expected value was checked by an independent Python brute force on 2026-12-05:
```rust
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
fn check(solve: impl Fn(&Lexicon, &Counts) -> Vec<Vec<WordId>>) {
    for (name, rack, dict, expected) in CASES {
        let lex = Lexicon::from_words(dict);
        let got: Vec<String> = solve(&lex, &counts_from_str(rack).unwrap()).iter().map(|k| key_text(&lex, k)).collect();
        assert_eq!(got, *expected, "{name}");
    }
}
#[test] fn reference_matches_golden() { check(|lex, rack| reference::solve_reference(lex, rack).into_iter().collect()); }
```
- [ ] **Step 2:** `cargo test --release -p solver`. Expected: FAIL. Implement. `cargo test --release -p solver`. Expected: 2 passed (the 12-tile cases take a few seconds).
- [ ] **Step 3: Commit.** `git commit -m "test(solver): polyomino reference solver and golden cases"`.

### Task 7: The search (strategy A)

**Files:** Create `crates/solver/src/search.rs`. Modify `crates/solver/src/lib.rs` and `tests/golden.rs`.

**Interfaces — Consumes:** `Grid`, `Dir`, `Lexicon::{candidates, lookup}`, `dice::is_subset`. **Produces:**
```rust
#[derive(Clone, Copy, Debug)] pub struct Budget { pub max_nodes: u64, pub max_time: Option<Duration> }
impl Budget { pub const UNLIMITED: Budget = Budget { max_nodes: u64::MAX, max_time: None }; }
pub struct Listing { pub solutions: Vec<(Vec<WordId>, String)>, pub capped: bool, pub nodes: u64 } // sorted by key; String = render of the first grid found
pub fn list_solutions(lex: &Lexicon, rack: &Counts, budget: &Budget) -> Listing;
// search.rs (crate-private)
pub(crate) struct Outcome { pub nodes: u64, pub capped: bool, pub cand_us: u64, pub search_us: u64 }
pub(crate) fn search(lex: &Lexicon, rack: &Counts, budget: &Budget, on_new_key: &mut dyn FnMut(&[WordId], &Grid)) -> Outcome;
```
**Algorithm.** The signature doesn't pin this down, so here it is. The rule comes from BABBLE.md §7.3.
1. `cands = lex.candidates(rack)`. The rack is unsolvable (return 0 nodes) if `cands` is empty, or if some letter in the rack appears in no candidate.
2. `pieces`: an `FxHashSet<Box<[Letter]>>` of every contiguous substring of length ≥2 of every candidate. `by_letter[l]`: the `(WordId, index)` pairs where candidate `w` has letter `l` at `index`, in ascending order.
3. **Pivot:** the rack letter that appears in the fewest candidates (ties go to the lowest letter index). **Seeds:** the candidates containing the pivot, ascending, each placed Across with its first letter at (0, 0). Placing a seed counts as a node. This loses nothing. Every tile of a valid grid lies in a word, so every solution contains a word holding the pivot, and transposing a solution keeps its key. With 12 tiles, every reachable grid stays within ±11 of the origin, inside the 32×32 board. Moves that would go further fail the letter check before anything is written.
4. **Visit a state:** check the budget first (`nodes >= max_nodes`, or the clock every 1,024 nodes); if it's exceeded, set `capped` and unwind. Skip the state if `grid.canonical()` is already in the visited set. If the remaining letters are all zero: when every run from `grid.runs()` is a lexicon word, collect the sorted ids, and if the key is new, call `on_new_key`. Then return.
5. **Moves:** for each tile `(p, l)` in row-major order, each `Dir`, and each `(w, i)` in `by_letter[l]`, let `start = p − i·dir.step()`. Within one state, skip any `(dir, start, w)` already tried. A move is legal when all of these hold:
   - the cells before `start` and after the word's end are empty;
   - every cell the word covers is either empty or already holds the word's letter;
   - at least one cell is new;
   - the new letters fit within the remaining letters;
   - after placing, the perpendicular run through each new cell has length 1 or its letters are in `pieces`.

   For each legal move: apply it, `nodes += 1`, recurse, then undo.
6. Use one mutable `Grid` with do/undo. The visited set and the set of keys found live for one rack only.

- [ ] **Step 1: Write the failing tests** (add to `tests/golden.rs`):
```rust
#[test] fn dfs_matches_golden() {
    check(|lex, rack| list_solutions(lex, rack, &Budget::UNLIMITED).solutions.into_iter().map(|(k, _)| k).collect());
}
#[test] fn dfs_grids_are_valid() {
    for (name, rack, dict, _) in CASES {
        let (lex, rack) = (Lexicon::from_words(dict), counts_from_str(rack).unwrap());
        for (key, g) in list_solutions(&lex, &rack, &Budget::UNLIMITED).solutions {
            let words = grid::validate(&Grid::parse(&g).unwrap(), &rack, |l| lex.lookup(l).is_some()).unwrap();
            assert_eq!(words.join(" "), key_text(&lex, &key), "{name}: {g}");
        }
    }
}
#[test] fn dfs_is_deterministic() {
    let (lex, rack) = (Lexicon::from_words(&["DOG", "GOD", "LUTZ", "ROOMFUL"]), counts_from_str("DFGLLMOORTUZ").unwrap());
    let a = list_solutions(&lex, &rack, &Budget::UNLIMITED);
    let b = list_solutions(&lex, &rack, &Budget::UNLIMITED);
    assert_eq!((a.solutions, a.nodes), (b.solutions, b.nodes));
}
#[test] fn node_budget_caps_without_panicking() {
    let lex = Lexicon::from_words(&["ABC", "DEF", "GHI", "ADG", "BEH", "CFI"]);
    let l = list_solutions(&lex, &counts_from_str("ABCDEFGHI").unwrap(), &Budget { max_nodes: 2, max_time: None });
    assert!(l.capped && l.nodes <= 2 && l.solutions.is_empty());
}
```
- [ ] **Step 2:** `cargo test --release -p solver --test golden`. Expected: the 4 new tests FAIL.
- [ ] **Step 3:** Implement `search` and `list_solutions`. `list_solutions` collects into a `BTreeMap` and returns it as a sorted `Vec`.
- [ ] **Step 4:** `cargo test --release -p solver`. Expected: all PASS. If `staircase` fails, the move check is requiring perpendicular runs to be words. They only need to be in `pieces`.
- [ ] **Step 5: Commit.** `git commit -m "feat(solver): exhaustive word-placement search"`.

### Task 8: Cross-check against the reference

**Files:** Create `crates/solver/tests/cross_check.rs` (dev-deps: rand, rand_chacha).

- [ ] **Step 1: Write the test** `dfs_equals_reference_on_random_dictionaries`. For each density in `[(0.35, 0.08), (0.12, 0.03)]` and each seed in `0..5`, seed `ChaCha8Rng::seed_from_u64(seed)`:
  - Build a dictionary: keep each 3-letter string over `AERST` with the first probability and each 4-letter string with the second.
  - Draw 30 racks: size uniform in 5..=9, letters uniform from `AERST`, redrawing any rack over the maxima (A2 E2 R3 S2 T3).
  - For each rack, assert that the `list_solutions(.., UNLIMITED)` keys equal the `solve_reference` keys. On failure, print the rack, seed and density, the first key found by only one side, and that side's grid.

  After the loops, assert that at least one rack was unsolvable, and that at least 100 solutions are cyclic (Σ word lengths − tiles > words − 1). A Python calibration of these settings gave 36 of 40 sparse racks solvable, and 1,968 cyclic solutions among 40 dense racks.
- [ ] **Step 2:** `cargo test --release -p solver --test cross_check`. Expected: PASS. If it fails, fix the search, never the test. The reference is the definition of correct here.
- [ ] **Step 3: Commit.** `git commit -m "test(solver): cross-check search against reference"`.

### Task 9: Features, `solve_rack` and `babble solve`

**Files:** Create `crates/solver/src/stats.rs`. Modify `crates/solver/src/lib.rs` and `crates/babble/src/main.rs`.

**Interfaces — Produces:**
```rust
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RackResult {
    pub n_solutions: u64, pub capped: bool,
    pub min_words: u8, pub max_words: u8, pub longest_word_min: u8, // 0 when unsolvable
    pub best_rarity: u32,                                           // UNRANKED when unsolvable or the best needs an unranked word
    pub best_solution: Option<String>, pub best_grid: Option<String>,
    pub rarity_hist: [u64; N_BUCKETS],
    pub search_nodes: u64, pub cand_us: u64, pub search_us: u64,
}
pub fn solve_rack(lex: &Lexicon, rack: &Counts, budget: &Budget) -> RackResult;
// stats.rs
pub(crate) struct Stats; // new(), add(&mut self, lex, key: &[WordId], grid: &Grid), finish(self, &Outcome) -> RackResult
```
`add` runs once per new key. It updates the counts, word-count range, `longest_word_min` and the histogram (`bucket(max rank of the key)`). It replaces the best solution when `(rarity, key)` is smaller, storing `key_text` and `grid.render()`. No other grids are kept.

- [ ] **Step 1: Write the failing tests** (`solver/src/stats.rs` tests; `ex()` builds the spec-example lexicon with the given ranks):
```rust
fn ex(ranks: &[(&str, u32)]) -> (Lexicon, Counts) {
    let mut lex = Lexicon::from_words(&["DOG", "GOD", "LUTZ", "ROOMFUL"]);
    lex.attach_ranks(&Ranks::from_pairs(ranks)).unwrap();
    (lex, counts_from_str("DFGLLMOORTUZ").unwrap())
}
#[test] fn features_for_spec_example() {
    let (lex, rack) = ex(&[("DOG", 300), ("GOD", 500), ("LUTZ", 60_000), ("ROOMFUL", 40_000)]);
    let r = solve_rack(&lex, &rack, &Budget::UNLIMITED);
    assert_eq!((r.n_solutions, r.capped, r.min_words, r.max_words, r.longest_word_min), (2, false, 3, 3, 7));
    assert_eq!((r.best_rarity, r.best_solution.as_deref()), (60_000, Some("DOG LUTZ ROOMFUL")));
    let mut hist = [0; N_BUCKETS]; hist[8] = 2;
    assert_eq!(r.rarity_hist, hist);
    let words = grid::validate(&Grid::parse(r.best_grid.as_deref().unwrap()).unwrap(), &rack, |l| lex.lookup(l).is_some());
    assert_eq!(words.unwrap().join(" "), "DOG LUTZ ROOMFUL");
}
#[test] fn rarity_beats_alphabetical_order() {
    let (lex, rack) = ex(&[("DOG", 5_000), ("GOD", 300), ("LUTZ", 200), ("ROOMFUL", 400)]);
    let r = solve_rack(&lex, &rack, &Budget::UNLIMITED);
    assert_eq!((r.best_rarity, r.best_solution.as_deref()), (400, Some("GOD LUTZ ROOMFUL")));
    let mut hist = [0; N_BUCKETS]; hist[0] = 1; hist[3] = 1;
    assert_eq!(r.rarity_hist, hist);
}
#[test] fn unranked_word_goes_to_last_bucket() {
    let r = { let (lex, rack) = ex(&[("DOG", 300), ("GOD", 500), ("ROOMFUL", 400)]); solve_rack(&lex, &rack, &Budget::UNLIMITED) };
    assert_eq!((r.best_rarity, r.rarity_hist[10]), (UNRANKED, 2));
}
#[test] fn unsolvable_rack() {
    let r = solve_rack(&Lexicon::from_words(&["CAT"]), &counts_from_str("ACST").unwrap(), &Budget::UNLIMITED);
    assert_eq!((r.n_solutions, r.min_words, r.best_solution, r.rarity_hist), (0, 0, None, [0; N_BUCKETS]));
}
```
- [ ] **Step 2:** `cargo test --release -p solver`. Expected: FAIL. Implement. Then run it again. Expected: PASS.
- [ ] **Step 3:** Add `babble solve <RACK> [--dict] [--ranks] [--node-budget N] [--grids]`. Print one line per solution (with `--grids`, the rendered grid underneath), then `n_solutions`, `capped`, `best_rarity`, `best_solution`, `search_nodes` and the time taken. A missing ranks file prints a warning, and the solve continues unranked. A bad rack exits 2 with the `counts_from_str` message.
- [ ] **Step 4: Real-dictionary check.** Add an ignored test in `crates/babble/tests/nwl.rs` that solves `DFGLLMOORTUZ` against `data/words.db` and asserts `n_solutions == 1_982`. The independent brute force gave that count with 203 candidates. Run `cargo test --release -p babble -- --ignored`. Expected: PASS. Also run `cargo run --release -p babble -- solve dfgllmoortuz | tail -6` and check that it reports 1982.
- [ ] **Step 5: Commit.** `git commit -m "feat: rack features and babble solve"`.

### Task 10: Runner: schema, provenance, shards, resume, `babble run`

**Files:** Create `crates/runner/src/{schema.rs,shard.rs,progress.rs}` (add `rayon` and `indicatif`). Modify `crates/runner/src/lib.rs` and `crates/babble/src/main.rs`.

**Interfaces — Consumes:** `write_atomic`, `read_parquet`, `solve_rack`, `RackEntry`, `Lexicon`, `Ranks`, `dice_hash`. **Produces:**
```rust
#[derive(Clone, Debug, PartialEq)]
pub struct Provenance { pub dict_hash: String, pub freq_hash: String, pub wordfreq_version: String, pub dice_hash: String,
                        pub rarity_edges: String, pub solver_version: String, pub node_budget: u64, pub time_budget_ms: u64 }
impl Provenance {
    pub fn new(lex: &Lexicon, ranks: Option<&Ranks>, budget: &Budget, solver_version: &str) -> Provenance;
    pub fn to_metadata(&self) -> Vec<(String, String)>;            // keys "babble.<field>"
    pub fn from_metadata(kv: &[(String, String)]) -> Option<Provenance>;
    pub fn mismatch(&self, other: &Provenance) -> Option<String>;   // first differing field name, ignoring solver_version
}
#[derive(Clone, Debug, PartialEq)]
pub struct SummaryRow { pub rack_id: u64, pub rack: String, pub weight: u32, pub vowels: u8, pub solvable: bool,
    pub n_solutions: u64, pub capped: bool, pub min_words: u8, pub max_words: u8, pub longest_word_min: u8,
    pub best_rarity: Option<u32>, pub best_solution: Option<String>, pub best_grid: Option<String>,
    pub rarity_hist: [u64; N_BUCKETS], pub search_nodes: u64, pub solve_us: u64 }
impl SummaryRow { pub fn new(e: &RackEntry, r: &RackResult) -> SummaryRow; } // best_rarity None when unsolvable or UNRANKED
pub fn to_batch(rows: &[SummaryRow]) -> RecordBatch;
pub fn read_shard(path: &Path) -> anyhow::Result<(Vec<SummaryRow>, Provenance)>;
pub fn shard_ranges(n: usize, shards: u32) -> Vec<Range<usize>>;   // the first n % shards ranges get one extra rack
pub fn shard_path(out: &Path, i: u32) -> PathBuf;                    // out/shard-00042.parquet
pub enum ShardState { Missing, Complete, Incomplete }
pub fn shard_state(path: &Path, expected_rows: usize, prov: &Provenance) -> anyhow::Result<ShardState>; // Err on provenance mismatch
pub struct RunConfig { pub out: PathBuf, pub shards: u32, pub budget: Budget, pub prov: Provenance }
pub struct RunSummary { pub solved_shards: u32, pub skipped_shards: u32, pub capped: u64 }
pub fn run(cfg: &RunConfig, lex: &Lexicon, racks: &[RackEntry]) -> anyhow::Result<RunSummary>;
// runner::progress (shared by run, dry run, retry, verify, pilot)
pub struct Progress;  // Sync, so worker threads can call it
impl Progress {
    pub fn new(label: &str, total: u64) -> Progress;  // indicatif bar on a terminal, else Progress::lines to stderr every 30 s
    pub fn lines(label: &str, total: u64, every: Duration, out: Box<dyn Write + Send>) -> Progress;
    pub fn inc(&self, n: u64); pub fn add_capped(&self, n: u64); pub fn set_message(&self, msg: &str); pub fn finish(&self);
}
```
Progress line format: `run: 3/10 racks (30.0%) | 412.3 racks/s | elapsed 0:00:07 | ETA 0:00:17 | capped 0 | <message>`. The rate and ETA count only racks solved in this session, so a resumed run doesn't show an inflated rate.
Column order (the Parquet column names match the `SummaryRow` fields, except `capped` → `n_solutions_capped`): `rack_id UInt64, rack Utf8, weight UInt32, vowels UInt8, solvable Boolean, n_solutions UInt64, n_solutions_capped Boolean, min_words UInt8, max_words UInt8, longest_word_min UInt8, best_rarity UInt32?, best_solution Utf8?, best_grid Utf8?, rarity_hist List<UInt64>, search_nodes UInt64, solve_us UInt64` (`?` = nullable). `best_solution` holds the words space-separated. `run` works through the shards in order and skips `Complete` ones. Within a shard it solves the racks with rayon `par_iter`, keeps rack order, writes the file with `write_atomic` and the provenance metadata, and calls `Progress::inc` as each rack finishes. Before it starts, it prints either `starting: 1,000 shards, 15,800,439 racks` or `resuming: 412 of 1,000 shards complete (6,509,000 racks done); 9,291,439 racks to go`, and the progress total covers only the racks still to do. After each shard it prints the shard number and its slowest rack.

- [ ] **Step 1: Write the failing tests** (`shard.rs`). The fixture is the spec-example lexicon (`DOG GOD LUTZ ROOMFUL`) with racks `AABBBCDDFHHI`(32), `DFGLLMOORTUZ`(160) and `ORRTTUVWWYYZ`(32), sorted, in a temp dir, with `shards: 2`:
```rust
#[test] fn shard_ranges_split_evenly() {
    let r = shard_ranges(15_800_439, 1000);
    assert_eq!((r.len(), r[0].len(), r[438].len(), r[439].len(), r[999].end), (1000, 15_801, 15_801, 15_800, 15_800_439));
}
#[test] fn run_writes_then_resumes() {
    // run → solved_shards == 2; read_shard of both files gives 3 rows in id order;
    // the DFGLLMOORTUZ row has n_solutions 2 and best_solution "DOG LUTZ ROOMFUL";
    // run again → skipped_shards == 2, solved_shards == 0
}
#[test] fn truncated_shard_is_redone() {
    // run; truncate shard-00000.parquet to 10 bytes; write junk to shard-00001.parquet.tmp
    // run → solved_shards == 1; both shards then read back cleanly
}
#[test] fn provenance_mismatch_refuses() {
    // run; then run with prov.dict_hash = "other" → Err whose message contains "dict_hash"
}
```
In `progress.rs`, write the test `progress_lines_report_counts`. Create `Progress::lines("run", 10, Duration::ZERO, buf)`, where `buf` is a test `Write` that shares a `Vec<u8>` through `Arc<Mutex<_>>`. Call `inc(3)`, then assert that the captured text contains `3/10 racks (30.0%)` and `capped 0`. Then call `add_capped(1)` and `inc(1)`, and assert that the text contains `4/10` and `capped 1`.
- [ ] **Step 2:** `cargo test --release -p runner`. Expected: FAIL. Implement. Then run it again. Expected: PASS.
- [ ] **Step 3:** Add `babble run --out out --shards 1000 --node-budget N --time-budget-ms T [--dict] [--ranks]`. Ranks are required here: if the file is missing, exit with "generate data/ranks.tsv first (Task 4)". `solver_version` comes from `env!("BABBLE_GIT_SHA")`.
- [ ] **Step 4: Smoke test.** Run `cargo run --release -p babble -- run --out /private/tmp/babble-smoke --shards 100000 --node-budget 1000000 --time-budget-ms 10000`, watch the progress line update, and stop it with Ctrl-C after 2 or 3 shards. Run it again and check that it prints `resuming:` and skips those shards. Run it a third time with its output piped through `| cat`, and check that it prints plain progress lines instead of a bar. Then `duckdb -c "select count(*), sum(solvable::int) from '/private/tmp/babble-smoke/*.parquet'"`. Expected: the row count is a multiple of about 158. Delete the folder afterwards.
- [ ] **Step 5: Commit.** `git commit -m "feat(runner): sharded parquet run with resume"`.

### Task 11: `babble verify` and `babble retry`

**Files:** Create `crates/runner/src/verify.rs`. Modify `lib.rs` and `main.rs`.

**Interfaces — Produces:**
```rust
pub struct VerifyOptions { pub out: PathBuf, pub partial: bool, pub sample: usize, pub seed: u64, pub resolve: usize }
pub struct VerifyReport { pub files: usize, pub rows: u64, pub failures: Vec<String>, pub solver_versions: BTreeSet<String> }
pub fn verify(o: &VerifyOptions, lex: &Lexicon) -> anyhow::Result<VerifyReport>;   // failures listed, not returned as Err
pub struct RetrySummary { pub retried: u64, pub still_capped: u64 }
pub fn retry(out: &Path, lex: &Lexicon, budget: &Budget) -> anyhow::Result<RetrySummary>;
```
`verify` reads only `shard-*.parquet` in the folder, so it also works on the pilot's folder. Each failure names the file and rack.
- **Every file:** its provenance matches the lexicon's `dict_hash` and `freq_hash` and the other files. Report the set of `solver_version` values.
- **Every row:**
  - Σ `rarity_hist` = `n_solutions`;
  - `solvable` ⇔ `n_solutions > 0`;
  - `best_solution` and `best_grid` are null exactly when the rack is unsolvable;
  - `rack` = the `RackId` display;
  - `vowels` is correct.
- **Unless `partial`:**
  - row ids equal `enumerate_racks()` in order, with equal weights;
  - Σ weight = 2,176,782,336;
  - zero capped rows.
- **`sample` rows** (seeded): `best_grid` passes `grid::validate`, its words equal `best_solution`, and `best_rarity` equals the largest rank among them (null ↔ `UNRANKED`).
- **`resolve` rows:** re-solve with the file's budget and compare every column except `solve_us`.

`retry`: for each shard with capped rows, re-solve those racks with `budget`, replace their rows, and rewrite the file atomically with `babble.retry_node_budget` added to its metadata. `babble verify` exits 1 when there are failures.

- [ ] **Step 1: Write the failing tests** (Task 10's fixture, after `run`):
  - `clean_run_verifies`: `partial: true, sample: 3, resolve: 3` → no failures.
  - `tampered_rows_are_caught`: rewrite the shard so the DFGLLMOORTUZ row has `best_solution = "GOD LUTZ ROOMFUL"` and `rarity_hist[0] += 1`. Verify must report two failures, both naming `DFGLLMOORTUZ`.
  - `retry_clears_caps`: run with `Budget { max_nodes: 1, .. }`, so the DFGLLMOORTUZ row is capped; then `retry` with `UNLIMITED` → `still_capped == 0`, the row has `n_solutions == 2`, and verify is clean.
- [ ] **Step 2:** `cargo test --release -p runner`. Expected: FAIL. Implement. Then run it again. Expected: PASS.
- [ ] **Step 3:** Add `babble verify --out DIR [--partial] [--sample N] [--seed S] [--resolve K]` and `babble retry --out DIR --node-budget N [--time-budget-ms T]`.
- [ ] **Step 4: Commit.** `git commit -m "feat(runner): verify and retry"`.

### Task 12: Estimates: `babble run --dry-run` and the pilot, then stop for decisions

**Files:** Create `crates/runner/src/estimate.rs`. Modify `lib.rs`, `main.rs` and `BABBLE.md` §9.

**Interfaces — Consumes:** `solve_rack`, `RackResult` (with `Default`), `shard_ranges`, `shard_state`, `RunConfig`, `Progress`, `to_batch`, `write_atomic`. **Produces:**
```rust
#[derive(Clone, Debug, PartialEq)]
pub struct PilotRack { pub entry: RackEntry, pub stratum: u8, pub stratum_size: u64 }
pub fn strata_sizes(racks: &[RackEntry]) -> [u64; 20];
pub fn sample(racks: &[RackEntry], n: usize, seed: u64) -> Vec<PilotRack>;   // interleaved; see below
pub enum Limit { All, Time(Duration) }
pub struct Sampled { pub rack: PilotRack, pub result: RackResult }
pub fn solve_pool(lex: &Lexicon, pool: &[PilotRack], limit: Limit, budget: &Budget, progress: &Progress) -> (Vec<Sampled>, Duration);
#[derive(Debug)]
pub struct Estimate { pub racks_remaining: u64, pub shards_complete: u32, pub shards: u32, pub solved: u64, pub capped: u64,
                      pub cpu_secs: f64, pub cpu_secs_se: f64, pub parallelism: f64,
                      pub wall_secs: f64, pub wall_low: f64, pub wall_high: f64, pub slowest: Option<(RackId, u64, u64)> } // (rack, µs, nodes)
impl std::fmt::Display for Estimate;
pub fn estimate(samples: &[Sampled], strata: &[u64; 20], wall: Duration) -> Estimate;  // shard fields left 0 for the caller
pub fn weighted_quantile(values: &[(f64, f64)], q: f64) -> f64;   // smallest value whose cumulative weight >= q × total
pub fn dry_run(cfg: &RunConfig, lex: &Lexicon, racks: &[RackEntry], time: Duration, seed: u64) -> anyhow::Result<Estimate>;
pub struct PilotOptions { pub n: usize, pub seed: u64, pub budget: Budget, pub out: PathBuf }
pub fn pilot(o: &PilotOptions, lex: &Lexicon, racks: &[RackEntry], prov: &Provenance) -> anyhow::Result<String>; // report text
```
**Strata.** Sort the given racks by `(weight, id)` and cut them into 10 equal-count deciles, with the first `len % 10` deciles one rack larger. A rack's stratum is `(vowels − 2) × 10 + decile`. Over all racks, that gives 20 strata of 684,471 to 895,573 racks each.

**`sample`.** Draw ⌈n/20⌉ racks from each stratum without replacement (all of them if the stratum is smaller), in a seeded random order. Interleave them round-robin (stratum 0, 1, …, 19, 0, 1, …) and cut the result to `n`. Every prefix is then balanced across strata, so a time-boxed run can stop at any point.

**`solve_pool`.** One worker per core (`std::thread::scope`) takes the next index from an `AtomicUsize`. With `Limit::Time(d)`, workers stop taking racks once `d` has passed. Racks already being solved finish, and each is bounded by the time budget. It returns the samples and the wall time.

**`estimate`.** The time for a sampled rack is `cand_us + search_us`.
- For each stratum *s* with N*s* racks and *n*s* ≥ 2 samples, take the mean and sample variance. A stratum with N*s* > 0 but fewer than 2 samples uses the mean and variance of all samples.
- CPU = Σ N*s*·mean*s*.
- SE = √(Σ N*s*²·var*s* / *n*s*).
- Parallelism = Σ sampled time ÷ wall.
- Wall = CPU ÷ parallelism, with a 95% range of (CPU ± 1.96·SE) ÷ parallelism (the low end floored at 0).

`Display` prints:
```
dry run: 5m 00s, 48,213 racks solved, 0 capped
remaining: 15,800,439 racks (0 of 1,000 shards complete)
estimate: 41.2 CPU-hours → 6h 05m on this machine (95% range 5h 40m – 6h 31m)
slowest rack seen: ABCDEFGHIJKL 12.4 s, 3,100,000 nodes
note: a short sample can miss rare, very slow racks; the pilot gives a fuller picture
```
**`dry_run`.** It takes the remaining racks: every rack in a shard that isn't `Complete` (a provenance mismatch errors exactly as `run` does). It computes strata over those racks, takes `sample(remaining, 1_000_000, seed)` and calls `solve_pool` with `Limit::Time`. Every 10 s it sets the progress message to the running estimate. It **writes nothing**. If no racks remain, it says so and returns at once.

**`pilot`.** It calls `sample(racks, n, seed)` and `solve_pool(Limit::All)`, then writes three files:
- `out/shard-00000.parquet`: the summary rows, sorted by id, so `verify --partial` works on it;
- `out/strata.parquet`: `rack_id, stratum, stratum_size, cand_us, search_us`;
- `out/report.txt`: the `Estimate` block, followed by the report below.

**Report contents** (each sampled rack counts `stratum_size / sampled_in_stratum` racks):
- solve time p50/p90/p99/max;
- the share of estimated time spent on unsolvable racks;
- the solvable share, counting racks and also weighting by dice weight;
- `n_solutions` p50/p90/p99/max;
- `search_nodes` p50/p99/p99.9/max, and the number of capped racks;
- the share of time spent building candidates (Σ`cand_us` ÷ Σ total);
- the 20 slowest racks, with time, nodes and `n_solutions`.

- [ ] **Step 1: Write the failing tests:**
```rust
#[test] fn weighted_quantiles() {
    let v = [(1.0, 1.0), (2.0, 1.0), (10.0, 2.0)];
    assert_eq!((weighted_quantile(&v, 0.5), weighted_quantile(&v, 0.75), weighted_quantile(&v, 1.0)), (2.0, 10.0, 10.0));
}
#[test] fn sample_is_stratified_and_deterministic() {
    let (racks, _) = dice::enumerate_racks();
    let s = sample(&racks, 10_000, 1);
    assert_eq!(s, sample(&racks, 10_000, 1));
    assert_eq!(s.len(), 10_000);
    assert_eq!(s[..20].iter().map(|p| p.stratum).collect::<Vec<_>>(), (0..20).collect::<Vec<u8>>());
    for k in 0..20u8 { assert_eq!(s.iter().filter(|p| p.stratum == k).count(), 500); }
    let sizes = strata_sizes(&racks);
    assert_eq!((sizes.iter().sum::<u64>(), sizes.iter().min()), (15_800_439, Some(&684_471)));
}
#[test] fn estimate_math() {
    let mut strata = [0u64; 20]; strata[0] = 100; strata[1] = 300;
    let mk = |stratum: u8, us: u64| Sampled {
        rack: PilotRack { entry: RackEntry { id: RackId(0), weight: 1 }, stratum, stratum_size: strata[stratum as usize] },
        result: RackResult { search_us: us, ..Default::default() },
    };
    let e = estimate(&[mk(0, 10), mk(0, 30), mk(1, 100), mk(1, 100)], &strata, Duration::from_micros(60));
    let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
    assert!(close(e.cpu_secs, 0.032) && close(e.cpu_secs_se, 0.001) && close(e.parallelism, 4.0), "{e:?}");
    assert!(close(e.wall_secs, 0.008) && close(e.wall_low, 0.00751) && close(e.wall_high, 0.00849), "{e:?}");
}
#[test] fn dry_run_writes_nothing_and_counts_only_remaining() {
    // Task 10 fixture, empty out dir: dry_run(.., Duration::from_millis(300), 1) → racks_remaining == 3, solved == 3
    // (the pool runs out early), and the out dir is still empty afterwards.
    // run(); dry_run again → racks_remaining == 0 and shards_complete == 2.
}
```
- [ ] **Step 2:** `cargo test --release -p runner estimate`. Expected: FAIL. Implement. Then run it again. Expected: PASS.
- [ ] **Step 3:** Add `babble run --dry-run [--minutes 5] [--seed 1]`, which takes every other `run` option, and `babble pilot --sample 10000 --seed 1 --out pilot`, with defaults `--node-budget 100000000 --time-budget-ms 60000`.
- [ ] **Step 4: Try the dry run.** `cargo run --release -p babble -- run --dry-run --out out --node-budget 100000000 --time-budget-ms 60000`. Expected: progress updates for about 5 minutes, then the estimate block. `ls out` shows no shard files.
- [ ] **Step 5: Run the pilot.** `caffeinate -i cargo run --release -p babble -- pilot --sample 10000 --seed 1 --out pilot`, then `cargo run --release -p babble -- verify --out pilot --partial --sample 1000 --resolve 20`. Expected: 0 failures.
- [ ] **Step 6:** Add a new "§9.1 Pilot results (date)" section to BABBLE.md. Put the 5-minute dry-run estimate and `pilot/report.txt` in it, and say whether the two estimates agree. Commit with `git commit -m "docs: pilot results"`.
- [ ] **Step 7: STOP.** Bring the report to the owner. The decisions are:
  - the node and time budgets for the full run;
  - whether the projected wall-clock time is acceptable on this Mac;
  - whether a §7 **[DECIDE]** item (stronger pruning, a different candidate index, or strategy B) should be planned before Task 13.

  Any such work gets its own plan.

### Task 13: Full run (after the Task 12 decisions)

- [ ] **Step 1: Check the gate.** BABBLE.md records the owner's budgets. `cargo test --release --workspace` and `cargo test --release --workspace -- --ignored` both pass.
- [ ] **Step 2:** `cargo run --release -p babble -- run --dry-run --out out --shards 1000 --node-budget <N> --time-budget-ms <T>`. Record the estimate in BABBLE.md.
- [ ] **Step 3:** `caffeinate -i cargo run --release -p babble -- run --out out --shards 1000 --node-budget <N> --time-budget-ms <T> 2>&1 | tee out/run.log`. If it's interrupted, rerun the same command; it prints `resuming:` and carries on. To see the remaining time partway through, stop it and run the `--dry-run` command again. The estimate then covers only the racks still to do.
- [ ] **Step 4:** Repeat `cargo run --release -p babble -- retry --out out --node-budget <larger>` until `still_capped == 0`.
- [ ] **Step 5:** `cargo run --release -p babble -- verify --out out --sample 10000 --seed 1 --resolve 100`. Expected: 0 failures, and exactly one solver version.
- [ ] **Step 6:** `duckdb -c "select count(*), sum(weight), sum(n_solutions_capped::int), sum(solvable::int), sum(weight) filter (where solvable) / 2176782336.0 from 'out/shard-*.parquet'"`. Expected: `15800439 | 2176782336 | 0 | … | …`. Record the result in BABBLE.md §12, then `git commit -m "docs: full run complete"`. `out/` stays out of git.
