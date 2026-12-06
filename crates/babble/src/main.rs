use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use arrow::array::{StringArray, UInt8Array, UInt32Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "babble", version = env!("BABBLE_GIT_SHA"))]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Enumerate every distinct rack and write it to Parquet.
    Racks {
        /// Output Parquet path.
        #[arg(long)]
        out: PathBuf,
    },
    /// Write the playable words (length 3-12, within dice maxima), one per line.
    Words {
        /// Dictionary (.db SQLite or text file).
        #[arg(long, default_value = "data/words.db")]
        dict: PathBuf,
        /// Output text path.
        #[arg(long)]
        out: PathBuf,
    },
    /// Solve one rack and list its solutions.
    Solve {
        /// The rack, 1-12 letters (no Q), any case.
        rack: String,
        /// Dictionary (.db SQLite or text file).
        #[arg(long, default_value = "data/words.db")]
        dict: PathBuf,
        /// Word-frequency ranks (TSV). Missing file: warn and solve unranked.
        #[arg(long, default_value = "data/ranks.tsv")]
        ranks: PathBuf,
        /// Stop after this many search nodes (default: unlimited).
        #[arg(long)]
        node_budget: Option<u64>,
        /// Print each solution's grid under its words.
        #[arg(long)]
        grids: bool,
    },
    /// Solve every rack into sharded Parquet files. Rerun the same command to resume.
    /// With --dry-run, only estimate how long that would take.
    Run {
        /// Output folder for shard-NNNNN.parquet files.
        #[arg(long)]
        out: PathBuf,
        /// Number of shards (files).
        #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u32).range(1..))]
        shards: u32,
        /// Per-rack search-node budget.
        #[arg(long)]
        node_budget: u64,
        /// Per-rack time budget in ms (0 = none).
        #[arg(long)]
        time_budget_ms: u64,
        /// Dictionary (.db SQLite or text file).
        #[arg(long, default_value = "data/words.db")]
        dict: PathBuf,
        /// Word-frequency ranks (TSV). Required.
        #[arg(long, default_value = "data/ranks.tsv")]
        ranks: PathBuf,
        /// Don't run: solve a stratified sample of the racks still left for --minutes, print an
        /// estimate of the total time with a 95% range, and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// How long the dry run samples, in minutes.
        #[arg(long, default_value_t = 5, requires = "dry_run", value_parser = clap::value_parser!(u64).range(1..))]
        minutes: u64,
        /// Seed for the dry run's sample.
        #[arg(long, default_value_t = 1, requires = "dry_run")]
        seed: u64,
    },
    /// Solve a stratified sample of racks to completion, and report timings and an estimate.
    /// Writes shard-00000.parquet, strata.parquet and report.txt to --out.
    Pilot {
        /// Racks to sample, spread evenly over 20 strata (vowel count x weight decile).
        #[arg(long, default_value_t = 10_000, value_parser = clap::value_parser!(u64).range(1..))]
        sample: u64,
        /// Seed for the sample.
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Output folder.
        #[arg(long, default_value = "pilot")]
        out: PathBuf,
        /// Per-rack search-node budget.
        #[arg(long, default_value_t = 100_000_000)]
        node_budget: u64,
        /// Per-rack time budget in ms (0 = none).
        #[arg(long, default_value_t = 60_000)]
        time_budget_ms: u64,
        /// Dictionary (.db SQLite or text file).
        #[arg(long, default_value = "data/words.db")]
        dict: PathBuf,
        /// Word-frequency ranks (TSV). Required.
        #[arg(long, default_value = "data/ranks.tsv")]
        ranks: PathBuf,
    },
    /// Check a finished (or partial) run's shard files. Exits 1 on any failure.
    Verify {
        /// Folder of shard-NNNNN.parquet files.
        #[arg(long)]
        out: PathBuf,
        /// Skip the checks that need a complete run (every rack present, nothing capped).
        #[arg(long)]
        partial: bool,
        /// Rows whose best grid is re-validated.
        #[arg(long, default_value_t = 1000)]
        sample: usize,
        /// Seed for choosing sample rows.
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Uncapped rows to re-solve and compare.
        #[arg(long, default_value_t = 20)]
        resolve: usize,
        /// Dictionary (.db SQLite or text file).
        #[arg(long, default_value = "data/words.db")]
        dict: PathBuf,
        /// Word-frequency ranks (TSV). Required.
        #[arg(long, default_value = "data/ranks.tsv")]
        ranks: PathBuf,
    },
    /// Re-solve capped racks with a bigger budget and rewrite their shards.
    Retry {
        /// Folder of shard-NNNNN.parquet files.
        #[arg(long)]
        out: PathBuf,
        /// Per-rack search-node budget.
        #[arg(long)]
        node_budget: u64,
        /// Per-rack time budget in ms (0 = none).
        #[arg(long, default_value_t = 0)]
        time_budget_ms: u64,
        /// Dictionary (.db SQLite or text file).
        #[arg(long, default_value = "data/words.db")]
        dict: PathBuf,
        /// Word-frequency ranks (TSV). Required.
        #[arg(long, default_value = "data/ranks.tsv")]
        ranks: PathBuf,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Racks { out } => racks(&out),
        Cmd::Words { dict, out } => words(&dict, &out),
        Cmd::Solve { rack, dict, ranks, node_budget, grids } => solve(&rack, &dict, &ranks, node_budget, grids),
        Cmd::Run { out, shards, node_budget, time_budget_ms, dict, ranks, dry_run, minutes, seed } => {
            let dry_run = dry_run.then(|| (Duration::from_secs(minutes.saturating_mul(60)), seed));
            run(out, shards, budget(node_budget, time_budget_ms), &dict, &ranks, dry_run)
        }
        Cmd::Pilot { sample, seed, out, node_budget, time_budget_ms, dict, ranks } => {
            let budget = budget(node_budget, time_budget_ms);
            pilot(runner::PilotOptions { n: sample as usize, seed, budget, out }, &dict, &ranks)
        }
        Cmd::Verify { out, partial, sample, seed, resolve, dict, ranks } => {
            verify(runner::VerifyOptions { out, partial, sample, seed, resolve }, &dict, &ranks)
        }
        Cmd::Retry { out, node_budget, time_budget_ms, dict, ranks } => retry(&out, budget(node_budget, time_budget_ms), &dict, &ranks),
    }
}

fn racks(out: &std::path::Path) -> Result<()> {
    let (entries, _) = dice::enumerate_racks();
    let ids: UInt64Array = entries.iter().map(|e| e.id.0).collect();
    let names: StringArray = entries.iter().map(|e| Some(e.id.to_string())).collect();
    let weights: UInt32Array = entries.iter().map(|e| e.weight).collect();
    let vowels: UInt8Array = entries.iter().map(|e| dice::vowels(&e.id.counts())).collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new("rack_id", DataType::UInt64, false),
        Field::new("rack", DataType::Utf8, false),
        Field::new("weight", DataType::UInt32, false),
        Field::new("vowels", DataType::UInt8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![Arc::new(ids), Arc::new(names), Arc::new(weights), Arc::new(vowels)],
    )?;
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    runner::parquet_io::write_atomic(
        out,
        &batch,
        &[("babble.dice_hash".to_string(), dice::dice_hash())],
    )?;
    println!("wrote {} racks to {}", entries.len(), out.display());
    Ok(())
}

fn words(dict: &std::path::Path, out: &std::path::Path) -> Result<()> {
    let lex = lexicon::Lexicon::load(dict)?;
    let mut text = String::new();
    for w in &lex.words {
        text.push_str(&w.text);
        text.push('\n');
    }
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(out, text).with_context(|| format!("writing {}", out.display()))?;
    println!("wrote {} playable words to {} (dict hash {})", lex.words.len(), out.display(), lex.dict_hash);
    Ok(())
}

fn solve(
    rack: &str,
    dict: &std::path::Path,
    ranks: &std::path::Path,
    node_budget: Option<u64>,
    grids: bool,
) -> Result<()> {
    let n = rack.chars().count();
    if n == 0 || n > 12 {
        eprintln!("error: a rack has 1\u{2013}12 tiles, got {n}");
        std::process::exit(2);
    }
    let counts = match dice::counts_from_str(rack) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let mut lex = lexicon::Lexicon::load(dict)?;
    if ranks.exists() {
        let r = lexicon::read_ranks(ranks)?;
        lex.attach_ranks(&r).with_context(|| format!("ranks file {} does not match the dictionary", ranks.display()))?;
    } else {
        eprintln!("warning: {} not found; solving without ranks", ranks.display());
    }
    let mut budget = solver::Budget::UNLIMITED;
    if let Some(n) = node_budget {
        budget.max_nodes = n;
    }
    let listing = solver::list_solutions(&lex, &counts, &budget);
    for (key, grid) in &listing.solutions {
        println!("{}", solver::key_text(&lex, key));
        if grids {
            println!("{grid}");
        }
    }
    let res = solver::solve_rack(&lex, &counts, &budget);
    println!("n_solutions: {}", res.n_solutions);
    println!("capped: {}", res.capped);
    if res.best_rarity == lexicon::UNRANKED {
        println!("best_rarity: unranked");
    } else {
        println!("best_rarity: {}", res.best_rarity);
    }
    println!("best_solution: {}", res.best_solution.as_deref().unwrap_or("-"));
    println!("search_nodes: {}", res.search_nodes);
    println!("time: {:.3?}", std::time::Duration::from_micros(res.cand_us + res.search_us));
    Ok(())
}

/// `--node-budget` and `--time-budget-ms` (0 = no time budget).
fn budget(node_budget: u64, time_budget_ms: u64) -> solver::Budget {
    solver::Budget { max_nodes: node_budget, max_time: (time_budget_ms > 0).then(|| Duration::from_millis(time_budget_ms)) }
}

/// The dictionary with the run's ranks attached, plus the ranks (for their hash).
fn load_with_ranks(dict: &std::path::Path, ranks: &std::path::Path) -> Result<(lexicon::Lexicon, lexicon::Ranks)> {
    if !ranks.exists() {
        anyhow::bail!("{} not found: generate data/ranks.tsv first (Task 4)", ranks.display());
    }
    let mut lex = lexicon::Lexicon::load(dict)?;
    let r = lexicon::read_ranks(ranks)?;
    lex.attach_ranks(&r).with_context(|| format!("ranks file {} does not match the dictionary", ranks.display()))?;
    Ok((lex, r))
}

fn verify(opts: runner::VerifyOptions, dict: &std::path::Path, ranks: &std::path::Path) -> Result<()> {
    let (lex, r) = load_with_ranks(dict, ranks)?;
    let report = runner::verify(&opts, &lex, Some(&r))?;
    let versions: Vec<&str> = report.solver_versions.iter().map(String::as_str).collect();
    println!(
        "{} files, {} rows, {} re-solved, solver versions: {}",
        report.files,
        report.rows,
        report.resolved,
        versions.join(", ")
    );
    if report.failures.is_empty() {
        println!("verify: OK");
        return Ok(());
    }
    for f in &report.failures {
        eprintln!("FAIL {f}");
    }
    if report.omitted_failures > 0 {
        eprintln!("... and {} more failures", report.omitted_failures);
    }
    eprintln!("verify: {} failures", report.failures.len() as u64 + report.omitted_failures);
    std::process::exit(1);
}

fn retry(out: &std::path::Path, budget: solver::Budget, dict: &std::path::Path, ranks: &std::path::Path) -> Result<()> {
    let (lex, r) = load_with_ranks(dict, ranks)?;
    let s = runner::retry(out, &lex, Some(&r), &budget)?;
    println!("retried {} capped racks, {} still capped", s.retried, s.still_capped);
    Ok(())
}

/// `babble run`, or with `dry_run` = (time box, seed) only its estimate.
fn run(
    out: PathBuf,
    shards: u32,
    budget: solver::Budget,
    dict: &std::path::Path,
    ranks: &std::path::Path,
    dry_run: Option<(Duration, u64)>,
) -> Result<()> {
    let (lex, r) = load_with_ranks(dict, ranks)?;
    let prov = runner::Provenance::new(&lex, Some(&r), &budget, env!("BABBLE_GIT_SHA"));
    let (racks, _) = dice::enumerate_racks();
    let cfg = runner::RunConfig { out, shards, budget, prov };
    if let Some((time, seed)) = dry_run {
        let e = runner::dry_run(&cfg, &lex, &racks, time, seed)?;
        if e.racks_remaining > 0 {
            println!("{e}");
        }
        return Ok(());
    }
    let s = runner::run(&cfg, &lex, &racks)?;
    println!(
        "done: {} shards solved, {} already complete, {} capped racks in this session",
        s.solved_shards, s.skipped_shards, s.capped
    );
    Ok(())
}

fn pilot(o: runner::PilotOptions, dict: &std::path::Path, ranks: &std::path::Path) -> Result<()> {
    let (lex, r) = load_with_ranks(dict, ranks)?;
    let prov = runner::Provenance::new(&lex, Some(&r), &o.budget, env!("BABBLE_GIT_SHA"));
    let (racks, _) = dice::enumerate_racks();
    let report = runner::pilot(&o, &lex, &racks, &prov)?;
    print!("{report}");
    eprintln!("wrote shard-00000.parquet, strata.parquet and report.txt to {}", o.out.display());
    Ok(())
}
