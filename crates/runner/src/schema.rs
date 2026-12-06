//! The per-rack summary row, its Parquet schema, and run provenance.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use arrow::array::{
    Array, ArrayRef, AsArray, BooleanArray, ListBuilder, StringArray, UInt8Array, UInt32Array, UInt64Array,
    UInt64Builder,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, UInt8Type, UInt32Type, UInt64Type};
use arrow::record_batch::RecordBatch;
use dice::RackEntry;
use lexicon::{Lexicon, N_BUCKETS, RARITY_EDGES, Ranks, UNRANKED};
use solver::{Budget, RackResult};

use crate::parquet_io::read_parquet;

/// What a shard was computed from. Stored as `babble.<field>` file metadata, every value a string.
#[derive(Clone, Debug, PartialEq)]
pub struct Provenance {
    pub dict_hash: String,
    /// SHA-256 of the ranks file; "" without ranks.
    pub freq_hash: String,
    /// "" without ranks.
    pub wordfreq_version: String,
    pub dice_hash: String,
    /// `RARITY_EDGES` joined with commas.
    pub rarity_edges: String,
    pub solver_version: String,
    pub node_budget: u64,
    /// 0 when there is no time budget.
    pub time_budget_ms: u64,
}

impl Provenance {
    pub fn new(lex: &Lexicon, ranks: Option<&Ranks>, budget: &Budget, solver_version: &str) -> Provenance {
        Provenance {
            dict_hash: lex.dict_hash.clone(),
            freq_hash: ranks.map(|r| r.hash.clone()).unwrap_or_default(),
            wordfreq_version: ranks.map(|r| r.wordfreq_version.clone()).unwrap_or_default(),
            dice_hash: dice::dice_hash(),
            rarity_edges: RARITY_EDGES.iter().map(|e| e.to_string()).collect::<Vec<_>>().join(","),
            solver_version: solver_version.to_string(),
            node_budget: budget.max_nodes,
            time_budget_ms: budget.max_time.map_or(0, |d| d.as_millis() as u64),
        }
    }

    /// Every field as (name, value), in declaration order.
    fn fields(&self) -> [(&'static str, String); 8] {
        [
            ("dict_hash", self.dict_hash.clone()),
            ("freq_hash", self.freq_hash.clone()),
            ("wordfreq_version", self.wordfreq_version.clone()),
            ("dice_hash", self.dice_hash.clone()),
            ("rarity_edges", self.rarity_edges.clone()),
            ("solver_version", self.solver_version.clone()),
            ("node_budget", self.node_budget.to_string()),
            ("time_budget_ms", self.time_budget_ms.to_string()),
        ]
    }

    /// The value of field `name` as stored in metadata.
    pub(crate) fn field(&self, name: &str) -> String {
        self.fields().into_iter().find(|(k, _)| *k == name).map(|(_, v)| v).unwrap_or_default()
    }

    pub fn to_metadata(&self) -> Vec<(String, String)> {
        self.fields().into_iter().map(|(k, v)| (format!("babble.{k}"), v)).collect()
    }

    /// `None` if any field is missing or a number doesn't parse.
    pub fn from_metadata(kv: &[(String, String)]) -> Option<Provenance> {
        let get = |name: &str| {
            let key = format!("babble.{name}");
            kv.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone())
        };
        Some(Provenance {
            dict_hash: get("dict_hash")?,
            freq_hash: get("freq_hash")?,
            wordfreq_version: get("wordfreq_version")?,
            dice_hash: get("dice_hash")?,
            rarity_edges: get("rarity_edges")?,
            solver_version: get("solver_version")?,
            node_budget: get("node_budget")?.parse().ok()?,
            time_budget_ms: get("time_budget_ms")?.parse().ok()?,
        })
    }

    /// The first field that differs, ignoring `solver_version`.
    pub fn mismatch(&self, other: &Provenance) -> Option<String> {
        self.fields()
            .into_iter()
            .zip(other.fields())
            .find(|((k, a), (_, b))| *k != "solver_version" && a != b)
            .map(|((k, _), _)| k.to_string())
    }
}

/// One output row (one rack).
#[derive(Clone, Debug, PartialEq)]
pub struct SummaryRow {
    pub rack_id: u64,
    pub rack: String,
    pub weight: u32,
    pub vowels: u8,
    pub solvable: bool,
    pub n_solutions: u64,
    /// Written as `n_solutions_capped`.
    pub capped: bool,
    pub min_words: u8,
    pub max_words: u8,
    pub longest_word_min: u8,
    /// `None` when unsolvable or when the best solution needs an unranked word.
    pub best_rarity: Option<u32>,
    /// The words, space-separated.
    pub best_solution: Option<String>,
    pub best_grid: Option<String>,
    pub rarity_hist: [u64; N_BUCKETS],
    pub search_nodes: u64,
    /// Candidate building plus search, in µs.
    pub solve_us: u64,
}

impl SummaryRow {
    pub fn new(e: &RackEntry, r: &RackResult) -> SummaryRow {
        let solvable = r.n_solutions > 0;
        SummaryRow {
            rack_id: e.id.0,
            rack: e.id.to_string(),
            weight: e.weight,
            vowels: dice::vowels(&e.id.counts()),
            solvable,
            n_solutions: r.n_solutions,
            capped: r.capped,
            min_words: r.min_words,
            max_words: r.max_words,
            longest_word_min: r.longest_word_min,
            best_rarity: (solvable && r.best_rarity != UNRANKED).then_some(r.best_rarity),
            best_solution: r.best_solution.clone(),
            best_grid: r.best_grid.clone(),
            rarity_hist: r.rarity_hist,
            search_nodes: r.search_nodes,
            solve_us: r.cand_us + r.search_us,
        }
    }

    /// The row's size before encoding: the fixed-width columns (a bool is a byte), the string
    /// lengths and the histogram.
    pub fn raw_bytes(&self) -> u64 {
        // rack_id, weight, vowels, solvable, n_solutions, capped, min/max_words, longest_word_min,
        // best_rarity, search_nodes, solve_us.
        const FIXED: usize = 8 + 4 + 1 + 1 + 8 + 1 + 1 + 1 + 1 + 4 + 8 + 8;
        let strings = self.rack.len() + self.best_solution.as_ref().map_or(0, String::len) + self.best_grid.as_ref().map_or(0, String::len);
        (FIXED + 8 * N_BUCKETS + strings) as u64
    }
}

fn hist_item() -> Field {
    Field::new_list_field(DataType::UInt64, false)
}

/// The Parquet columns, in order.
fn schema() -> SchemaRef {
    use DataType::*;
    Arc::new(Schema::new(vec![
        Field::new("rack_id", UInt64, false),
        Field::new("rack", Utf8, false),
        Field::new("weight", UInt32, false),
        Field::new("vowels", UInt8, false),
        Field::new("solvable", Boolean, false),
        Field::new("n_solutions", UInt64, false),
        Field::new("n_solutions_capped", Boolean, false),
        Field::new("min_words", UInt8, false),
        Field::new("max_words", UInt8, false),
        Field::new("longest_word_min", UInt8, false),
        Field::new("best_rarity", UInt32, true),
        Field::new("best_solution", Utf8, true),
        Field::new("best_grid", Utf8, true),
        Field::new("rarity_hist", List(Arc::new(hist_item())), false),
        Field::new("search_nodes", UInt64, false),
        Field::new("solve_us", UInt64, false),
    ]))
}

pub fn to_batch(rows: &[SummaryRow]) -> RecordBatch {
    let mut hist = ListBuilder::new(UInt64Builder::with_capacity(rows.len() * N_BUCKETS)).with_field(hist_item());
    for r in rows {
        hist.values().append_slice(&r.rarity_hist);
        hist.append(true);
    }
    let columns: Vec<ArrayRef> = vec![
        Arc::new(rows.iter().map(|r| r.rack_id).collect::<UInt64Array>()),
        Arc::new(rows.iter().map(|r| Some(r.rack.as_str())).collect::<StringArray>()),
        Arc::new(rows.iter().map(|r| r.weight).collect::<UInt32Array>()),
        Arc::new(rows.iter().map(|r| r.vowels).collect::<UInt8Array>()),
        Arc::new(rows.iter().map(|r| Some(r.solvable)).collect::<BooleanArray>()),
        Arc::new(rows.iter().map(|r| r.n_solutions).collect::<UInt64Array>()),
        Arc::new(rows.iter().map(|r| Some(r.capped)).collect::<BooleanArray>()),
        Arc::new(rows.iter().map(|r| r.min_words).collect::<UInt8Array>()),
        Arc::new(rows.iter().map(|r| r.max_words).collect::<UInt8Array>()),
        Arc::new(rows.iter().map(|r| r.longest_word_min).collect::<UInt8Array>()),
        Arc::new(rows.iter().map(|r| r.best_rarity).collect::<UInt32Array>()),
        Arc::new(rows.iter().map(|r| r.best_solution.as_deref()).collect::<StringArray>()),
        Arc::new(rows.iter().map(|r| r.best_grid.as_deref()).collect::<StringArray>()),
        Arc::new(hist.finish()),
        Arc::new(rows.iter().map(|r| r.search_nodes).collect::<UInt64Array>()),
        Arc::new(rows.iter().map(|r| r.solve_us).collect::<UInt64Array>()),
    ];
    RecordBatch::try_new(schema(), columns).expect("columns match the schema")
}

/// Decode batches written by `to_batch`; errors if the columns differ from the schema.
pub(crate) fn rows_from_batches(batches: &[RecordBatch]) -> Result<Vec<SummaryRow>> {
    let want = schema();
    let mut rows = Vec::with_capacity(batches.iter().map(|b| b.num_rows()).sum());
    for b in batches {
        ensure!(b.schema().fields() == want.fields(), "unexpected columns: {:?}", b.schema().fields());
        let u64s = |i: usize| b.column(i).as_primitive::<UInt64Type>();
        let u8s = |i: usize| b.column(i).as_primitive::<UInt8Type>();
        let (rack, solvable, capped) = (b.column(1).as_string::<i32>(), b.column(4).as_boolean(), b.column(6).as_boolean());
        let weight = b.column(2).as_primitive::<UInt32Type>();
        let best_rarity = b.column(10).as_primitive::<UInt32Type>();
        let (best_solution, best_grid) = (b.column(11).as_string::<i32>(), b.column(12).as_string::<i32>());
        let hist = b.column(13).as_list::<i32>();
        for i in 0..b.num_rows() {
            let h = hist.value(i);
            let h = h.as_primitive::<UInt64Type>();
            ensure!(h.len() == N_BUCKETS, "rarity_hist has {} buckets, expected {N_BUCKETS}", h.len());
            let mut rarity_hist = [0u64; N_BUCKETS];
            rarity_hist.copy_from_slice(h.values());
            let opt_str = |a: &StringArray| (!a.is_null(i)).then(|| a.value(i).to_string());
            rows.push(SummaryRow {
                rack_id: u64s(0).value(i),
                rack: rack.value(i).to_string(),
                weight: weight.value(i),
                vowels: u8s(3).value(i),
                solvable: solvable.value(i),
                n_solutions: u64s(5).value(i),
                capped: capped.value(i),
                min_words: u8s(7).value(i),
                max_words: u8s(8).value(i),
                longest_word_min: u8s(9).value(i),
                best_rarity: (!best_rarity.is_null(i)).then(|| best_rarity.value(i)),
                best_solution: opt_str(best_solution),
                best_grid: opt_str(best_grid),
                rarity_hist,
                search_nodes: u64s(14).value(i),
                solve_us: u64s(15).value(i),
            });
        }
    }
    Ok(rows)
}

/// Read a shard's rows and provenance.
pub fn read_shard(path: &Path) -> Result<(Vec<SummaryRow>, Provenance)> {
    let (batches, meta) = read_parquet(path)?;
    let prov = Provenance::from_metadata(&meta)
        .with_context(|| format!("{}: missing or malformed babble.* provenance metadata", path.display()))?;
    let rows = rows_from_batches(&batches).with_context(|| format!("decoding {}", path.display()))?;
    Ok((rows, prov))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dice::RackId;

    use super::*;
    use crate::parquet_io::write_atomic;

    #[test]
    fn provenance_round_trips_and_mismatch_ignores_solver_version() {
        let lex = Lexicon::from_words(&["DOG"]);
        let budget = Budget { max_nodes: 7, max_time: Some(Duration::from_secs(2)) };
        let p = Provenance::new(&lex, Some(&Ranks::from_pairs(&[("DOG", 1)])), &budget, "abc");
        assert_eq!((p.time_budget_ms, p.wordfreq_version.as_str()), (2000, "test"));
        assert_eq!(p.rarity_edges, "1000,2000,3000,5000,10000,20000,30000,50000,100000");
        let meta = p.to_metadata();
        assert!(meta.contains(&("babble.node_budget".into(), "7".into())));
        assert_eq!(Provenance::from_metadata(&meta), Some(p.clone()));
        assert_eq!(Provenance::from_metadata(&meta[1..]), None);
        let other = Provenance { solver_version: "def".into(), ..p.clone() };
        assert_eq!(p.mismatch(&other), None);
        let other = Provenance { node_budget: 8, ..other };
        assert_eq!(p.mismatch(&other).as_deref(), Some("node_budget"));
        let none = Provenance::new(&lex, None, &Budget::UNLIMITED, "abc");
        assert_eq!((none.freq_hash.as_str(), none.time_budget_ms), ("", 0));
    }

    #[test]
    fn rows_round_trip_with_spec_columns() {
        let e = RackEntry { id: RackId::parse("DFGLLMOORTUZ").unwrap(), weight: 160 };
        let mut hist = [0; N_BUCKETS];
        hist[8] = 2;
        let solved = RackResult {
            n_solutions: 2,
            min_words: 3,
            max_words: 3,
            longest_word_min: 7,
            best_rarity: 60_000,
            best_solution: Some("DOG LUTZ ROOMFUL".into()),
            best_grid: Some("ROOMFUL".into()),
            rarity_hist: hist,
            search_nodes: 9,
            cand_us: 3,
            search_us: 4,
            ..Default::default()
        };
        let unranked = RackResult { best_rarity: UNRANKED, ..solved.clone() };
        let unsolvable = RackResult { capped: true, best_rarity: UNRANKED, search_nodes: 5, ..Default::default() };
        let rows: Vec<SummaryRow> = [solved, unranked, unsolvable].iter().map(|r| SummaryRow::new(&e, r)).collect();
        assert_eq!((rows[0].vowels, rows[0].solve_us, rows[0].best_rarity, rows[1].best_rarity), (3, 7, Some(60_000), None));
        assert_eq!((rows[2].solvable, rows[2].capped, rows[2].best_rarity, &rows[2].best_solution), (false, true, None, &None));
        // 46 fixed + 88 hist + 12 rack (+ "DOG LUTZ ROOMFUL" and "ROOMFUL" when solved).
        assert_eq!((rows[0].raw_bytes(), rows[2].raw_bytes()), (146 + 16 + 7, 146));

        let batch = to_batch(&rows);
        let cols: Vec<String> =
            batch.schema().fields().iter().map(|f| format!("{} {}{}", f.name(), f.data_type(), if f.is_nullable() { "?" } else { "" })).collect();
        assert_eq!(
            cols.join(", "),
            "rack_id UInt64, rack Utf8, weight UInt32, vowels UInt8, solvable Boolean, n_solutions UInt64, \
             n_solutions_capped Boolean, min_words UInt8, max_words UInt8, longest_word_min UInt8, best_rarity UInt32?, \
             best_solution Utf8?, best_grid Utf8?, rarity_hist List(non-null UInt64), search_nodes UInt64, solve_us UInt64"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.parquet");
        let prov = Provenance::new(&Lexicon::from_words(&["DOG"]), None, &Budget::UNLIMITED, "t");
        write_atomic(&path, &batch, &prov.to_metadata()).unwrap();
        assert_eq!(read_shard(&path).unwrap(), (rows, prov));
    }
}
