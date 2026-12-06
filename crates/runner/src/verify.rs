//! `babble verify` (an independent check of a finished run) and `babble retry`
//! (re-solve capped racks with a bigger budget).

use std::collections::{BTreeMap, BTreeSet, HashSet};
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
    /// Uncapped rows that were actually re-solved (at most `resolve`).
    pub resolved: usize,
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
    /// Rows that can be re-solved: not capped, and with a valid rack id.
    resolvable: u64,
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

fn footer_meta(path: &Path) -> Result<Meta> {
    let reader = SerializedFileReader::new(File::open(path).with_context(|| format!("opening {}", path.display()))?)?;
    let kvs = reader.metadata().file_metadata().key_value_metadata();
    Ok(kvs.map(|kvs| kvs.iter().map(|kv| (kv.key.clone(), kv.value.clone().unwrap_or_default())).collect()).unwrap_or_default())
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

/// A rack id that `dice` can decode without panicking: the top 4 bits clear, every 5-bit field a
/// letter, letters sorted, and no letter beyond its dice maximum.
fn valid_rack(id: u64) -> bool {
    if id >> 60 != 0 || (0..12).any(|pos| (id >> (55 - 5 * pos)) & 31 >= 25) {
        return false;
    }
    let counts = RackId(id).counts();
    RackId::from_counts(&counts) == RackId(id) && counts.iter().zip(dice::letter_max().iter()).all(|(c, m)| c <= m)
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
    if !valid_rack(row.rack_id) {
        bad.push(format!("rack_id {:#x} is not a valid rack", row.rack_id));
        return bad;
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
/// The rack id must already be known valid.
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
    let expected = (rarity != UNRANKED).then_some(rarity);
    if row.best_rarity != expected {
        bad.push(format!("best_rarity is {:?}, but the grid's words have rarity {expected:?}", row.best_rarity));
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

type Meta = Vec<(String, String)>;

fn load(path: &Path) -> Result<(Vec<SummaryRow>, Meta, Provenance)> {
    let (batches, meta) = read_parquet(path)?;
    let prov = Provenance::from_metadata(&meta).context("missing or malformed babble.* provenance metadata")?;
    Ok((rows_from_batches(&batches)?, meta, prov))
}

/// Provenance problems against the loaded dictionary and (when given) ranks.
fn provenance_problems(prov: &Provenance, lex: &Lexicon, ranks: Option<&Ranks>) -> Vec<String> {
    let mut bad = Vec::new();
    if prov.dict_hash != lex.dict_hash {
        bad.push(format!("dict_hash {} differs from the dictionary's {}", prov.dict_hash, lex.dict_hash));
    }
    if let Some(r) = ranks
        && prov.freq_hash != r.hash
    {
        bad.push(format!("freq_hash {} differs from the ranks file's {}", prov.freq_hash, r.hash));
    }
    bad
}

/// Re-solving an uncapped row reproduces it exactly under any node budget at least as large as the
/// one it was solved with, so use the larger of the file's and a retry's. No time cap: that isn't
/// reproducible under machine load.
fn resolve_budget(prov: &Provenance, meta: &Meta) -> Budget {
    let retry = meta.iter().find(|(k, _)| k == RETRY_NODES_KEY).and_then(|(_, v)| v.parse::<u64>().ok());
    Budget { max_nodes: prov.node_budget.max(retry.unwrap_or(0)), max_time: None }
}

fn is_resolvable(row: &SummaryRow) -> bool {
    !row.capped && valid_rack(row.rack_id)
}

fn check_file(
    cx: &Checks,
    path: &Path,
    offset: u64,
    n_rows: u64,
    grid_idx: &HashSet<u64>,
    progress: &Progress,
) -> FileOutcome {
    let file = name(path);
    let mut out = FileOutcome::default();
    let fail = |out: &mut FileOutcome, rack: &str, msg: String| {
        let who = if rack.is_empty() { String::new() } else { format!(" {rack}") };
        out.failures.push(format!("{file}{who}: {msg}"));
    };
    let (rows, _, prov) = match load(path) {
        Ok(x) => x,
        Err(e) => {
            fail(&mut out, "", format!("unreadable: {e:#}"));
            return out;
        }
    };
    for m in provenance_problems(&prov, cx.lex, cx.ranks) {
        fail(&mut out, "", m);
    }
    if rows.len() as u64 != n_rows {
        fail(&mut out, "", format!("holds {} rows, its footer says {n_rows}", rows.len()));
    }
    if let Some(racks) = cx.racks
        && offset as usize + rows.len() > racks.len()
    {
        fail(&mut out, "", format!("has rows beyond the {} racks", racks.len()));
    }
    for (i, row) in rows.iter().enumerate() {
        let g = offset + i as u64;
        out.weight += u64::from(row.weight);
        out.resolvable += u64::from(is_resolvable(row));
        for m in check_row(row) {
            fail(&mut out, &row.rack, m);
        }
        if let Some(racks) = cx.racks {
            if let Some(e) = racks.get(g as usize)
                && (e.id.0 != row.rack_id || e.weight != row.weight)
            {
                fail(&mut out, &row.rack, format!("expected rack {} (weight {}) at position {g}", e.id, e.weight));
            }
            if row.capped {
                fail(&mut out, &row.rack, "is capped (run `babble retry`)".to_string());
            }
        }
        if grid_idx.contains(&g) && valid_rack(row.rack_id) {
            for m in check_grid(row, cx.lex) {
                fail(&mut out, &row.rack, m);
            }
        }
    }
    progress.inc(1);
    out.prov = Some(prov);
    out
}

/// Re-solve the chosen resolvable rows of one file (`picks` are ordinals among its resolvable rows).
fn resolve_file(lex: &Lexicon, path: &Path, picks: &[u64]) -> Failures {
    let file = name(path);
    let mut failures = Failures::default();
    let (rows, meta, prov) = match load(path) {
        Ok(x) => x,
        Err(e) => {
            failures.push(format!("{file}: unreadable: {e:#}"));
            return failures;
        }
    };
    let budget = resolve_budget(&prov, &meta);
    let resolvable: Vec<&SummaryRow> = rows.iter().filter(|r| is_resolvable(r)).collect();
    for &p in picks {
        let Some(&row) = resolvable.get(p as usize) else {
            failures.push(format!("{file}: changed while verifying"));
            continue;
        };
        let entry = RackEntry { id: RackId(row.rack_id), weight: row.weight };
        let fresh = SummaryRow::new(&entry, &solve_rack(lex, &entry.id.counts(), &budget));
        let cols = differing_columns(row, &fresh);
        if !cols.is_empty() {
            failures.push(format!("{file} {}: re-solve differs in {}", row.rack, cols.join(", ")));
        }
    }
    failures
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
    let all_racks = (!o.partial).then(|| dice::enumerate_racks().0);
    let cx = Checks { lex, ranks, racks: all_racks.as_deref() };
    let progress = Progress::new("verify", files.len() as u64);
    let outcomes: Vec<FileOutcome> = files
        .par_iter()
        .zip(&offsets)
        .zip(&footer)
        .map(|((path, &offset), &n)| check_file(&cx, path, offset, n, &grid_idx, &progress))
        .collect();
    progress.finish();

    let mut weight = 0u64;
    let mut solver_versions = BTreeSet::new();
    let mut first: Option<(&Path, Provenance)> = None;
    let mut resolvable = Vec::with_capacity(files.len());
    for (path, outcome) in files.iter().zip(outcomes) {
        weight += outcome.weight;
        resolvable.push(outcome.resolvable);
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

    // Draw the re-solve sample from the resolvable rows only, so caps can't thin it out.
    let n_resolvable: u64 = resolvable.iter().sum();
    let mut picks: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
    let mut resolved = 0;
    for mut ordinal in sample_indices(&mut rng, n_resolvable, o.resolve) {
        let file = resolvable.iter().position(|&n| {
            let here = ordinal < n;
            if !here {
                ordinal -= n;
            }
            here
        });
        if let Some(f) = file {
            picks.entry(f).or_default().push(ordinal);
            resolved += 1;
        }
    }
    let resolve_progress = Progress::new("resolve", resolved as u64);
    let results: Vec<Failures> = picks
        .par_iter()
        .map(|(&f, p)| {
            let r = resolve_file(lex, &files[f], p);
            resolve_progress.inc(p.len() as u64);
            r
        })
        .collect();
    resolve_progress.finish();
    for r in results {
        failures.append(r);
    }
    Ok(VerifyReport {
        files: files.len(),
        rows: total,
        resolved,
        failures: failures.list,
        omitted_failures: failures.omitted,
        solver_versions,
    })
}

#[derive(Debug)]
pub struct RetrySummary {
    /// Capped racks that were re-solved.
    pub retried: u64,
    /// Of those, the ones still capped under the new budget.
    pub still_capped: u64,
}

/// Re-solve the capped racks of every shard with `budget` and rewrite each changed shard atomically.
///
/// Nothing is rewritten unless every file matches the dictionary, `ranks` (when given) and the
/// first file's provenance. The original provenance stays, so `babble run` still sees a matching
/// shard; the new budget is recorded as `babble.retry_node_budget` and `babble.retry_time_budget_ms`.
pub fn retry(out: &Path, lex: &Lexicon, ranks: Option<&Ranks>, budget: &Budget) -> Result<RetrySummary> {
    let files = shard_files(out)?;
    let mut first: Option<(&Path, Provenance)> = None;
    for path in &files {
        let meta = footer_meta(path)?;
        let prov = Provenance::from_metadata(&meta).with_context(|| format!("{}: missing babble.* provenance metadata", path.display()))?;
        if let Some(problem) = provenance_problems(&prov, lex, ranks).into_iter().next() {
            bail!("{}: {problem}", path.display());
        }
        match &first {
            None => first = Some((path, prov)),
            Some((first_path, first_prov)) => {
                if let Some(field) = first_prov.mismatch(&prov) {
                    bail!("{}: {field} differs from {}", path.display(), first_path.display());
                }
            }
        }
    }
    let progress = Progress::new("retry", files.len() as u64);
    let mut summary = RetrySummary { retried: 0, still_capped: 0 };
    for path in &files {
        progress.set_message(&name(path));
        let (mut rows, meta, _) = load(path).with_context(|| format!("reading {}", path.display()))?;
        let capped: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].capped).collect();
        if !capped.is_empty() {
            if let Some(&i) = capped.iter().find(|&&i| !valid_rack(rows[i].rack_id)) {
                bail!("{}: row {i} has an invalid rack_id {:#x}", path.display(), rows[i].rack_id);
            }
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
            // Only our own keys: the Arrow writer adds `ARROW:schema` itself.
            let mut meta: Meta = meta
                .into_iter()
                .filter(|(k, _)| k.starts_with("babble.") && k != RETRY_NODES_KEY && k != RETRY_TIME_KEY)
                .collect();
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
    use lexicon::Ranks;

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
        assert!(r.failures.iter().any(|f| f.contains("the files hold 3 rows, but there are 15800439 racks")), "{:?}", r.failures);
        assert!(r.failures.iter().any(|f| f.contains("weights sum to 224")), "{:?}", r.failures);
    }

    #[test]
    fn retry_clears_caps() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        run_with(dir.path(), &lex, &racks, Budget { max_nodes: 1, max_time: None });
        let capped = verify(&opts(dir.path(), 0, 0), &lex, None).unwrap();
        assert!(capped.failures.is_empty(), "{:?}", capped.failures);
        let s = retry(dir.path(), &lex, None, &Budget::UNLIMITED).unwrap();
        assert!(s.retried >= 1);
        assert_eq!(s.still_capped, 0);
        let rows: Vec<_> = (0..2).flat_map(|i| read_shard(&shard_path(dir.path(), i)).unwrap().0).collect();
        let row = rows.iter().find(|r| r.rack == "DFGLLMOORTUZ").unwrap();
        assert_eq!((row.n_solutions, row.capped), (2, false));
        let r = verify(&opts(dir.path(), 3, 3), &lex, None).unwrap();
        assert!(r.failures.is_empty(), "{:?}", r.failures);
    }

    fn all_rows(dir: &Path) -> Vec<crate::schema::SummaryRow> {
        (0..2).flat_map(|i| read_shard(&shard_path(dir, i)).unwrap().0).collect()
    }

    /// Rewrite shard `i` through `edit`, keeping its provenance metadata.
    fn rewrite(dir: &Path, i: u32, edit: impl FnOnce(&mut Vec<crate::schema::SummaryRow>, &mut Provenance)) {
        let p = shard_path(dir, i);
        let (mut rows, mut prov) = read_shard(&p).unwrap();
        edit(&mut rows, &mut prov);
        write_atomic(&p, &to_batch(&rows), &prov.to_metadata()).unwrap();
    }

    #[test]
    fn resolve_catches_a_consistent_tamper() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        run_with(dir.path(), &lex, &racks, Budget::UNLIMITED);
        rewrite(dir.path(), 0, |rows, _| {
            rows.iter_mut().find(|r| r.rack == "DFGLLMOORTUZ").unwrap().search_nodes += 1;
        });
        let r = verify(&opts(dir.path(), 0, 0), &lex, None).unwrap();
        assert!(r.failures.is_empty(), "row-level checks can't see it: {:?}", r.failures);
        let r = verify(&opts(dir.path(), 0, 3), &lex, None).unwrap();
        assert_eq!(r.resolved, 3);
        assert_eq!(r.failures.len(), 1, "{:?}", r.failures);
        assert!(r.failures[0].contains("DFGLLMOORTUZ") && r.failures[0].contains("search_nodes"), "{:?}", r.failures);
    }

    #[test]
    fn resolve_samples_only_uncapped_rows() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        run_with(dir.path(), &lex, &racks, Budget { max_nodes: 1, max_time: None });
        let uncapped = all_rows(dir.path()).iter().filter(|r| !r.capped).count();
        assert!(uncapped < 3, "the fixture must have a capped row");
        let r = verify(&opts(dir.path(), 0, 3), &lex, None).unwrap();
        assert_eq!(r.resolved, uncapped);
        assert!(r.failures.is_empty(), "{:?}", r.failures);
    }

    #[test]
    fn provenance_mismatches_are_reported_and_block_retry() {
        let (lex, racks) = fixture();
        let budget = Budget { max_nodes: 1, max_time: None };
        let fresh = || {
            let dir = tempfile::tempdir().unwrap();
            run_with(dir.path(), &lex, &racks, budget);
            dir
        };
        // Files disagree with each other.
        let dir = fresh();
        rewrite(dir.path(), 1, |_, p| p.dice_hash = "other".into());
        let r = verify(&opts(dir.path(), 0, 0), &lex, None).unwrap();
        assert!(r.failures.iter().any(|f| f.contains("shard-00001.parquet") && f.contains("dice_hash differs")), "{:?}", r.failures);
        let before = std::fs::read(shard_path(dir.path(), 0)).unwrap();
        let err = retry(dir.path(), &lex, None, &Budget::UNLIMITED).unwrap_err().to_string();
        assert!(err.contains("dice_hash"), "{err}");
        assert_eq!(std::fs::read(shard_path(dir.path(), 0)).unwrap(), before, "nothing may be rewritten");
        // Both files carry a dictionary hash that isn't the lexicon's.
        let dir = fresh();
        for i in 0..2 {
            rewrite(dir.path(), i, |_, p| p.dict_hash = "other".into());
        }
        let r = verify(&opts(dir.path(), 0, 0), &lex, None).unwrap();
        assert_eq!(r.failures.iter().filter(|f| f.contains("dict_hash")).count(), 2, "{:?}", r.failures);
        let err = retry(dir.path(), &lex, None, &Budget::UNLIMITED).unwrap_err().to_string();
        assert!(err.contains("dict_hash"), "{err}");
        // Wrong ranks file.
        let dir = fresh();
        let ranks = Ranks { hash: "abc".into(), ..Ranks::from_pairs(&[("DOG", 1)]) };
        let r = verify(&opts(dir.path(), 0, 0), &lex, Some(&ranks)).unwrap();
        assert_eq!(r.failures.iter().filter(|f| f.contains("freq_hash")).count(), 2, "{:?}", r.failures);
        let err = retry(dir.path(), &lex, Some(&ranks), &Budget::UNLIMITED).unwrap_err().to_string();
        assert!(err.contains("freq_hash"), "{err}");
    }

    #[test]
    fn retry_keeps_rows_order_and_provenance_and_resume_still_skips() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        let budget = Budget { max_nodes: 1, max_time: None };
        run_with(dir.path(), &lex, &racks, budget);
        let before = all_rows(dir.path());
        let keys = |i| {
            let mut k: Vec<String> = crate::parquet_io::read_parquet(&shard_path(dir.path(), i)).unwrap().1.into_iter().map(|kv| kv.0).collect();
            k.sort();
            k
        };
        let keys_before = keys(0);
        let s = retry(dir.path(), &lex, None, &Budget::UNLIMITED).unwrap();
        assert_eq!(s.retried, before.iter().filter(|r| r.capped).count() as u64);
        let after = all_rows(dir.path());
        assert_eq!(after.iter().map(|r| r.rack_id).collect::<Vec<_>>(), before.iter().map(|r| r.rack_id).collect::<Vec<_>>());
        for (b, a) in before.iter().zip(&after) {
            if !b.capped {
                assert_eq!(a, b);
            }
        }
        // Shard 0 held the capped row: same keys plus the two retry keys, none duplicated.
        let mut want = keys_before.clone();
        want.extend(["babble.retry_node_budget".to_string(), "babble.retry_time_budget_ms".to_string()]);
        want.sort();
        assert_eq!(keys(0), want);
        let (_, meta) = crate::parquet_io::read_parquet(&shard_path(dir.path(), 0)).unwrap();
        assert!(meta.contains(&("babble.node_budget".into(), "1".into())));
        assert!(meta.contains(&("babble.retry_node_budget".into(), u64::MAX.to_string())));
        // The original provenance is intact, so a resume with the original arguments skips both shards.
        let prov = Provenance::new(&lex, None, &budget, "test");
        let cfg = RunConfig { out: dir.path().to_path_buf(), shards: 2, budget, prov };
        let s = run(&cfg, &lex, &racks).unwrap();
        assert_eq!((s.solved_shards, s.skipped_shards), (0, 2));
    }

    #[test]
    fn corrupt_rack_id_is_a_failure_not_a_panic() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        run_with(dir.path(), &lex, &racks, Budget::UNLIMITED);
        for bad in [0x0FFF_FFFF_FFFF_FFFFu64, u64::MAX, 0] {
            rewrite(dir.path(), 0, |rows, _| rows[0].rack_id = bad);
            let r = verify(&opts(dir.path(), 3, 3), &lex, None).unwrap();
            assert!(r.failures.iter().any(|f| f.contains("not a valid rack")), "{bad:#x}: {:?}", r.failures);
        }
    }
}
