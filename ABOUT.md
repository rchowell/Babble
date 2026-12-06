# Handoff: Exhaustive Q-Less Solver (Rust)

**Audience:** planning agent. Turn this into an implementation plan and milestone breakdown for a Rust application. Don't write the full solver in the planning pass. Benchmark-driven decisions are flagged as **[DECIDE]**.

---

## 1. Goal

Solve **every distinct Q-Less roll** (15,800,439 racks) against **NWL2023**. For each rack, record its exact number of unique solutions, plus the features needed for a deterministic difficulty rating (green / blue / black / double black, plus possibly a fifth tier). The output is a dataset for the owner's own analysis and for calibrating the ratings.

Non-goals for v1: UI, live play, hints, and non-English dictionaries.

---

## 2. Game rules (the solver's validity contract)

A **solution** for a rack is a placement of all 12 letter tiles on an unbounded square grid such that:

1. Every tile is used exactly once, and each cell holds at most one tile.
2. The occupied cells form one **4-connected** component (up/down/left/right).
3. Every **maximal horizontal or vertical run of ≥2 occupied cells** spells a word in the dictionary, read left→right or top→bottom.
4. Every word is **≥3 letters**. A run of exactly 2 cells is therefore always invalid.
5. Proper nouns aren't allowed. NWL2023 has none, so this is handled by the dictionary.
6. There is no Q. No die has a Q face.

Note: rule 3 means accidental adjacency counts. Two parallel words touching side by side create perpendicular runs that must also be valid words.

### 2.1 Definition of a unique solution (fixed by the owner)

> **Two solutions are the same if and only if they use the same words.**

- **Solution key = sorted multiset of words** (all maximal runs from rule 3). Use a multiset because a word may appear twice, e.g. two `TOT`s.
- Grid position, translation, rotation, transposition and layout do **not** distinguish solutions.
- Keys are always scoped to a rack, since the solver works on one rack at a time. Different layouts of the same word multiset that consume different racks (different crossing letters) are separate entries because they belong to different racks.

---

## 3. The dice

12 six-sided dice. These faces are taken from community sources (a blog post citing a Reddit comment, which the blogger checked against a physical set). **The owner confirmed them against a physical set on 2026-12-05.**

| Die | Faces  |
|----:|--------|
| 1   | M M L L B Y |
| 2   | V F G K P P |
| 3   | H H N N R R |
| 4   | D F R L L W |
| 5   | R R D L G G |
| 6   | X K B S Z N |
| 7   | W H H T T P |
| 8   | C C B T J D |
| 9   | C C M T T S |
| 10  | O I I N N Y |
| 11  | A E I O U U |
| 12  | A A E E O O |

Sources: https://webhome-uhm.pages.dev/blog/q-less-for-all, which cites https://www.reddit.com/r/qlessgame/comments/rj8fyk/comment/hvuysr3/

### 3.1 Derived facts (computed and checked)

| Fact | Value |
|---|---|
| Ordered outcomes | 6¹² = 2,176,782,336 |
| Distinct face combinations (distinct faces per die multiplied) | 34,560,000 |
| **Distinct racks (letter multisets)** | **15,800,439** |
| Sum of rack weights | exactly 6¹² ✔ |
| Max rack weight (ordered outcomes) | 7,360 → p ≈ 3.38e-6 |
| Min rack weight | 4 → p ≈ 1.84e-9 |
| Racks with 2 of AEIOU | 8,208,204 |
| Racks with 3 of AEIOU | 7,592,235 |
| Example: `DFGLLMOORTUZ` weight | 160 |

Letters available: 25 (no Q). **Maximum count of each letter in a single rack** equals the number of dice that carry it:

```
A2 B3 C2 D3 E2 F2 G2 H2 I2 J1 K2 L3 M2 N3 O3 P2 R3 S2 T3 U1 V1 W2 X1 Y2 Z1
```

**Rack enumeration method:** fold die by die. Keep a `HashMap<SortedRack, u64 weight>`. For each die, extend each partial rack by each distinct face, multiplying by that face's multiplicity. This takes about 40 s in Python, so in Rust it is negligible. Intermediate state sizes after each die: 4, 20, 60, 300, 984, 5,821, 22,001, 103,867, 361,535, 1,407,087, 6,673,900, 15,800,439. Use these as a regression test.

### 3.2 Rack encoding

- Alphabet index 0–24 (A–Z without Q). A rack is a sorted 12-letter array.
- Pack it as 12 × 5 bits = 60 bits in a `u64`. This is the canonical **RackId**: sortable, hashable and compact.
- Weight fits in `u32` (max 7,360).
- Also keep a `[u8; 25]` count vector per rack for fast "sub-multiset of" checks.

---

## 4. Dictionary: NWL2023

- The owner supplies the file. It is **licensed and members-only** (NASPA), so don't fetch, commit or redistribute it. Read it from a path passed on the CLI or in config.
- **Local copy: `data/words.db`** (default path). The owner's Lexicon app supplied it on 2026-12-05. It is SQLite with one table, `words(word TEXT PRIMARY KEY, definition TEXT)`, holding all 196,601 NWL2023 words (2–15 letters). The solver reads only `word`. Lexicon's source TSV no longer exists, so this file is the only local copy. Keep `data/` out of git.
- Preprocess:
  - Uppercase, trim, drop length < 3 and length > 12.
  - Drop any word containing Q.
  - Drop any word whose letter counts exceed the per-letter dice maxima (§3.1). It can never be played.
  - Measured on `data/words.db`: 196,601 → 177,230 (length 3–12) → 174,738 (no Q) → **150,775 playable words**.
  - **No offensive-word handling (owner, 2026-12-05).** Solve against full NWL2023 with no blocklist, flag or second run. NWL2023 includes offensive words and trademarks that OSPD leaves out, and they count as valid.
- Record the dictionary's SHA-256 in every output file for reproducibility. Hash the normalized word list (uppercase, sorted, one word per line, before filtering), not the file's bytes, so rebuilding `words.db` or editing definitions doesn't change it. *(Claude's call.)*
- **Frequency list: wordfreq (owner, 2026-12-05),** used **only for rating features, never for validity**. wordfreq is no longer updated, so a pinned version stays reproducible. Export it once to a TSV under `data/` (`word<TAB>rank`), and record the wordfreq version and the TSV's hash. Rank = position among the 150,775 playable words, sorted by English frequency (`wordlist='large'`), most frequent first. Tied words share a rank, and words wordfreq doesn't know are **unranked**. *(Ranking within NWL rather than all of English is Claude's call.)*

Sanity reference from development (with ENABLE, not NWL): rack `DFGLLMOORTUZ` (the dice-specific roll M G O L L T R U F Z D O) had only a few solutions, all using `LUTZ` plus `ROOMFUL` or `ODORFUL` (e.g. ROOMFUL across; GOD/DOG down through an O; LUTZ down through the U). **Verified under NWL2023 on 2026-12-05** with an independent brute force (every 12-cell polyomino, filled crossword-style): 203 candidate words and **1,982 unique solutions**, including `DOG LUTZ ROOMFUL` and `GOD LUTZ ROOMFUL`. NWL2023 is far richer than ENABLE here.

---

## 5. Required outputs

### 5.1 Per-rack summary (one row per rack, 15.8M rows)

| Column | Type | Notes |
|---|---|---|
| rack_id | u64 | packed sorted rack |
| rack | string | e.g. `DFGLLMOORTUZ` (optional, derivable) |
| weight | u32 | ordered outcomes out of 6¹² |
| vowels | u8 | count of AEIOU |
| solvable | bool | |
| n_solutions | u64 | exact count of unique word-multisets (§2.1) |
| n_solutions_capped | bool | true if a safety cap was hit (§7.4) |
| min_words / max_words | u8 | across solutions |
| longest_word_min | u8 | smallest "longest word" across solutions; lower means an easier entry point |
| best_rarity | f32 / rank | **max over solutions of (min word-frequency rank in that solution)**: how common the friendliest solution's rarest word is |
| best_solution | string | the solution achieving best_rarity, for spot-checks |
| best_grid | string | one layout of best_solution (rows of letters and `.`), so the verifier can re-check it without searching *(Claude's call)* |
| rarity_hist | list<u64> | solution counts bucketed by each solution's rarest-word rank (§5.3); bucket edges in file metadata |
| search_nodes | u64 | solver effort metric (useful as a difficulty signal) |
| dict_hash, freq_hash, solver_version | | provenance; can be file-level metadata instead |

Format: **Parquet** (the owner works in query engines). Partition by first letter of the rack or by shard id. Readable from DuckDB.

### 5.2 Per-solution detail: none (owner, 2026-12-05)

The run writes only the per-rack summary. Solutions are held in memory for deduplication and feature extraction, then dropped. The rarity histogram (§5.3) provides the per-tier counts that would otherwise need per-solution rows. To see a rack's solutions, re-solve it with `babble solve`.

### 5.3 Rating

Out of scope for the solver binary. Ratings are computed afterwards (e.g. in DuckDB) from the summary table, so thresholds can change without re-solving. Signals discussed so far, roughly in order of importance:

1. Vocabulary floor: `best_rarity` at the common-word levels (top 10k / 30k / 100k / full NWL).
2. Solution count, also counted within each vocabulary level. **Fine histogram, not fixed tiers (owner, 2026-12-05).** For each solution, take the rank of its rarest word and add 1 to that rank's bucket in `rarity_hist`. A tier count ("solutions using only top-10k words") is a cumulative sum in DuckDB, so tier edges can change without re-solving. Bucket upper edges *(Claude's call)*: 1k, 2k, 3k, 5k, 10k, 20k, 30k, 50k, 100k, 150,775 (all ranked), plus a last bucket for solutions that use an unranked word. That's 11 buckets.
3. Longest required word.
4. Rack shape: vowel count and hard letters (J, K, V, X, Z).
5. Search effort / dead-end ratio.

Rule style: ordered and explainable rules, not a weighted sum, then calibrated with percentiles over the weighted rack distribution and later with human solve-time data.

**Unsolvable racks (owner, 2026-12-05):** they get a separate `unsolvable` label, not a fifth difficulty tier. Having no solution is a fact, not a degree of difficulty. The four tiers apply only to solvable racks. No beginner tier for now; revisit during calibration.

---

## 6. Recommended architecture

```
babble/            # this repo; the program is `babble`
  crates/
    dice/        # dice table, rack enumeration, RackId packing, weights
    lexicon/     # NWL load/filter, per-rack candidate word lists, frequency ranks
    grid/        # sparse grid, run extraction, validity checks
    solver/      # per-rack exhaustive search, solution-key dedup, feature extraction
    runner/      # sharding, rayon parallelism, checkpoint/resume, Parquet writer
    babble/      # the `babble` binary, one subcommand each:
                 #   racks   emit racks.parquet (rack_id, weight, vowels)
                 #   solve   solve a single rack (debug, prints grids)
                 #   run     solve all racks (resumable; --dry-run estimates total time)
                 #   verify  independent checker: re-validates sampled solutions from output
```

Suggested crates: `rayon`, `arrow`/`parquet` (or `polars`), `ahash`/`rustc-hash`, `clap`, `serde`, `indicatif`, `sha2`, `rusqlite` (to read `data/words.db`), plus `criterion` for benchmarks.

---

## 7. Solver algorithm

### 7.1 Strategy options

**A. Per-rack exhaustive DFS (recommended for v1).**
The work splits cleanly by rack, so it's easy to parallelize, checkpoint and debug. Prune with the rack's own letters.

**B. Global generate-and-bucket.**
Enumerate filled grids once across all letter combinations, compute each grid's rack, and bucket. Unsolvable racks then cost nothing. However, the total output is still Σ solutions over all racks, and pruning without a fixed rack is weaker. **[DECIDE]** Only pursue this if the A pilot shows that unsolvable or near-unsolvable racks dominate runtime.

The rest of this section describes A.

### 7.2 Per-rack preprocessing

1. `cand = { w ∈ NWL' : counts(w) ⊆ counts(rack) }`. Get these fast from an index:
   - Precompute each word's `[u8;25]` count vector and a 25-bit letter-presence mask.
   - Filter by mask ⊆ rack mask, then by count compare. With ~15.8M racks, consider grouping racks by mask or a trie over sorted letters. **[DECIDE]** after benchmarking. Simple mask filtering over the 150,775 playable words per rack may already be fast enough in Rust with SIMD-friendly layout.
2. Index the candidates by `(letter, position)` → list of (word, offset) for crossing placement.
3. Quick infeasibility checks (exit early as unsolvable):
   - Some rack letter appears in no candidate word.
   - **[DECIDE]** a stronger necessary condition, e.g. there is no set of candidate words whose combined letters cover the rack. Must be cheap.

### 7.3 Search

State: sparse grid (small fixed array or a hash map keyed by `(i8,i8)`), remaining letter counts, list of placed words.

- **Seed:** place one candidate word horizontally at the origin. Transposes give the same word multiset, so a horizontal seed is enough. **Exploit the solution definition:** order seeds deterministically, and don't let later branches re-create a solution already counted. Simplest correct approach: dedupe solution keys in a per-rack `HashSet`. Grid-state memoization (canonical, translation-normalized grid hash) prevents re-exploring the same partial grid reached in a different order.
- **Expand:** pick an occupied cell and a direction perpendicular to (or extending) existing runs. Try each candidate word containing that cell's letter at some offset, such that:
  - cells before the word's start and after its end are empty,
  - overlapping cells match,
  - new cells use only remaining letters,
  - at least one new cell is placed.
- **Incremental validity:** after placing, re-check only the runs through the new cells. The placed word is the **entire new maximal run** (cells before and after it are empty), so a placement may extend an existing run, e.g. placing `FOOTS` over an existing `FOOT`. Every perpendicular run through a new cell, including a 2-cell run, must be a contiguous piece of some candidate word for this rack. It doesn't have to be a word yet.
- **Partial runs (decided 2026-12-05, found while planning).** The simpler rule, "every run is a complete word at every step", **misses solutions**. Under NWL2023, rack `DFGLLMOORTUZ` has this solution (rows DOL/FOR/MUG, columns FUTZ/DOG/LOR):
  ```
  ...L.
  ..DOL
  .FOR.
  MUG..
  .T...
  .Z...
  ```
  Taking any one word back off leaves a 2-cell run (`OR`, `UG`, `FU`, …) or splits the grid, so it can't be built one word at a time if every intermediate run must be a word. The relaxed rule above reaches every solution: add the solution's words in breadth-first order of its word-crossing graph. Each word then crosses an earlier one, and every intermediate run is a piece of a final word. Whether a stronger prune than "piece of a candidate word" pays off is a pilot question.
- **Leaf:** remaining letters empty, and every run of ≥2 cells is a word (≥3 letters) → extract all maximal runs → sort → solution key → insert into the per-rack set. Update features: min/max words, longest word, rarity. A leaf with any non-word run is a dead end.
- **Termination:** the search is exhaustive. The racks with zero solutions are the most expensive.

### 7.4 Safety limits

- Per-rack node budget and wall-clock budget. On overrun, write `n_solutions_capped = true` and the count so far, and log the rack to a retry queue to be run with a higher budget or better pruning. **The final dataset should have zero capped racks.** Treat any that remain as a bug or a known gap.
- No solutions are written out (§5.2). The per-rack set of solution keys lives in memory only and is freed after each rack.

### 7.5 Correctness traps to test explicitly

- Accidental 2-letter runs from side-by-side placement.
- Extending an existing word into a longer one (FOOT→FOOTS) and words joining end to end into one run.
- Repeated words in one solution (multiset, not set).
- Grids with cycles: a 2×2-or-larger enclosed region where crossings exceed (words − 1). The search must still find these.
- Same word multiset reachable by many placement orders → counted once.
- Racks with three copies of a letter (L, R, T, D, N, O, B max out at 3).

---

## 8. Parallelism, checkpointing, reproducibility

- Shard racks by RackId range, e.g. 1,000 shards of about 15.8k racks each. Process shards with rayon. Each shard writes one Parquet file atomically (temp file → rename). On restart, skip shards whose output file exists and is valid.
- Deterministic: sorted dictionary, sorted candidate order, sorted rack order, no RNG in the solver. If any sampled heuristic is added later, it must use a fixed seed.
- Output metadata: dice-table hash, NWL hash, frequency-list hash and wordfreq version, rarity-histogram bucket edges, solver git SHA, config (budgets).
- Progress: racks/sec, ETA, and a histogram of per-rack time with the slowest racks logged.
- **Compute: this Mac only (owner, 2026-12-05).** Apple M3 with 4 performance and 4 efficiency cores, 16 GB of memory and about 49 GB of free disk. No cloud. If the pilot projects a run that's too long, the fix is a faster solver (or strategy B), not more hardware. *(Claude's call:)* size shards so each finishes in a few minutes, so an interrupted run loses little, and run under `caffeinate` so the Mac doesn't sleep.

---

## 9. Performance expectations and pilot

Measured during design with a **naive Python** first-solution search (ENABLE, 60 random racks): median 15 ms, mean 160 ms on solvable racks; 1 of 60 hit the 20 s limit. The full exhaustive count costs more than finding one solution, and proving a rack unsolvable is the expensive case.

Projection: naive Python ≈ 30 CPU-days for solvable racks alone, which is not viable. A Rust implementation with per-rack candidate pruning and incremental checks is expected to be one to two orders of magnitude faster. **The real cost depends on the tail (hard and unsolvable racks) and must be measured.**

**Pilot plan (the plan's first milestone after correctness):**
1. Random sample of 10k racks, stratified by weight and vowel count. Seed fixed.
2. Report: exhaustive time distribution (p50/p90/p99/max), share of time spent on unsolvable racks, solutions-per-rack distribution, estimated total CPU-hours and wall-clock time for the full run on this Mac.
3. Use this to decide strategy A vs B and the node budgets.

Theoretical note: per rack this is a constant-size (12-tile) search, so formally O(1). In practice it is exponential in the branching factor (candidate words × anchor cells × offsets) and dominated by exhaustive refutation.

---

## 10. Testing and verification

- **Unit:** run extraction, 2-letter rejection, run-extension validity, RackId pack/unpack round-trip, weight fold (state sizes in §3.1, Σ = 6¹²).
- **Golden racks:** a small hand-made fixture dictionary (not NWL) with racks whose full solution sets were worked out by hand. These go in the repo.
- **Cross-check:** an independent brute-force reference solver (slow, simple, e.g. placing tiles cell by cell over a bounded board) run on a few hundred small/random racks. Solution sets must match exactly.
- **Output verifier (`babble verify`):** for sampled racks, re-check `best_grid` against every rule in §2, and confirm that its tiles are exactly the rack and its words are exactly `best_solution`.
- **Invariants on final data:** row count = 15,800,439; Σ weight = 2,176,782,336; zero capped racks; every `best_grid` re-validates; for every rack, Σ `rarity_hist` = `n_solutions`.

---

## 11. Owner decisions (made 2026-12-05)

| # | Question | Decision | Where |
|---|---|---|---|
| 1 | Dice faces | Confirmed against a physical set. The §3 table is final. | §3 |
| 2 | Offensive words | Ignore them. Full NWL2023: no blocklist, no flag, no NSWL2023 run. | §4 |
| 3a | Frequency list | wordfreq, pinned and exported once to a TSV. | §4 |
| 3b | Per-tier counts | A fine histogram of solutions by rarest-word rank, not fixed tiers. Tiers come later from cumulative sums in DuckDB. | §5.1, §5.3 |
| 4 | Per-solution output | None. Per-rack summary only. | §5.2 |
| 5 | Fifth tier | `unsolvable` is a separate label, not a tier. No beginner tier for now. | §5.3 |
| 6 | Compute target | This Mac only (M3, 4P + 4E cores, 16 GB). No cloud. | §8 |

**Claude's calls made while recording these** (marked *Claude's call* in the text; change any of them):

- `dict_hash` covers the normalized word list, not the bytes of `words.db` (§4).
- wordfreq ranks are positions among the 150,775 playable NWL words, not among all English words (§4).
- `rarity_hist` bucket edges: 1k / 2k / 3k / 5k / 10k / 20k / 30k / 50k / 100k / all ranked / unranked (§5.3).
- A `best_grid` column, because with no per-solution output the verifier needs one stored layout to check (§5.1, §10).
- Shards sized to finish in a few minutes, and runs under `caffeinate` (§8).

The remaining **[DECIDE]** items (§7) depend on benchmarks and are settled by the pilot.

---

## 12. Milestones (suggested)

1. `dice` + `babble racks`: enumerate racks and weights; regression tests pass.
2. `lexicon`: NWL load from `data/words.db`, filtering (expect 150,775 playable words), wordfreq rank export, candidate index; benchmark candidate generation per rack.
3. `grid` + `solver` (single-rack CLI that prints all solutions): passes golden and brute-force cross-checks.
4. Pilot on 10k racks on this Mac: choose strategy A vs B and set node budgets (§9).
5. `runner`: sharding, checkpointing, Parquet output, verifier.
6. Full run, then invariants check, then hand off the dataset for rating calibration.