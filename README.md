# Babble

Babble solves every Q-Less roll exactly. It covers all 15,800,439 distinct racks against NWL2023 and writes one row of features per rack to Parquet, for rating roll difficulty. The full spec is in [BABBLE.md](BABBLE.md).

## Setup

NWL2023 is licensed by NASPA and is not included. Put it at `data/words.db`, an SQLite file with a `words(word)` table. `data/` is git-ignored: never commit it.

```sh
cargo build --release
B=target/release/babble
$B words --out data/playable.txt
uv run --no-project --with wordfreq==3.1.1 python scripts/wordfreq_ranks.py data/playable.txt data/ranks.tsv
```

## Use

```sh
$B solve dfgllmoortuz --grids          # one rack: 1,982 solutions
$B run --dry-run --out out --node-budget 100000000 --time-budget-ms 60000   # ~5 min sample; prints time, disk and memory estimates; writes nothing
$B run --out out --node-budget 100000000 --time-budget-ms 60000            # full run; Ctrl-C any time, rerun the same command to resume
$B verify --out out                    # exits 1 on any failure
$B retry --out out --node-budget 1000000000                                # re-solve capped racks
$B pilot --sample 10000 --out pilot    # stratified sample, solved to completion; writes pilot/report.txt
```

The budgets shown are placeholders until the pilot sets them.

Output is `out/shard-00000.parquet` … `shard-00999.parquet`, ordered by rack id. Each row holds the solution count, the word-count range, rarity features (`best_rarity`, `rarity_hist`), and the best solution with its grid. Each file's metadata records the dictionary, ranks, dice and budgets it was made with, and resuming against a mismatch is refused.

## Layout

| Crate | What it does |
|---|---|
| `dice` | dice, the rack encoding (`RackId`), rack enumeration |
| `lexicon` | dictionary loading and hashing, candidate words, wordfreq ranks |
| `grid` | the board, maximal runs, validation, canonical keys |
| `solver` | the exhaustive search, a brute-force reference, rack features |
| `runner` | shards, resume, progress, verify/retry, dry run and pilot |
| `babble` | the CLI |

## Test

```sh
cargo test --release --workspace                    # includes a cross-check against the brute force
cargo test --release --workspace -- --ignored       # tests that need data/words.db and data/ranks.tsv
```
