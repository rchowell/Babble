//! `babble pilot`: solve a stratified sample to completion, then write its rows, its strata and a
//! report for choosing the run's budgets.

use std::fs::{self, File};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use arrow::array::{ArrayRef, UInt8Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use dice::RackEntry;
use lexicon::Lexicon;
use solver::Budget;

use crate::estimate::{
    Estimate, Limit, STRATA, Sampled, add_space, estimate, sample_from, sizes_of, solve_pool, stratify, total_us,
    weighted_quantile,
};
use crate::parquet_io::{read_parquet, write_atomic};
use crate::progress::{Progress, bytes, sep};
use crate::schema::{Provenance, SummaryRow, to_batch};
use crate::shard::shard_path;

/// Pilot files carry these keys, so a pilot never overwrites a run's `shard-00000.parquet`.
const PILOT_SAMPLE_KEY: &str = "babble.pilot_sample";
const PILOT_SEED_KEY: &str = "babble.pilot_seed";

pub struct PilotOptions {
    /// Racks to sample.
    pub n: usize,
    pub seed: u64,
    pub budget: Budget,
    pub out: PathBuf,
}

/// Solve a stratified sample of `racks` to completion and write `out/shard-00000.parquet` (the
/// summary rows, sorted by id), then `out/strata.parquet` and `out/report.txt`. Returns the report.
///
/// Refuses an `out` that holds a run's shards, or a pilot shard from a different provenance.
pub fn pilot(o: &PilotOptions, lex: &Lexicon, racks: &[RackEntry], prov: &Provenance) -> Result<String> {
    ensure!(o.n > 0, "the pilot needs at least one rack");
    ensure!(
        (prov.node_budget, prov.time_budget_ms) == (o.budget.max_nodes, o.budget.max_time.map_or(0, |d| d.as_millis() as u64)),
        "the provenance budget doesn't match the pilot budget"
    );
    check_pilot_out(&o.out, prov)?;
    let strata = stratify(racks);
    let sizes = sizes_of(&strata);
    let pool = sample_from(racks, &strata, o.n, o.seed);
    drop(strata);
    eprintln!("pilot: solving {} racks sampled from {} (seed {})", sep(pool.len() as u64), sep(racks.len() as u64), o.seed);
    let progress = Progress::new("pilot", pool.len() as u64);
    let (samples, wall) = solve_pool(lex, &pool, Limit::All, &o.budget, &progress);
    progress.finish();

    let mut meta = prov.to_metadata();
    meta.push((PILOT_SAMPLE_KEY.to_string(), o.n.to_string()));
    meta.push((PILOT_SEED_KEY.to_string(), o.seed.to_string()));
    let mut e = estimate(&samples, &sizes, wall);
    add_space(&mut e, &samples, &sizes, &meta, &o.out, racks.len())?;

    fs::create_dir_all(&o.out).with_context(|| format!("creating {}", o.out.display()))?;
    let (strata_path, report_path) = (o.out.join("strata.parquet"), o.out.join("report.txt"));
    // An older pilot's report must not survive next to a new shard if this one stops halfway.
    for stale in [&report_path, &strata_path] {
        match fs::remove_file(stale) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e).with_context(|| format!("removing {}", stale.display())),
            _ => {}
        }
    }
    let mut sorted: Vec<&Sampled> = samples.iter().collect();
    sorted.sort_by_key(|s| s.rack.entry.id);
    let rows: Vec<SummaryRow> = sorted.iter().map(|s| SummaryRow::new(&s.rack.entry, &s.result)).collect();
    let shard = shard_path(&o.out, 0);
    write_atomic(&shard, &to_batch(&rows), &meta).with_context(|| format!("writing {}", shard.display()))?;
    let shard_bytes = fs::metadata(&shard).with_context(|| format!("reading {}", shard.display()))?.len();
    let text = report(&e, &samples, o, prov, shard_bytes);
    write_atomic(&strata_path, &strata_batch(&sorted), &meta).with_context(|| format!("writing {}", strata_path.display()))?;
    write_text_atomic(&report_path, &text)?;
    Ok(text)
}

/// Refuse an out dir that holds a run's shards, or a pilot shard from a different provenance.
fn check_pilot_out(out: &Path, prov: &Provenance) -> Result<()> {
    let entries = match fs::read_dir(out) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        r => r.with_context(|| format!("listing {}", out.display()))?,
    };
    let hint = "Use a new --out dir, or remove it";
    for entry in entries {
        let name = entry.with_context(|| format!("listing {}", out.display()))?.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("shard-") && name.ends_with(".parquet") && name != "shard-00000.parquet" {
            bail!("{} holds {name}, so it is a run's output, not a pilot's. Use a new --out dir", out.display());
        }
    }
    let path = shard_path(out, 0);
    if !path.exists() {
        return Ok(());
    }
    let (_, meta) = read_parquet(&path).with_context(|| format!("{} exists but can't be read. {hint}", path.display()))?;
    if !meta.iter().any(|(k, _)| k == PILOT_SAMPLE_KEY) {
        bail!("{} is not a pilot's (it may be a run's shard). Use a new --out dir", path.display());
    }
    let found = Provenance::from_metadata(&meta).with_context(|| format!("{} has no provenance. {hint}", path.display()))?;
    if let Some(field) = prov.mismatch(&found) {
        bail!(
            "{} was written with {field} = {:?}, but this pilot has {field} = {:?}. {hint}",
            path.display(),
            found.field(&field),
            prov.field(&field)
        );
    }
    Ok(())
}

/// `rack_id, stratum, stratum_size, cand_us, search_us`.
fn strata_batch(sorted: &[&Sampled]) -> RecordBatch {
    let u64s = |f: &dyn Fn(&Sampled) -> u64| -> ArrayRef { Arc::new(sorted.iter().map(|s| f(s)).collect::<UInt64Array>()) };
    let schema = Schema::new(vec![
        Field::new("rack_id", DataType::UInt64, false),
        Field::new("stratum", DataType::UInt8, false),
        Field::new("stratum_size", DataType::UInt64, false),
        Field::new("cand_us", DataType::UInt64, false),
        Field::new("search_us", DataType::UInt64, false),
    ]);
    let columns = vec![
        u64s(&|s| s.rack.entry.id.0),
        Arc::new(sorted.iter().map(|s| s.rack.stratum).collect::<UInt8Array>()) as ArrayRef,
        u64s(&|s| s.rack.stratum_size),
        u64s(&|s| s.result.cand_us),
        u64s(&|s| s.result.search_us),
    ];
    RecordBatch::try_new(Arc::new(schema), columns).expect("columns match the schema")
}

/// Write `<path>.tmp`, fsync, rename onto `path`.
fn write_text_atomic(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("txt.tmp");
    let result = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("writing {}", path.display()))
}

/// `118.2 ms` or `8.10 s`.
fn time_text(us: f64) -> String {
    if us < 1e6 { format!("{:.1} ms", us / 1e3) } else { format!("{:.2} s", us / 1e6) }
}

/// The pilot report: the estimate block, then the distributions the run's budgets are chosen from,
/// then the budgets and provenance. `shard_bytes` is the size of the pilot's shard on disk.
fn report(e: &Estimate, samples: &[Sampled], o: &PilotOptions, prov: &Provenance, shard_bytes: u64) -> String {
    use std::fmt::Write as _;
    let mut per_stratum = [0u64; STRATA];
    for s in samples {
        per_stratum[s.rack.stratum as usize] += 1;
    }
    // Each sampled rack stands for stratum_size / sampled_in_stratum racks.
    let w = |s: &Sampled| s.rack.stratum_size as f64 / per_stratum[s.rack.stratum as usize] as f64;
    let us = |s: &Sampled| total_us(&s.result) as f64;
    let quantiles = |f: &dyn Fn(&Sampled) -> f64, qs: [f64; 4]| -> [f64; 4] {
        let v: Vec<(f64, f64)> = samples.iter().map(|s| (f(s), w(s))).collect();
        qs.map(|q| weighted_quantile(&v, q))
    };
    let sum = |pick: &dyn Fn(&Sampled) -> bool, f: &dyn Fn(&Sampled) -> f64| -> f64 { samples.iter().filter(|s| pick(s)).map(f).sum() };
    let pct = |num: f64, den: f64| if den > 0.0 { 100.0 * num / den } else { 0.0 };
    let all = |_: &Sampled| true;
    let unsolvable = |s: &Sampled| s.result.n_solutions == 0;
    let capped = |s: &Sampled| s.result.capped;
    let time = sum(&all, &|s| w(s) * us(s));
    let rolls = |s: &Sampled| w(s) * f64::from(s.rack.entry.weight);
    let n_capped = samples.iter().filter(|s| capped(s)).count();
    let capped_unsolved = samples.iter().filter(|s| capped(s) && unsolvable(s)).count();
    let count = |x: f64| sep(x.round() as u64);

    let mut r = String::new();
    let _ = writeln!(r, "{e}\n");
    let _ = writeln!(
        r,
        "pilot: {} racks sampled from {} in {STRATA} strata (vowels \u{d7} weight decile), seed {}; each sampled rack \
         stands for stratum_size / sampled_in_stratum racks",
        sep(samples.len() as u64),
        sep(e.racks_remaining),
        o.seed
    );
    let per_row = |b: f64, n: u64| if n > 0 { b / n as f64 } else { 0.0 };
    let _ = writeln!(
        r,
        "pilot shard: shard-00000.parquet is {} on disk, {:.0} bytes/row with its footer; the output projection above \
         is {:.0} bytes/row before footers (Parquet \u{f7} raw = {:.2})",
        bytes(shard_bytes as f64),
        per_row(shard_bytes as f64, samples.len() as u64),
        per_row(e.output_bytes, e.racks_remaining),
        e.compression
    );
    let t = quantiles(&us, [0.5, 0.9, 0.99, 1.0]).map(time_text);
    let _ = writeln!(r, "solve time per rack: p50 {}, p90 {}, p99 {}, max {}", t[0], t[1], t[2], t[3]);
    let mut line = format!("time spent on unsolvable racks: {:.1}% of the estimated total", pct(sum(&unsolvable, &|s| w(s) * us(s)), time));
    if capped_unsolved > 0 {
        line += &format!(" (including {capped_unsolved} capped racks with no solution found)");
    }
    let _ = writeln!(r, "{line}");
    let _ = writeln!(
        r,
        "solvable: {:.1}% of racks, {:.1}% weighting by dice weight",
        pct(sum(&|s| !unsolvable(s), &w), sum(&all, &w)),
        pct(sum(&|s| !unsolvable(s), &rolls), sum(&all, &rolls))
    );
    let n = quantiles(&|s| s.result.n_solutions as f64, [0.5, 0.9, 0.99, 1.0]).map(count);
    let _ = writeln!(r, "solutions per rack: p50 {}, p90 {}, p99 {}, max {}", n[0], n[1], n[2], n[3]);
    let nodes = quantiles(&|s| s.result.search_nodes as f64, [0.5, 0.99, 0.999, 1.0]).map(count);
    let _ = writeln!(r, "search nodes per rack: p50 {}, p99 {}, p99.9 {}, max {}", nodes[0], nodes[1], nodes[2], nodes[3]);
    let _ = writeln!(
        r,
        "capped: {} of {} sampled racks (about {} of all racks)",
        sep(n_capped as u64),
        sep(samples.len() as u64),
        count(sum(&capped, &w))
    );
    let _ = writeln!(r, "time spent building candidates: {:.1}% of the estimated total", pct(sum(&all, &|s| w(s) * s.result.cand_us as f64), time));

    let mut slow: Vec<&Sampled> = samples.iter().collect();
    slow.sort_by_key(|s| (std::cmp::Reverse(total_us(&s.result)), s.rack.entry.id));
    slow.truncate(20);
    let _ = writeln!(r, "\n{} slowest racks (time, search nodes, solutions):", slow.len());
    for s in slow {
        let flag = if s.result.capped { "  capped" } else { "" };
        let _ = writeln!(
            r,
            "  {}  {:>10}  {:>13} nodes  {:>11} solutions{flag}",
            s.rack.entry.id,
            time_text(us(s)),
            sep(s.result.search_nodes),
            sep(s.result.n_solutions)
        );
    }
    let time_budget = if prov.time_budget_ms == 0 { "none".to_string() } else { format!("{} ms", sep(prov.time_budget_ms)) };
    let _ = writeln!(r, "\nbudgets: node budget {}, time budget {time_budget}", sep(prov.node_budget));
    let _ = writeln!(r, "provenance:");
    for (k, v) in [
        ("dict_hash", &prov.dict_hash),
        ("freq_hash", &prov.freq_hash),
        ("wordfreq_version", &prov.wordfreq_version),
        ("dice_hash", &prov.dice_hash),
        ("rarity_edges", &prov.rarity_edges),
        ("solver_version", &prov.solver_version),
    ] {
        let _ = writeln!(r, "  {k}: {v}");
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::read_shard;
    use crate::shard::{RunConfig, run};
    use crate::test_fixture::fixture;
    use crate::verify::{VerifyOptions, verify};

    #[test]
    fn pilot_writes_a_verifiable_shard_strata_and_report() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pilot");
        let budget = Budget::UNLIMITED;
        let prov = Provenance::new(&lex, None, &budget, "test");
        let o = PilotOptions { n: 3, seed: 1, budget, out: out.clone() };
        let text = pilot(&o, &lex, &racks, &prov).unwrap();
        assert_eq!(fs::read_to_string(out.join("report.txt")).unwrap(), text);
        for want in ["dry run: ", "\noutput: ~", "\npeak memory: ", "bytes/row", "slowest racks", &prov.dict_hash] {
            assert!(text.contains(want), "{want:?} missing from\n{text}");
        }
        let (rows, found) = read_shard(&out.join("shard-00000.parquet")).unwrap();
        assert_eq!(found, prov);
        assert_eq!(rows.iter().map(|r| r.rack_id).collect::<Vec<_>>(), racks.iter().map(|e| e.id.0).collect::<Vec<_>>());
        let (batches, _) = read_parquet(&out.join("strata.parquet")).unwrap();
        let cols: Vec<String> = batches[0].schema().fields().iter().map(|f| f.name().clone()).collect();
        assert_eq!(cols.join(","), "rack_id,stratum,stratum_size,cand_us,search_us");
        assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 3);
        let v = VerifyOptions { out: out.clone(), partial: true, sample: 3, seed: 1, resolve: 3 };
        let report = verify(&v, &lex, None).unwrap();
        assert!(report.failures.is_empty(), "{:?}", report.failures);

        // Same provenance: overwrite. Different provenance, or a run's shards: refuse.
        pilot(&o, &lex, &racks, &prov).unwrap();
        let other = Budget { max_nodes: 5, ..budget };
        let o2 = PilotOptions { budget: other, out: out.clone(), ..o };
        let err = pilot(&o2, &lex, &racks, &Provenance::new(&lex, None, &other, "test")).unwrap_err().to_string();
        assert!(err.contains("node_budget") && err.contains("shard-00000.parquet"), "{err}");
        let run_dir = dir.path().join("run");
        run(&RunConfig { out: run_dir.clone(), shards: 2, budget, prov: prov.clone() }, &lex, &racks).unwrap();
        let o3 = PilotOptions { n: 3, seed: 1, budget, out: run_dir.clone() };
        let err = pilot(&o3, &lex, &racks, &prov).unwrap_err().to_string();
        assert!(err.contains(&*run_dir.to_string_lossy()), "{err}");
        // A run with a single shard leaves only shard-00000.parquet: refused too.
        let one = dir.path().join("one");
        run(&RunConfig { out: one.clone(), shards: 1, budget, prov: prov.clone() }, &lex, &racks).unwrap();
        let err = pilot(&PilotOptions { out: one, ..o3 }, &lex, &racks, &prov).unwrap_err().to_string();
        assert!(err.contains("not a pilot's"), "{err}");
    }
}
