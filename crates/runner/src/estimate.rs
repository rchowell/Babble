//! Runtime estimates: the stratified sample, the solver pool, the estimate and `babble run --dry-run`.
//! The pilot, which uses them, is in `pilot.rs`.
//!
//! **Strata.** Racks sorted by `(weight, id)` are cut into 10 equal-count deciles (the first
//! `len % 10` one rack larger). A rack's stratum is `(vowels − 2) × 10 + decile`; every rack has
//! 2 or 3 vowels, so there are 20. A sample takes the same number of racks from each stratum and
//! interleaves them, so every prefix is balanced and a time-boxed run can stop at any point.

use std::borrow::Cow;
use std::fmt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use anyhow::Result;
use dice::{RackEntry, RackId};
use lexicon::Lexicon;
use rand::SeedableRng;
use rand::seq::SliceRandom;
use rand_chacha::ChaCha8Rng;
use rayon::prelude::*;
use solver::{Budget, RackResult, solve_rack};

use crate::parquet_io::encode;
use crate::progress::{Progress, bytes, sep, span};
use crate::schema::{SummaryRow, to_batch};
use crate::shard::{RunConfig, ShardState, checked_states, shard_ranges};
use crate::sys::{free_space, peak_rss};

pub(crate) const STRATA: usize = 20;
/// The dry run's pool: far more racks than it can solve in its time box.
const DRY_RUN_POOL: usize = 1_000_000;
/// How often the dry run refreshes its running estimate.
const TICK: Duration = Duration::from_secs(10);
/// The share of the free space above which the projected output gets a warning.
const FULL: f64 = 0.8;

/// A sampled rack and the stratum it was drawn from.
#[derive(Clone, Debug, PartialEq)]
pub struct PilotRack {
    pub entry: RackEntry,
    pub stratum: u8,
    /// Racks in the stratum (among the racks sampled from).
    pub stratum_size: u64,
}

/// Each rack's stratum, in input order.
pub(crate) fn stratify(racks: &[RackEntry]) -> Vec<u8> {
    let n = u32::try_from(racks.len()).expect("fewer than 2^32 racks");
    let mut order: Vec<u32> = (0..n).collect();
    order.par_sort_unstable_by_key(|&i| (racks[i as usize].weight, racks[i as usize].id));
    let mut strata = vec![0u8; racks.len()];
    for (decile, range) in shard_ranges(racks.len(), 10).into_iter().enumerate() {
        for &i in &order[range] {
            // Every real rack has 2 or 3 vowels; the clamp keeps any other rack in a valid stratum.
            let v = dice::vowels(&racks[i as usize].id.counts()).clamp(2, 3) - 2;
            strata[i as usize] = v * 10 + decile as u8;
        }
    }
    strata
}

pub(crate) fn sizes_of(strata: &[u8]) -> [u64; STRATA] {
    let mut sizes = [0u64; STRATA];
    for &s in strata {
        sizes[s as usize] += 1;
    }
    sizes
}

/// The number of racks in each stratum.
pub fn strata_sizes(racks: &[RackEntry]) -> [u64; 20] {
    sizes_of(&stratify(racks))
}

/// ⌈n/20⌉ racks from each stratum, without replacement (all of a smaller stratum), in a seeded
/// random order, interleaved round-robin (stratum 0, 1, …, 19, 0, 1, …) and cut to `n`.
pub fn sample(racks: &[RackEntry], n: usize, seed: u64) -> Vec<PilotRack> {
    sample_from(racks, &stratify(racks), n, seed)
}

pub(crate) fn sample_from(racks: &[RackEntry], strata: &[u8], n: usize, seed: u64) -> Vec<PilotRack> {
    let mut members: [Vec<u32>; STRATA] = Default::default();
    for (i, &s) in strata.iter().enumerate() {
        members[s as usize].push(i as u32);
    }
    let per = n.div_ceil(STRATA);
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let picks: Vec<Vec<u32>> = members
        .iter_mut()
        .map(|m| {
            let k = per.min(m.len());
            m.partial_shuffle(&mut rng, k).0.to_vec()
        })
        .collect();
    let mut out = Vec::with_capacity(n.min(racks.len()));
    'rounds: for round in 0..per {
        for (s, p) in picks.iter().enumerate() {
            if let Some(&i) = p.get(round) {
                out.push(PilotRack { entry: racks[i as usize], stratum: s as u8, stratum_size: members[s].len() as u64 });
                if out.len() == n {
                    break 'rounds;
                }
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug)]
pub enum Limit {
    /// Solve the whole pool.
    All,
    /// Stop taking racks once this much time has passed.
    Time(Duration),
}

pub struct Sampled {
    pub rack: PilotRack,
    pub result: RackResult,
}

pub(crate) fn total_us(r: &RackResult) -> u64 {
    r.cand_us + r.search_us
}

/// Solve the pool on one worker per core, each taking the next rack in pool order. Under
/// `Limit::Time` workers stop taking racks when the time is up; racks already being solved
/// finish (each bounded by the budget). Returns the solved racks, in pool order (always a prefix
/// of the pool), and the wall time.
pub fn solve_pool(
    lex: &Lexicon,
    pool: &[PilotRack],
    limit: Limit,
    budget: &Budget,
    progress: &Progress,
) -> (Vec<Sampled>, Duration) {
    pool_with_ticks(lex, pool, limit, budget, progress, &|_, _| {})
}

/// Decrements the active-worker count and wakes the watcher when a worker leaves, even by panic.
struct Leave<'a> {
    active: &'a AtomicUsize,
    watcher: Thread,
}

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Release);
        self.watcher.unpark();
    }
}

/// `solve_pool`, calling `tick` every `TICK` with the racks solved so far (in finishing order)
/// and the time elapsed.
fn pool_with_ticks(
    lex: &Lexicon,
    pool: &[PilotRack],
    limit: Limit,
    budget: &Budget,
    progress: &Progress,
    tick: &(dyn Fn(&[Sampled], Duration) + Sync),
) -> (Vec<Sampled>, Duration) {
    let deadline = match limit {
        Limit::All => None,
        Limit::Time(d) => Some(d),
    };
    let workers = thread::available_parallelism().map_or(1, |n| n.get());
    let start = Instant::now();
    let next = AtomicUsize::new(0);
    let active = AtomicUsize::new(workers);
    // Pool indices and results, in finishing order.
    let solved: Mutex<(Vec<usize>, Vec<Sampled>)> = Mutex::new((Vec::new(), Vec::new()));
    thread::scope(|scope| {
        for _ in 0..workers {
            let leave = Leave { active: &active, watcher: thread::current() };
            let (next, solved) = (&next, &solved);
            scope.spawn(move || {
                let _leave = leave;
                loop {
                    if deadline.is_some_and(|d| start.elapsed() >= d) {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(rack) = pool.get(i) else { break };
                    let result = solve_rack(lex, &rack.entry.id.counts(), budget);
                    if result.capped {
                        progress.add_capped(1);
                    }
                    progress.inc(1);
                    let mut s = solved.lock().unwrap();
                    s.0.push(i);
                    s.1.push(Sampled { rack: rack.clone(), result });
                }
            });
        }
        // This thread watches: the time box, the projected total, and the ticks.
        let mut last_tick = Duration::ZERO;
        let mut time_up = deadline.is_none();
        while active.load(Ordering::Acquire) > 0 {
            let now = start.elapsed();
            let finished = solved.lock().unwrap().0.len();
            if let Some(d) = deadline.filter(|_| !time_up) {
                if now >= d {
                    time_up = true;
                    let taken = next.load(Ordering::Relaxed).min(pool.len());
                    progress.set_total(taken as u64);
                    if taken > finished {
                        progress.println(&time_up_line(d, taken - finished, budget));
                    }
                } else if finished > 0 {
                    let projected = (finished as f64 * d.as_secs_f64() / now.as_secs_f64()).ceil() as usize;
                    progress.set_total(projected.clamp(finished, pool.len()) as u64);
                }
            }
            if now - last_tick >= TICK {
                last_tick = now;
                tick(&solved.lock().unwrap().1, now);
            }
            let mut wait = Duration::from_secs(1);
            if let Some(d) = deadline.filter(|_| !time_up) {
                wait = wait.min(d.saturating_sub(now));
            }
            thread::park_timeout(wait);
        }
    });
    let wall = start.elapsed();
    let (idx, results) = solved.into_inner().unwrap();
    if deadline.is_some() {
        progress.set_total(results.len() as u64);
    }
    let mut pairs: Vec<(usize, Sampled)> = idx.into_iter().zip(results).collect();
    pairs.sort_unstable_by_key(|p| p.0);
    (pairs.into_iter().map(|p| p.1).collect(), wall)
}

fn time_up_line(d: Duration, in_flight: usize, budget: &Budget) -> String {
    let bound = budget
        .max_time
        .map_or_else(|| "no time budget, so this may take a while".to_string(), |t| format!("each stops within the {} s time budget", t.as_secs_f64()));
    let racks = if in_flight == 1 { "rack" } else { "racks" };
    format!("time box of {} is up: waiting for the {in_flight} {racks} still being solved ({bound})", span(d.as_secs_f64()))
}

/// A total-time estimate from a sample. All times are in seconds.
#[derive(Debug)]
pub struct Estimate {
    pub racks_remaining: u64,
    pub shards_complete: u32,
    pub shards: u32,
    pub solved: u64,
    pub capped: u64,
    pub cpu_secs: f64,
    pub cpu_secs_se: f64,
    /// Σ sampled rack time ÷ the sample's wall time.
    pub parallelism: f64,
    pub wall_secs: f64,
    pub wall_low: f64,
    pub wall_high: f64,
    /// (rack, µs, nodes).
    pub slowest: Option<(RackId, u64, u64)>,
    /// Wall time the sample took.
    pub sample_secs: f64,
    /// Projected Parquet bytes for the remaining racks (0 until `add_space`).
    pub output_bytes: f64,
    /// Parquet bytes ÷ raw bytes (`SummaryRow::raw_bytes`) of the sampled rows.
    pub compression: f64,
    /// Free bytes on the `--out` filesystem.
    pub free_bytes: Option<u64>,
    /// This process's peak resident memory.
    pub peak_rss: Option<u64>,
    /// The full run's rack list: every rack × `size_of::<RackEntry>()`.
    pub rack_list_bytes: u64,
}

impl Estimate {
    /// `41.2 CPU-hours → 6h 05m on this machine (95% range 5h 40m – 6h 31m)`.
    fn projection(&self) -> String {
        format!(
            "{:.1} CPU-hours \u{2192} {} on this machine (95% range {} \u{2013} {})",
            self.cpu_secs / 3600.0,
            span(self.wall_secs),
            span(self.wall_low),
            span(self.wall_high)
        )
    }
}

impl fmt::Display for Estimate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "dry run: {}, {} racks solved, {} capped", span(self.sample_secs), sep(self.solved), sep(self.capped))?;
        write!(f, "remaining: {} racks", sep(self.racks_remaining))?;
        if self.shards > 0 {
            write!(f, " ({} of {} shards complete)", sep(self.shards_complete.into()), sep(self.shards.into()))?;
        }
        writeln!(f)?;
        writeln!(f, "estimate: {}", self.projection())?;
        if self.output_bytes > 0.0 {
            write!(f, "output: ~{} on disk", bytes(self.output_bytes))?;
            let to_write = self.shards.saturating_sub(self.shards_complete);
            if to_write > 0 {
                write!(f, " ({} shards, ~{} each)", sep(to_write.into()), bytes(self.output_bytes / f64::from(to_write)))?;
            }
            if let Some(free) = self.free_bytes {
                write!(f, "; {} free on the --out filesystem", bytes(free as f64))?;
            }
            writeln!(f)?;
            if self.free_bytes.is_some_and(|free| self.output_bytes > FULL * free as f64) {
                writeln!(f, "warning: the output would take more than {:.0}% of the free space on the --out filesystem", FULL * 100.0)?;
            }
        }
        if let Some(rss) = self.peak_rss {
            writeln!(f, "peak memory: {}", bytes(rss as f64))?;
        }
        if self.rack_list_bytes > 0 {
            writeln!(f, "memory for the full run: ~{} (rack list) + peak per-rack search", bytes(self.rack_list_bytes as f64))?;
        }
        if let Some((id, us, nodes)) = self.slowest {
            writeln!(f, "slowest rack seen: {id} {:.1} s, {} nodes", us as f64 / 1e6, sep(nodes))?;
        }
        write!(f, "note: a short sample can miss rare, very slow racks; the pilot gives a fuller picture")
    }
}

/// Mean and sample variance; the variance is 0 for fewer than 2 values.
fn mean_var(xs: &[f64]) -> (f64, f64) {
    if xs.is_empty() {
        return (0.0, 0.0);
    }
    let n = xs.len() as f64;
    let mean = xs.iter().sum::<f64>() / n;
    let var = if xs.len() < 2 { 0.0 } else { xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0) };
    (mean, var)
}

/// The stratified estimate of the time to solve every rack in `strata`, from `samples` solved in
/// `wall`. A rack's time is `cand_us + search_us`.
///
/// - Stratum *s* (N*s* racks, *n*s* ≥ 2 samples): its mean and sample variance. A stratum with
///   N*s* > 0 and fewer than 2 samples uses the mean and variance of all samples, with *n*s*
///   counted as at least 1.
/// - CPU = Σ N*s*·mean*s*; SE = √(Σ N*s*²·var*s* / *n*s*).
/// - Parallelism = Σ sampled time ÷ wall; wall = CPU ÷ parallelism, with a 95% range of
///   (CPU ± 1.96·SE) ÷ parallelism, the low end floored at 0.
///
/// The shard fields are left 0 for the caller, and the space fields for `add_space`.
pub fn estimate(samples: &[Sampled], strata: &[u64; 20], wall: Duration) -> Estimate {
    let secs = |s: &Sampled| total_us(&s.result) as f64 / 1e6;
    let mut by_stratum: [Vec<f64>; STRATA] = Default::default();
    for s in samples {
        by_stratum[s.rack.stratum as usize].push(secs(s));
    }
    let all: Vec<f64> = samples.iter().map(secs).collect();
    let pooled = mean_var(&all);
    let (mut cpu, mut var) = (0.0, 0.0);
    for (&size, xs) in strata.iter().zip(&by_stratum) {
        if size == 0 {
            continue;
        }
        let (mean, v) = if xs.len() >= 2 { mean_var(xs) } else { pooled };
        let size = size as f64;
        cpu += size * mean;
        var += size * size * v / xs.len().max(1) as f64;
    }
    let se = var.sqrt();
    let wall = wall.as_secs_f64();
    let parallelism = if wall > 0.0 { all.iter().sum::<f64>() / wall } else { 0.0 };
    let here = |cpu: f64| if parallelism > 0.0 { cpu / parallelism } else { 0.0 };
    let slowest = samples
        .iter()
        .max_by_key(|s| (total_us(&s.result), std::cmp::Reverse(s.rack.entry.id)))
        .map(|s| (s.rack.entry.id, total_us(&s.result), s.result.search_nodes));
    Estimate {
        racks_remaining: strata.iter().sum(),
        shards_complete: 0,
        shards: 0,
        solved: samples.len() as u64,
        capped: samples.iter().filter(|s| s.result.capped).count() as u64,
        cpu_secs: cpu,
        cpu_secs_se: se,
        parallelism,
        wall_secs: here(cpu),
        wall_low: here((cpu - 1.96 * se).max(0.0)),
        wall_high: here(cpu + 1.96 * se),
        slowest,
        sample_secs: wall,
        output_bytes: 0.0,
        compression: 0.0,
        free_bytes: None,
        peak_rss: None,
        rack_list_bytes: 0,
    }
}

/// The smallest value whose cumulative weight is at least `q` × the total weight (NaN if empty).
/// `values` are (value, weight).
pub fn weighted_quantile(values: &[(f64, f64)], q: f64) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let target = q * v.iter().map(|p| p.1).sum::<f64>();
    let mut cum = 0.0;
    for &(x, w) in &v {
        cum += w;
        // Allow for rounding in the running sum, so q = 1 can't fall off the end.
        if cum >= target * (1.0 - 1e-12) {
            return x;
        }
    }
    v.last().map_or(f64::NAN, |p| p.0)
}

/// The projected output: `raw` is (stratum, raw bytes) for each sampled row, and `encoded` the
/// bytes those rows take as Parquet. Returns (projected bytes, compression) where compression =
/// `encoded` ÷ Σ raw, and projected bytes = Σ N*s* × mean raw bytes*s* × compression. A stratum
/// with racks but no samples uses the mean of all samples.
pub(crate) fn project_output(raw: &[(u8, f64)], encoded: f64, strata: &[u64; 20]) -> (f64, f64) {
    let raw_sum: f64 = raw.iter().map(|r| r.1).sum();
    if raw.is_empty() || raw_sum <= 0.0 {
        return (0.0, 0.0);
    }
    let compression = encoded / raw_sum;
    let mut by_stratum = [(0.0, 0u64); STRATA];
    for &(s, b) in raw {
        by_stratum[s as usize].0 += b;
        by_stratum[s as usize].1 += 1;
    }
    let mean_all = raw_sum / raw.len() as f64;
    let total: f64 = strata
        .iter()
        .zip(by_stratum)
        .map(|(&size, (sum, n))| size as f64 * if n > 0 { sum / n as f64 } else { mean_all })
        .sum();
    (total * compression, compression)
}

/// Fill in the space and memory fields of `e`: the output projected from the sampled rows (encoded
/// in memory as `write_atomic` would, with `meta`), the free space where `out` is, this process's
/// peak memory, and the rack list of a run over `all_racks` racks.
///
/// The fixed bytes every file spends on its footer (schema and metadata), measured by encoding no
/// rows, are left out of the ratio: in a small sample they would dominate it, and in the run they
/// come to a few KB per shard.
pub(crate) fn add_space(
    e: &mut Estimate,
    samples: &[Sampled],
    strata: &[u64; 20],
    meta: &[(String, String)],
    out: &Path,
    all_racks: usize,
) -> Result<()> {
    let mut sorted: Vec<&Sampled> = samples.iter().collect();
    sorted.sort_by_key(|s| s.rack.entry.id);
    let rows: Vec<SummaryRow> = sorted.iter().map(|s| SummaryRow::new(&s.rack.entry, &s.result)).collect();
    let raw: Vec<(u8, f64)> = sorted.iter().zip(&rows).map(|(s, r)| (s.rack.stratum, r.raw_bytes() as f64)).collect();
    let footer = encode(&to_batch(&[]), meta)?.len();
    let encoded = encode(&to_batch(&rows), meta)?.len().saturating_sub(footer) as f64;
    (e.output_bytes, e.compression) = project_output(&raw, encoded, strata);
    e.free_bytes = free_space(out);
    e.peak_rss = peak_rss();
    e.rack_list_bytes = (all_racks * size_of::<RackEntry>()) as u64;
    Ok(())
}

/// Estimate the time `run` would take with `cfg`: solve a stratified sample of the racks that are
/// still left (those in shards that aren't `Complete`) for `time`, then estimate. Refuses exactly
/// what `run` refuses, and writes nothing. Also projects the output size and reports memory.
pub fn dry_run(cfg: &RunConfig, lex: &Lexicon, racks: &[RackEntry], time: Duration, seed: u64) -> Result<Estimate> {
    let states = checked_states(cfg, racks)?;
    let is_done = |s: &ShardState| *s == ShardState::Complete;
    let complete = states.iter().filter(|s| is_done(s)).count() as u32;
    let remaining: Cow<[RackEntry]> = if complete == 0 {
        Cow::Borrowed(racks)
    } else {
        let ranges = shard_ranges(racks.len(), cfg.shards);
        Cow::Owned(ranges.into_iter().zip(&states).filter(|(_, s)| !is_done(s)).flat_map(|(r, _)| racks[r].to_vec()).collect())
    };
    let mut e = if remaining.is_empty() {
        eprintln!("dry run: nothing left to solve: all {} shards in {} are complete", sep(cfg.shards.into()), cfg.out.display());
        estimate(&[], &[0; STRATA], Duration::ZERO)
    } else {
        eprintln!(
            "dry run: solving a stratified sample of the {} remaining racks for {} (nothing is written)",
            sep(remaining.len() as u64),
            span(time.as_secs_f64())
        );
        let strata = stratify(&remaining);
        let sizes = sizes_of(&strata);
        let pool = sample_from(&remaining, &strata, DRY_RUN_POOL, seed);
        drop(strata);
        let progress = Progress::new("dry run", pool.len() as u64);
        let tick = |s: &[Sampled], elapsed: Duration| {
            if !s.is_empty() {
                progress.set_message(&format!("estimate so far: {}", estimate(s, &sizes, elapsed).projection()));
            }
        };
        let (samples, wall) = pool_with_ticks(lex, &pool, Limit::Time(time), &cfg.budget, &progress, &tick);
        progress.finish();
        let mut e = estimate(&samples, &sizes, wall);
        add_space(&mut e, &samples, &sizes, &cfg.prov.to_metadata(), &cfg.out, racks.len())?;
        e
    };
    e.shards_complete = complete;
    e.shards = cfg.shards;
    Ok(e)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::schema::Provenance;
    use crate::shard::{run, shard_path};
    use crate::test_fixture::fixture;

    #[test]
    fn weighted_quantiles() {
        let v = [(1.0, 1.0), (2.0, 1.0), (10.0, 2.0)];
        assert_eq!(
            (weighted_quantile(&v, 0.5), weighted_quantile(&v, 0.75), weighted_quantile(&v, 1.0)),
            (2.0, 10.0, 10.0)
        );
    }

    #[test]
    fn sample_is_stratified_and_deterministic() {
        let (racks, _) = dice::enumerate_racks();
        let s = sample(&racks, 10_000, 1);
        assert_eq!(s, sample(&racks, 10_000, 1));
        assert_eq!(s.len(), 10_000);
        assert_eq!(s[..20].iter().map(|p| p.stratum).collect::<Vec<_>>(), (0..20).collect::<Vec<u8>>());
        for k in 0..20u8 {
            assert_eq!(s.iter().filter(|p| p.stratum == k).count(), 500);
        }
        let sizes = strata_sizes(&racks);
        assert_eq!((sizes.iter().sum::<u64>(), sizes.iter().min()), (15_800_439, Some(&684_471)));
    }

    #[test]
    fn estimate_math() {
        let mut strata = [0u64; 20];
        strata[0] = 100;
        strata[1] = 300;
        let mk = |stratum: u8, us: u64| Sampled {
            rack: PilotRack { entry: RackEntry { id: RackId(0), weight: 1 }, stratum, stratum_size: strata[stratum as usize] },
            result: RackResult { search_us: us, ..Default::default() },
        };
        let e = estimate(&[mk(0, 10), mk(0, 30), mk(1, 100), mk(1, 100)], &strata, Duration::from_micros(60));
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(e.cpu_secs, 0.032) && close(e.cpu_secs_se, 0.001) && close(e.parallelism, 4.0), "{e:?}");
        assert!(close(e.wall_secs, 0.008) && close(e.wall_low, 0.00751) && close(e.wall_high, 0.00849), "{e:?}");
    }

    #[test]
    fn estimate_display_matches_the_brief() {
        let e = Estimate {
            racks_remaining: 15_800_439,
            shards_complete: 0,
            shards: 1000,
            solved: 48_213,
            capped: 0,
            cpu_secs: 41.2 * 3600.0,
            cpu_secs_se: 0.0,
            parallelism: 6.8,
            wall_secs: 6.0 * 3600.0 + 5.0 * 60.0,
            wall_low: 5.0 * 3600.0 + 40.0 * 60.0,
            wall_high: 6.0 * 3600.0 + 31.0 * 60.0,
            slowest: Some((RackId::parse("ABCDEFGHIJKL").unwrap(), 12_400_000, 3_100_000)),
            sample_secs: 300.0,
            output_bytes: 1.9e9,
            compression: 0.3,
            free_bytes: Some(2_200_000_000),
            peak_rss: Some(1_200_000_000),
            rack_list_bytes: 15_800_439 * 16,
        };
        // The brief's block, extended with the space and memory lines after `estimate:`.
        assert_eq!(
            e.to_string(),
            "dry run: 5m 00s, 48,213 racks solved, 0 capped\n\
             remaining: 15,800,439 racks (0 of 1,000 shards complete)\n\
             estimate: 41.2 CPU-hours \u{2192} 6h 05m on this machine (95% range 5h 40m \u{2013} 6h 31m)\n\
             output: ~1.9 GB on disk (1,000 shards, ~1.9 MB each); 2.2 GB free on the --out filesystem\n\
             warning: the output would take more than 80% of the free space on the --out filesystem\n\
             peak memory: 1.2 GB\n\
             memory for the full run: ~252.8 MB (rack list) + peak per-rack search\n\
             slowest rack seen: ABCDEFGHIJKL 12.4 s, 3,100,000 nodes\n\
             note: a short sample can miss rare, very slow racks; the pilot gives a fuller picture"
        );
        let roomy = Estimate { free_bytes: Some(100_000_000_000), shards_complete: 400, ..e };
        let text = roomy.to_string();
        assert!(text.contains("output: ~1.9 GB on disk (600 shards, ~3.2 MB each); 100.0 GB free") && !text.contains("warning"), "{text}");
    }

    #[test]
    fn output_projection_math() {
        let mut strata = [0u64; 20];
        strata[0] = 100;
        strata[1] = 300;
        strata[2] = 10; // no samples: uses the mean of all samples, 350 / 3
        let raw = [(0, 100.0), (0, 200.0), (1, 50.0)];
        let (out, compression) = project_output(&raw, 87.5, &strata);
        // compression 87.5 / 350; raw total 100 × 150 + 300 × 50 + 10 × 350/3.
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(compression, 0.25) && close(out, (15_000.0 + 15_000.0 + 3_500.0 / 3.0) * 0.25), "{out} {compression}");
        assert_eq!(project_output(&[], 10.0, &strata), (0.0, 0.0));
    }

    #[test]
    fn time_boxed_pool_solves_a_prefix() {
        let (lex, racks) = fixture();
        let pool = sample(&racks, 3, 1);
        let quiet = || Progress::lines("t", 3, Duration::from_secs(3600), Box::new(std::io::sink()));
        let (none, _) = solve_pool(&lex, &pool, Limit::Time(Duration::ZERO), &Budget::UNLIMITED, &quiet());
        assert!(none.is_empty());
        let (all, wall) = solve_pool(&lex, &pool, Limit::All, &Budget::UNLIMITED, &quiet());
        assert_eq!(all.iter().map(|s| s.rack.clone()).collect::<Vec<_>>(), pool);
        assert!(all.iter().any(|s| s.result.n_solutions == 2) && wall > Duration::ZERO);
    }

    fn config(out: &Path, lex: &Lexicon) -> RunConfig {
        let budget = Budget::UNLIMITED;
        RunConfig { out: out.to_path_buf(), shards: 2, budget, prov: Provenance::new(lex, None, &budget, "test") }
    }

    #[test]
    fn dry_run_writes_nothing_and_counts_only_remaining() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), &lex);
        let e = dry_run(&cfg, &lex, &racks, Duration::from_millis(300), 1).unwrap();
        assert_eq!((e.racks_remaining, e.solved, e.shards_complete, e.shards), (3, 3, 0, 2));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "the dry run wrote into the out dir");
        assert!(e.output_bytes > 0.0 && e.free_bytes.is_some() && e.rack_list_bytes == 3 * 16, "{e:?}");
        let text = e.to_string();
        assert!(text.contains("\noutput: ~") && text.contains(" free on the --out filesystem") && text.contains("\npeak memory: "), "{text}");
        let missing = config(&dir.path().join("not-there"), &lex);
        dry_run(&missing, &lex, &racks, Duration::from_millis(300), 1).unwrap();
        assert!(!missing.out.exists());

        run(&cfg, &lex, &racks).unwrap();
        let e = dry_run(&cfg, &lex, &racks, Duration::from_millis(300), 1).unwrap();
        assert_eq!((e.racks_remaining, e.shards_complete, e.solved), (0, 2, 0));
        // Shards are racks 0..2 and 2..3: with shard 1 gone, only its one rack is left.
        std::fs::remove_file(shard_path(dir.path(), 1)).unwrap();
        let e = dry_run(&cfg, &lex, &racks, Duration::from_millis(300), 1).unwrap();
        assert_eq!((e.racks_remaining, e.shards_complete, e.solved), (1, 1, 1));
    }

    #[test]
    fn dry_run_refuses_what_run_refuses() {
        let (lex, racks) = fixture();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path(), &lex);
        run(&cfg, &lex, &racks).unwrap();
        cfg.prov.dict_hash = "other".into();
        let err = dry_run(&cfg, &lex, &racks, Duration::from_millis(300), 1).unwrap_err();
        assert!(format!("{err:#}").contains("dict_hash"), "{err:#}");
        let mut cfg = config(dir.path(), &lex);
        cfg.shards = 1;
        let err = dry_run(&cfg, &lex, &racks, Duration::from_millis(300), 1).unwrap_err().to_string();
        assert!(err.contains("--shards"), "{err}");
        let mut cfg = config(dir.path(), &lex);
        cfg.budget.max_nodes = 5;
        assert!(dry_run(&cfg, &lex, &racks, Duration::from_millis(300), 1).is_err());
    }
}
