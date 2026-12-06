//! `babble verify` (an independent check of a finished run) and `babble retry`
//! (re-solve capped racks with a bigger budget).

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use dice::{ALPHABET, Letter, RackEntry, RackId};
use grid::{Grid, validate};
use lexicon::{Lexicon, Ranks, UNRANKED};
use parquet::file::reader::{FileReader, SerializedFileReader};
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rayon::prelude::*;
use solver::{Budget, solve_rack};

use crate::parquet_io::{read_parquet, write_atomic};
use crate::progress::Progress;
use crate::schema::{Provenance, SummaryRow, rows_from_batches, to_batch};

/// Failures kept per file, and in the report; the rest are only counted.
const MAX_FAILURES: usize = 1000;
const RETRY_NODES_KEY: &str = "babble.retry_node_budget";
const RETRY_TIME_KEY: &str = "babble.retry_time_budget_ms";

pub struct VerifyOptions {
    pub out: PathBuf,
    /// Skip the checks that need a complete run (all racks present, nothing capped).
    pub partial: bool,
    /// Rows whose `best_grid` is re-validated.
    pub sample: usize,
    pub seed: u64,
    /// Uncapped rows that are re-solved and compared.
    pub resolve: usize,
}

pub struct VerifyReport {
    pub files: usize,
    pub rows: u64,
    /// At most 1,000, each naming the file and the rack.
    pub failures: Vec<String>,
    /// Failures beyond the ones listed.
    pub omitted_failures: u64,
    pub solver_versions: BTreeSet<String>,
}

#[derive(Default)]
struct Failures {
    list: Vec<String>,
    omitted: u64,
}

impl Failures {
    fn push(&mut self, msg: String) {
        if self.list.len() < MAX_FAILURES {
            self.list.push(msg);
        } else {
            self.omitted += 1;
        }
    }

    fn append(&mut self, other: Failures) {
        self.omitted += other.omitted;
        for m in other.list {
            self.push(m);
        }
    }
}

/// What one file contributes to the report.
#[derive(Default)]
struct FileOutcome {
    prov: Option<Provenance>,
    weight: u64,
    failures: Failures,
}

fn name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// `out/shard-*.parquet`, sorted by name. Ignores `.tmp` files and anything else.
fn shard_files(out: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(out).with_context(|| format!("listing {}", out.display()))? {
        let path = entry?.path();
        let n = name(&path);
        if n.strip_prefix("shard-").and_then(|r| r.strip_suffix(".parquet")).is_some_and(|d| d.bytes().all(|b| b.is_ascii_digit())) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn footer_rows(path: &Path) -> Result<u64> {
    let reader = SerializedFileReader::new(File::open(path)?)?;
    Ok(reader.metadata().file_metadata().num_rows() as u64)
}

/// `k` distinct indices below `n` (all of them when `k >= n`).
fn sample_indices(rng: &mut ChaCha8Rng, n: u64, k: usize) -> HashSet<u64> {
    if k as u64 >= n {
        return (0..n).collect();
    }
    let mut set = HashSet::new();
    while set.len() < k {
        set.insert(rng.random_range(0..n));
    }
    set
}

/// The rank of a word given as text; `UNRANKED` for a word not in the lexicon.
fn rank_of(lex: &Lexicon, word: &str) -> u32 {
    let letters: Option<Vec<Letter>> = word.bytes().map(|b| ALPHABET.iter().position(|&a| a == b).map(|p| p as Letter)).collect();
    letters.and_then(|l| lex.lookup(&l)).map_or(UNRANKED, |id| lex.words[id as usize].rank)
}

/// Row-level consistency checks that need nothing but the row.
fn check_row(row: &SummaryRow) -> Vec<String> {
    let mut bad = Vec::new();
    let sum: u64 = row.rarity_hist.iter().sum();
    if sum != row.n_solutions {
        bad.push(format!("rarity_hist sums to {sum}, n_solutions {}", row.n_solutions));
    }
    if row.solvable != (row.n_solutions > 0) {
        bad.push(format!("solvable is {} but n_solutions is {}", row.solvable, row.n_solutions));
    }
    if row.best_solution.is_some() != row.solvable || row.best_grid.is_some() != row.solvable {
        bad.push(format!(
            "best_solution/best_grid must be null exactly when unsolvable (solvable {}, best_solution {}, best_grid {})",
            row.solvable,
            row.best_solution.is_some(),
            row.best_grid.is_some()
        ));
    }
    let id = RackId(row.rack_id);
    if row.rack != id.to_string() {
        bad.push(format!("rack text does not match rack_id {}", row.rack_id));
    }
    if row.vowels != dice::vowels(&id.counts()) {
        bad.push(format!("vowels is {}, expected {}", row.vowels, dice::vowels(&id.counts())));
    }
    bad
}

/// Sampled check: the grid is a legal arrangement of the rack that spells `best_solution`.
fn check_grid(row: &SummaryRow, lex: &Lexicon) -> Vec<String> {
    let (Some(text), Some(solution)) = (&row.best_grid, &row.best_solution) else { return Vec::new() };
    let Some(grid) = Grid::parse(text) else { return vec![format!("best_grid {text:?} does not parse")] };
    let words = match validate(&grid, &RackId(row.rack_id).counts(), |l| lex.lookup(l).is_some()) {
        Ok(w) => w,
        Err(e) => return vec![format!("best_grid {text} is invalid: {e:?}")],
    };
    let mut bad = Vec::new();
    if words.join(" ") != *solution {
        bad.push(format!("best_grid {text} spells {:?}, but best_solution is {solution:?}", words.join(" ")));
    }
    let rarity = words.iter().map(|w| rank_of(lex, w)).max().unwrap_or(UNRANKED);
    if row.best_rarity != (rarity != UNRANKED).then_some(rarity) {
        bad.push(format!("best_rarity is {:?}, but the grid's words have rarity {:?}", row.best_rarity, (rarity != UNRANKED).then_some(rarity)));
    }
    bad
}

/// Names of the columns (other than `solve_us`) in which two rows differ.
fn differing_columns(a: &SummaryRow, b: &SummaryRow) -> Vec<&'static str> {
    macro_rules! cols {
        ($($f:ident),*) => {{
            let mut d = Vec::new();
            $(if a.$f != b.$f { d.push(stringify!($f)); })*
            d
        }};
    }
    cols!(
        rack_id, rack, weight, vowels, solvable, n_solutions, capped, min_words, max_words, longest_word_min, best_rarity,
        best_solution, best_grid, rarity_hist, search_nodes
    )
}

struct Checks<'a> {
    lex: &'a Lexicon,
    ranks: Option<&'a Ranks>,
    racks: Option<&'a [RackEntry]>,
}

#[allow(clippy::too_many_arguments)]
fn check_file(
    cx: &Checks,
    path: &Path,
    offset: u64,
    n_rows: u64,
    grid_idx: &HashSet<u64>,
    resolve_idx: &HashSet<u64>,
    progress: &Progress,
) -> FileOutcome {
    let file = name(path);
    let mut out = FileOutcome::default();
    let fail = |out: &mut FileOutcome, rack: &str, msg: String| {
        let who = if rack.is_empty() { String::new() } else { format!(" {rack}") };
        out.failures.push(format!("{file}{who}: {msg}"));
    };
    let loaded = read_parquet(path).and_then(|(batches, meta)| {
        let prov = Provenance::from_metadata(&meta).context("missing or malformed babble.* provenance metadata")?;
        Ok((rows_from_batches(&batches)?, meta, prov))
    });
    let (rows, meta, prov) = match loaded {
        Ok(x) => x,
        Err(e) => {
            fail(&mut out, "", format!("unreadable: {e:#}"));
            return out;
        }
    };
    if prov.dict_hash != cx.lex.dict_hash {
        fail(&mut out, "", format!("dict_hash {} differs from the dictionary's {}", prov.dict_hash, cx.lex.dict_hash));
    }
    if let Some(r) = cx.ranks
        && prov.freq_hash != r.hash
    {
        fail(&mut out, "", format!("freq_hash {} differs from the ranks file's {}", prov.freq_hash, r.hash));
    }
    let mut resolve_budget = Budget { max_nodes: prov.node_budget, max_time: None };
    if let Some((_, v)) = meta.iter().find(|(k, _)| k == RETRY_NODES_KEY)
        && let Ok(n) = v.parse::<u64>()
    {
        resolve_budget.max_nodes = resolve_budget.max_nodes.max(n);
    }
    if rows.len() as u64 != n_rows {
        fail(&mut out, "", format!("holds {} rows, its footer says {n_rows}", rows.len()));
    }
    if let Some(racks) = cx.racks {
        let start = offset as usize;
        if start + rows.len() > racks.len() {
            fail(&mut out, "", format!("has rows beyond the {} racks", racks.len()));
        }
    }
    for (i, row) in rows.iter().enumerate() {
        let g = offset + i as u64;
        out.weight += u64::from(row.weight);
        for m in check_row(row) {
            fail(&mut out, &row.rack, m);
        }
        if let Some(racks) = cx.racks {
            match racks.get(g as usize) {
                Some(e) if e.id.0 == row.rack_id && e.weight == row.weight => {}
                Some(e) => fail(&mut out, &row.rack, format!("expected rack {} (weight {}) at position {g}", e.id, e.weight)),
                None => {}
            }
            if row.capped {
                fail(&mut out, &row.rack, "is capped (run `babble retry`)".to_string());
            }
        }
        if grid_idx.contains(&g) {
            for m in check_grid(row, cx.lex) {
                fail(&mut out, &row.rack, m);
            }
        }
        if resolve_idx.contains(&g) && !row.capped {
            let entry = RackEntry { id: RackId(row.rack_id), weight: row.weight };
            let fresh = SummaryRow::new(&entry, &solve_rack(cx.lex, &entry.id.counts(), &resolve_budget));
            let cols = differing_columns(row, &fresh);
            if !cols.is_empty() {
                fail(&mut out, &row.rack, format!("re-solve differs in {}", cols.join(", ")));
            }
        }
    }
    progress.inc(1);
    out.prov = Some(prov);
    out
}

/// Check every `shard-*.parquet` in `o.out`. Failures are listed in the report, not returned as `Err`.
///
/// `ranks` is the ranks file the run used; when given, each file's `freq_hash` must equal its hash.
pub fn verify(o: &VerifyOptions, lex: &Lexicon, ranks: Option<&Ranks>) -> Result<VerifyReport> {
    let files = shard_files(&o.out)?;
    if files.is_empty() {
        bail!("no shard-*.parquet files in {}", o.out.display());
    }
    let mut failures = Failures::default();
    let footer: Vec<u64> = files
        .par_iter()
        .map(|p| footer_rows(p).unwrap_or(0)) // an unreadable file is reported by `check_file`
        .collect();
    let mut offsets = Vec::with_capacity(files.len());
    let mut total = 0u64;
    for n in &footer {
        offsets.push(total);
        total += n;
    }
    let mut rng = ChaCha8Rng::seed_from_u64(o.seed);
    let grid_idx = sample_indices(&mut rng, total, o.sample);
    let resolve_idx = sample_indices(&mut rng, total, o.resolve);
    let all_racks = (!o.partial).then(|| dice::enumerate_racks().0);
    let cx = Checks { lex, ranks, racks: all_racks.as_deref() };
    let progress = Progress::new("verify", files.len() as u64);
    let outcomes: Vec<FileOutcome> = files
        .par_iter()
        .zip(&offsets)
        .zip(&footer)
        .map(|((path, &offset), &n)| check_file(&cx, path, offset, n, &grid_idx, &resolve_idx, &progress))
        .collect();
    progress.finish();

    let mut weight = 0u64;
    let mut solver_versions = BTreeSet::new();
    let mut first: Option<(&Path, Provenance)> = None;
    for (path, outcome) in files.iter().zip(outcomes) {
        weight += outcome.weight;
        failures.append(outcome.failures);
        let Some(prov) = outcome.prov else { continue };
        solver_versions.insert(prov.solver_version.clone());
        match first {
            None => first = Some((path, prov)),
            Some((first_path, ref first_prov)) => {
                if let Some(field) = first_prov.mismatch(&prov) {
                    failures.push(format!("{}: {field} differs from {}", name(path), name(first_path)));
                }
            }
        }
    }
    if let Some(racks) = cx.racks {
        if total != racks.len() as u64 {
            failures.push(format!("the files hold {total} rows, but there are {} racks", racks.len()));
        }
        if weight != 6u64.pow(12) {
            failures.push(format!("weights sum to {weight}, expected {}", 6u64.pow(12)));
        }
    }
    Ok(VerifyReport { files: files.len(), rows: total, failures: failures.list, omitted_failures: failures.omitted, solver_versions })
}

pub struct RetrySummary {
    /// Capped racks that were re-solved.
    pub retried: u64,
    /// Of those, the ones still capped under the new budget.
    pub still_capped: u64,
}

/// Re-solve the capped racks of every shard with `budget` and rewrite each changed shard atomically.
///
/// The original provenance stays, so `babble run` still sees a matching shard; the new budget is
/// recorded as `babble.retry_node_budget` and `babble.retry_time_budget_ms`.
pub fn retry(out: &Path, lex: &Lexicon, budget: &Budget) -> Result<RetrySummary> {
    let files = shard_files(out)?;
    let progress = Progress::new("retry", files.len() as u64);
    let mut summary = RetrySummary { retried: 0, still_capped: 0 };
    for path in &files {
        progress.set_message(&name(path));
        let (batches, meta) = read_parquet(path)?;
        let prov = Provenance::from_metadata(&meta).with_context(|| format!("{}: missing babble.* provenance metadata", path.display()))?;
        if prov.dict_hash != lex.dict_hash {
            bail!("{} was written with dict_hash {}, but the dictionary's is {}", path.display(), prov.dict_hash, lex.dict_hash);
        }
        let mut rows = rows_from_batches(&batches).with_context(|| format!("decoding {}", path.display()))?;
        let capped: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].capped).collect();
        if !capped.is_empty() {
            let fresh: Vec<SummaryRow> = capped
                .par_iter()
                .map(|&i| {
                    let entry = RackEntry { id: RackId(rows[i].rack_id), weight: rows[i].weight };
                    SummaryRow::new(&entry, &solve_rack(lex, &entry.id.counts(), budget))
                })
                .collect();
            let still = fresh.iter().filter(|r| r.capped).count() as u64;
            for (&i, row) in capped.iter().zip(fresh) {
                rows[i] = row;
            }
            let mut meta: Vec<_> = meta.into_iter().filter(|(k, _)| k != RETRY_NODES_KEY && k != RETRY_TIME_KEY).collect();
            meta.push((RETRY_NODES_KEY.into(), budget.max_nodes.to_string()));
            meta.push((RETRY_TIME_KEY.into(), budget.max_time.map_or(0, |d| d.as_millis() as u64).to_string()));
            write_atomic(path, &to_batch(&rows), &meta)?;
            summary.retried += capped.len() as u64;
            summary.still_capped += still;
            progress.add_capped(still);
        }
        progress.inc(1);
    }
    progress.finish();
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parquet_io::write_atomic;
    use crate::schema::{Provenance, read_shard, to_batch};
    use crate::shard::{RunConfig, run, shard_path};
    use crate::test_fixture::fixture;

    fn run_with(dir: &Path, lex: &Lexicon, racks: &[dice::RackEntry], budget: Budget) {
        let prov = Provenance::new(lex, None, &budget, "test");
        run(&RunConfig { out: dir.to_path_buf(), shards: 2, budget, prov }, lex, racks).unwrap();
    }

    fn opts(dir: &Path, sample: usize, resolve: usize) -> VerifyOptions {
        VerifyOptions { out: dir.to_path_buf(), partial: true, sample, seed: 1, resolve }
    }

    #[test]
    fn clean_run_verifies() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        run_with(dir.path(), &lex, &racks, Budget::UNLIMITED);
        let r = verify(&opts(dir.path(), 3, 3), &lex, None).unwrap();
        assert_eq!((r.files, r.rows), (2, 3));
        assert!(r.failures.is_empty(), "{:?}", r.failures);
        assert_eq!(r.solver_versions.iter().collect::<Vec<_>>(), ["test"]);
    }

    #[test]
    fn tampered_rows_are_caught() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        run_with(dir.path(), &lex, &racks, Budget::UNLIMITED);
        for i in 0..2 {
            let p = shard_path(dir.path(), i);
            let (mut rows, prov) = read_shard(&p).unwrap();
            let Some(row) = rows.iter_mut().find(|r| r.rack == "DFGLLMOORTUZ") else { continue };
            row.best_solution = Some("GOD LUTZ ROOMFUL".into());
            row.rarity_hist[0] += 1;
            write_atomic(&p, &to_batch(&rows), &prov.to_metadata()).unwrap();
        }
        let r = verify(&opts(dir.path(), 3, 0), &lex, None).unwrap();
        assert_eq!(r.failures.len(), 2, "{:?}", r.failures);
        assert!(r.failures.iter().all(|f| f.contains("DFGLLMOORTUZ") && f.contains("shard-0000")), "{:?}", r.failures);
    }

    #[test]
    fn incomplete_run_fails_unless_partial() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        run_with(dir.path(), &lex, &racks, Budget::UNLIMITED);
        let r = verify(&VerifyOptions { partial: false, ..opts(dir.path(), 0, 0) }, &lex, None).unwrap();
        assert!(!r.failures.is_empty());
    }

    #[test]
    fn retry_clears_caps() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        run_with(dir.path(), &lex, &racks, Budget { max_nodes: 1, max_time: None });
        let capped = verify(&opts(dir.path(), 0, 0), &lex, None).unwrap();
        assert!(capped.failures.is_empty(), "{:?}", capped.failures);
        let s = retry(dir.path(), &lex, &Budget::UNLIMITED).unwrap();
        assert!(s.retried >= 1);
        assert_eq!(s.still_capped, 0);
        let rows: Vec<_> = (0..2).flat_map(|i| read_shard(&shard_path(dir.path(), i)).unwrap().0).collect();
        let row = rows.iter().find(|r| r.rack == "DFGLLMOORTUZ").unwrap();
        assert_eq!((row.n_solutions, row.capped), (2, false));
        let r = verify(&opts(dir.path(), 3, 3), &lex, None).unwrap();
        assert!(r.failures.is_empty(), "{:?}", r.failures);
    }
}
