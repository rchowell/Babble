use std::fs::{self, File};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use arrow::record_batch::RecordBatch;
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::basic::Compression;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;

/// Write `batch` to `<path>.tmp` (ZSTD, with key-value `meta`), fsync, rename onto `path`, then
/// fsync the parent directory. On failure the `.tmp` file is removed.
pub fn write_atomic(path: &Path, batch: &RecordBatch, meta: &[(String, String)]) -> Result<()> {
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    let result = write_and_rename(&tmp, path, batch, meta);
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// The writer settings of every Parquet file babble writes: ZSTD, plus key-value `meta`.
fn writer_props(meta: &[(String, String)]) -> WriterProperties {
    let kv = meta
        .iter()
        .map(|(k, v)| KeyValue::new(k.clone(), v.clone()))
        .collect();
    WriterProperties::builder()
        .set_compression(Compression::ZSTD(Default::default()))
        .set_key_value_metadata(Some(kv))
        .build()
}

/// `batch` encoded in memory exactly as `write_atomic` would write it.
pub fn encode(batch: &RecordBatch, meta: &[(String, String)]) -> Result<Vec<u8>> {
    let mut writer = ArrowWriter::try_new(Vec::new(), batch.schema(), Some(writer_props(meta)))?;
    writer.write(batch)?;
    Ok(writer.into_inner()?)
}

fn write_and_rename(
    tmp: &Path,
    path: &Path,
    batch: &RecordBatch,
    meta: &[(String, String)],
) -> Result<()> {
    let file = File::create(tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let mut writer = ArrowWriter::try_new(file, batch.schema(), Some(writer_props(meta)))?;
    writer.write(batch)?;
    let file = writer.into_inner()?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, path)
        .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))?;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("syncing directory {}", dir.display()))?;
    Ok(())
}

/// Read every batch of a Parquet file, plus its key-value metadata.
pub fn read_parquet(path: &Path) -> Result<(Vec<RecordBatch>, Vec<(String, String)>)> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
    let meta = builder
        .metadata()
        .file_metadata()
        .key_value_metadata()
        .map(|kvs| {
            kvs.iter()
                .map(|kv| (kv.key.clone(), kv.value.clone().unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default();
    let batches = builder.build()?.collect::<Result<Vec<_>, _>>()?;
    Ok((batches, meta))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::UInt64Array;
    use arrow::datatypes::{DataType, Field, Schema};

    use super::*;

    #[test]
    fn write_then_read_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.parquet");
        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::UInt64, false)]));
        let batch =
            RecordBatch::try_new(schema, vec![Arc::new(UInt64Array::from(vec![1, 2, 3]))]).unwrap();
        write_atomic(&path, &batch, &[("babble.k".into(), "v".into())]).unwrap();
        let (batches, meta) = read_parquet(&path).unwrap();
        assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 3);
        assert!(meta.contains(&("babble.k".to_string(), "v".to_string())));
        assert!(!dir.path().join("t.parquet.tmp").exists());
    }

    fn one_row(v: u64) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::UInt64, false)]));
        RecordBatch::try_new(schema, vec![Arc::new(UInt64Array::from(vec![v]))]).unwrap()
    }

    #[test]
    fn second_write_replaces_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.parquet");
        write_atomic(&path, &one_row(1), &[]).unwrap();
        write_atomic(&path, &one_row(2), &[]).unwrap();
        let (batches, _) = read_parquet(&path).unwrap();
        let col = batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<UInt64Array>()
            .unwrap();
        assert_eq!(col.value(0), 2);
        assert!(!dir.path().join("t.parquet.tmp").exists());
    }

    #[test]
    fn encode_matches_the_written_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.parquet");
        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::UInt64, false)]));
        let batch = RecordBatch::try_new(schema, vec![Arc::new(UInt64Array::from_iter_values(0..1000))]).unwrap();
        let meta = [("babble.k".to_string(), "v".to_string())];
        write_atomic(&path, &batch, &meta).unwrap();
        assert_eq!(encode(&batch, &meta).unwrap(), fs::read(&path).unwrap());
    }

    #[test]
    fn failed_write_removes_tmp() {
        let dir = tempfile::tempdir().unwrap();
        // Renaming a file onto an existing directory fails.
        let path = dir.path().join("target");
        std::fs::create_dir(&path).unwrap();
        assert!(write_atomic(&path, &one_row(1), &[]).is_err());
        assert!(!dir.path().join("target.tmp").exists());
    }
}
