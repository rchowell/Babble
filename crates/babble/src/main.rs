use std::path::PathBuf;
use std::sync::Arc;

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
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Racks { out } => racks(&out),
        Cmd::Words { dict, out } => words(&dict, &out),
        Cmd::Solve { rack, dict, ranks, node_budget, grids } => solve(&rack, &dict, &ranks, node_budget, grids),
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
