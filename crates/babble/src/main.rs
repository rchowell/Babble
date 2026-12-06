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
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Racks { out } => racks(&out),
        Cmd::Words { dict, out } => words(&dict, &out),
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
