//! Sharded, resumable run: one Parquet file per contiguous range of racks.
//!
//! Each shard is written atomically (`write_atomic`), so a file under its final name is
//! either complete or unreadable. A rerun classifies every shard first and solves only
//! the ones that aren't `Complete`. Shards from a run with different provenance or a
//! different shard layout are refused, never mixed.

use std::fs;
use std::io::ErrorKind;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use dice::RackEntry;
use lexicon::Lexicon;
use rayon::prelude::*;
use solver::{Budget, solve_rack};

use crate::parquet_io::{read_parquet, write_atomic};
use crate::progress::{Progress, hms, sep};
use crate::schema::{Provenance, SummaryRow, rows_from_batches, to_batch};

/// `shards` contiguous ranges covering `0..n`; the first `n % shards` get one extra rack.
pub fn shard_ranges(n: usize, shards: u32) -> Vec<Range<usize>> {
    let s = shards as usize;
    let (base, extra) = (n / s, n % s);
    let mut start = 0;
    (0..s)
        .map(|i| {
            let len = base + usize::from(i < extra);
            start += len;
            start - len..start
        })
        .collect()
}

/// `out/shard-00042.parquet`.
pub fn shard_path(out: &Path, i: u32) -> PathBuf {
    out.join(format!("shard-{i:05}.parquet"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShardState {
    Missing,
    Complete,
    /// Present but unreadable, without provenance, or the wrong size: solve it again.
    Incomplete,
}

/// Classify one shard file. Errors when it carries provenance that differs from `prov`.
pub fn shard_state(path: &Path, expected_rows: usize, prov: &Provenance) -> Result<ShardState> {
    inspect(path, expected_rows, prov).map(|(state, _)| state)
}

/// `shard_state`, plus the rows when `Complete`.
fn inspect(path: &Path, expected_rows: usize, prov: &Provenance) -> Result<(ShardState, Vec<SummaryRow>)> {
    let incomplete = || Ok((ShardState::Incomplete, Vec::new()));
    if let Ok(false) = path.try_exists() {
        return Ok((ShardState::Missing, Vec::new()));
    }
    let Ok((batches, meta)) = read_parquet(path) else { return incomplete() };
    let Some(found) = Provenance::from_metadata(&meta) else { return incomplete() };
    if let Some(field) = prov.mismatch(&found) {
        bail!(
            "{} was written with {field} = {:?}, but this run has {field} = {:?} (a different dictionary, \
             ranks file or budget). Use a new --out dir rather than mixing results",
            path.display(),
            found.field(&field),
            prov.field(&field),
        );
    }
    match rows_from_batches(&batches) {
        Ok(rows) if rows.len() == expected_rows => Ok((ShardState::Complete, rows)),
        _ => incomplete(),
    }
}

/// The state of every shard of `cfg`. Errors, before anything is solved, on a shard with
/// different provenance, or on files from a different `--shards` layout.
pub fn shard_states(cfg: &RunConfig, racks: &[RackEntry]) -> Result<Vec<ShardState>> {
    ensure!(cfg.shards > 0, "--shards must be at least 1");
    let layout_hint = "was written with a different --shards. Rerun with the original --shards, or use a new --out dir";
    match fs::read_dir(&cfg.out) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("listing {}", cfg.out.display())),
        Ok(entries) => {
            for entry in entries {
                let name = entry.with_context(|| format!("listing {}", cfg.out.display()))?.file_name();
                let index = name.to_str().and_then(|n| n.strip_prefix("shard-")?.strip_suffix(".parquet")?.parse::<u64>().ok());
                if let Some(i) = index
                    && i >= u64::from(cfg.shards)
                {
                    bail!("{} is beyond --shards {}: {} {layout_hint}", cfg.out.join(name).display(), cfg.shards, cfg.out.display());
                }
            }
        }
    }
    let ranges = shard_ranges(racks.len(), cfg.shards);
    let results: Vec<Result<ShardState>> = ranges
        .par_iter()
        .enumerate()
        .map(|(i, range)| {
            let path = shard_path(&cfg.out, i as u32);
            let (state, rows) = inspect(&path, range.len(), &cfg.prov)?;
            if rows.iter().zip(&racks[range.clone()]).any(|(row, e)| row.rack_id != e.id.0) {
                bail!("{} does not hold the racks of shard {i} of {}: {} {layout_hint}", path.display(), cfg.shards, cfg.out.display());
            }
            Ok(state)
        })
        .collect();
    results.into_iter().collect()
}

pub struct RunConfig {
    pub out: PathBuf,
    pub shards: u32,
    pub budget: Budget,
    pub prov: Provenance,
}

#[derive(Debug)]
pub struct RunSummary {
    pub solved_shards: u32,
    pub skipped_shards: u32,
    /// Capped racks among the shards solved in this session.
    pub capped: u64,
}

/// Solve every shard that isn't `Complete`, in order, writing each atomically.
pub fn run(cfg: &RunConfig, lex: &Lexicon, racks: &[RackEntry]) -> Result<RunSummary> {
    ensure!(racks.windows(2).all(|w| w[0].id < w[1].id), "racks must be sorted by id, without duplicates");
    ensure!(
        (cfg.prov.node_budget, cfg.prov.time_budget_ms)
            == (cfg.budget.max_nodes, cfg.budget.max_time.map_or(0, |d| d.as_millis() as u64)),
        "the provenance budget doesn't match the run budget"
    );
    let states = shard_states(cfg, racks)?;
    let ranges = shard_ranges(racks.len(), cfg.shards);
    let is_done = |s: &&ShardState| **s == ShardState::Complete;
    let done_shards = states.iter().filter(is_done).count();
    let done_racks: usize = ranges.iter().zip(&states).filter(|(_, s)| is_done(s)).map(|(r, _)| r.len()).sum();
    let todo = racks.len() - done_racks;
    if done_shards == 0 {
        eprintln!("starting: {} shards, {} racks", sep(cfg.shards.into()), sep(racks.len() as u64));
    } else {
        eprintln!(
            "resuming: {} of {} shards complete ({} racks done); {} racks to go",
            sep(done_shards as u64),
            sep(cfg.shards.into()),
            sep(done_racks as u64),
            sep(todo as u64),
        );
    }
    let mut summary = RunSummary { solved_shards: 0, skipped_shards: done_shards as u32, capped: 0 };
    if todo == 0 {
        return Ok(summary);
    }
    fs::create_dir_all(&cfg.out).with_context(|| format!("creating {}", cfg.out.display()))?;
    let meta = cfg.prov.to_metadata();
    let progress = Progress::new("run", todo as u64);
    for (i, (range, state)) in ranges.iter().zip(&states).enumerate() {
        if *state == ShardState::Complete {
            continue;
        }
        let i = i as u32;
        progress.set_message(&format!("shard {i}"));
        let start = Instant::now();
        let rows: Vec<SummaryRow> = racks[range.clone()]
            .par_iter()
            .map(|e| {
                let r = solve_rack(lex, &e.id.counts(), &cfg.budget);
                if r.capped {
                    progress.add_capped(1);
                }
                progress.inc(1);
                SummaryRow::new(e, &r)
            })
            .collect();
        write_atomic(&shard_path(&cfg.out, i), &to_batch(&rows), &meta)?;
        let capped = rows.iter().filter(|r| r.capped).count() as u64;
        summary.solved_shards += 1;
        summary.capped += capped;
        progress.println(&shard_line(i, &rows, capped, start.elapsed()));
    }
    progress.finish();
    Ok(summary)
}

/// `shard 42 done: 158 racks in 0:00:21 (7.5 racks/s), 0 capped, slowest rack ABCDEFGHIJKL in 1,234 ms (5,678 nodes)`.
fn shard_line(i: u32, rows: &[SummaryRow], capped: u64, took: Duration) -> String {
    let rate = rows.len() as f64 / took.as_secs_f64().max(1e-9);
    let mut line =
        format!("shard {i} done: {} racks in {} ({rate:.1} racks/s), {} capped", sep(rows.len() as u64), hms(took.as_secs()), sep(capped));
    if let Some(r) = rows.iter().max_by_key(|r| r.solve_us) {
        line += &format!(", slowest rack {} in {} ms ({} nodes)", r.rack, sep(r.solve_us / 1000), sep(r.search_nodes));
    }
    line
}

#[cfg(test)]
mod tests {
    use dice::RackId;

    use super::*;
    use crate::schema::read_shard;

    fn fixture() -> (Lexicon, Vec<RackEntry>) {
        let lex = Lexicon::from_words(&["DOG", "GOD", "LUTZ", "ROOMFUL"]);
        let mut racks: Vec<RackEntry> = [("AABBBCDDFHHI", 32), ("DFGLLMOORTUZ", 160), ("ORRTTUVWWYYZ", 32)]
            .iter()
            .map(|&(s, weight)| RackEntry { id: RackId::parse(s).unwrap(), weight })
            .collect();
        racks.sort_by_key(|e| e.id);
        (lex, racks)
    }

    fn config(out: &Path, lex: &Lexicon) -> RunConfig {
        let budget = Budget::UNLIMITED;
        RunConfig { out: out.to_path_buf(), shards: 2, budget, prov: Provenance::new(lex, None, &budget, "test") }
    }

    fn read_all(out: &Path) -> Vec<crate::schema::SummaryRow> {
        (0..2).flat_map(|i| read_shard(&shard_path(out, i)).unwrap().0).collect()
    }

    #[test]
    fn shard_ranges_split_evenly() {
        let r = shard_ranges(15_800_439, 1000);
        assert_eq!(
            (r.len(), r[0].len(), r[438].len(), r[439].len(), r[999].end),
            (1000, 15_801, 15_801, 15_800, 15_800_439)
        );
    }

    #[test]
    fn run_writes_then_resumes() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), &lex);
        let s = run(&cfg, &lex, &racks).unwrap();
        assert_eq!((s.solved_shards, s.skipped_shards), (2, 0));
        let rows = read_all(dir.path());
        assert_eq!(rows.iter().map(|r| r.rack_id).collect::<Vec<_>>(), racks.iter().map(|e| e.id.0).collect::<Vec<_>>());
        let row = rows.iter().find(|r| r.rack == "DFGLLMOORTUZ").unwrap();
        assert_eq!((row.n_solutions, row.best_solution.as_deref()), (2, Some("DOG LUTZ ROOMFUL")));
        let s = run(&cfg, &lex, &racks).unwrap();
        assert_eq!((s.solved_shards, s.skipped_shards), (0, 2));
    }

    #[test]
    fn truncated_shard_is_redone() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), &lex);
        run(&cfg, &lex, &racks).unwrap();
        std::fs::OpenOptions::new().write(true).open(shard_path(dir.path(), 0)).unwrap().set_len(10).unwrap();
        std::fs::write(dir.path().join("shard-00001.parquet.tmp"), b"junk").unwrap();
        let s = run(&cfg, &lex, &racks).unwrap();
        assert_eq!((s.solved_shards, s.skipped_shards), (1, 1));
        assert_eq!(read_all(dir.path()).len(), 3);
    }

    #[test]
    fn shard_state_classifies() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), &lex);
        let p = shard_path(dir.path(), 0);
        assert_eq!(p.file_name().unwrap(), "shard-00000.parquet");
        assert_eq!(shard_state(&p, 2, &cfg.prov).unwrap(), ShardState::Missing);
        run(&cfg, &lex, &racks).unwrap();
        assert_eq!(shard_state(&p, 2, &cfg.prov).unwrap(), ShardState::Complete);
        assert_eq!(shard_state(&p, 3, &cfg.prov).unwrap(), ShardState::Incomplete);
        let other_budget = Provenance { node_budget: 5, ..cfg.prov.clone() };
        let err = shard_state(&p, 2, &other_budget).unwrap_err().to_string();
        assert!(err.contains("node_budget") && err.contains("shard-00000.parquet"), "{err}");
        let newer_solver = Provenance { solver_version: "newer".into(), ..cfg.prov.clone() };
        assert_eq!(shard_state(&p, 2, &newer_solver).unwrap(), ShardState::Complete);
        let (rows, _) = read_shard(&p).unwrap();
        crate::parquet_io::write_atomic(&p, &crate::schema::to_batch(&rows), &[]).unwrap();
        assert_eq!(shard_state(&p, 2, &other_budget).unwrap(), ShardState::Incomplete);
    }

    #[test]
    fn changed_shard_count_refuses() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path(), &lex);
        run(&cfg, &lex, &racks).unwrap();
        // 3 shards: shard 1 now expects rack 1 but the file holds rack 2 (same row count).
        cfg.shards = 3;
        let err = run(&cfg, &lex, &racks).unwrap_err().to_string();
        assert!(err.contains("shard-00001.parquet") && err.contains("--shards"), "{err}");
        // 1 shard: shard-00001.parquet would be left over and duplicate racks.
        cfg.shards = 1;
        let err = run(&cfg, &lex, &racks).unwrap_err().to_string();
        assert!(err.contains("shard-00001.parquet") && err.contains("--shards"), "{err}");
        cfg.shards = 2;
        assert_eq!(run(&cfg, &lex, &racks).unwrap().skipped_shards, 2);
    }

    #[test]
    fn provenance_mismatch_refuses() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path(), &lex);
        run(&cfg, &lex, &racks).unwrap();
        cfg.prov.dict_hash = "other".into();
        let err = run(&cfg, &lex, &racks).unwrap_err();
        assert!(format!("{err:#}").contains("dict_hash"), "{err:#}");
    }
}
