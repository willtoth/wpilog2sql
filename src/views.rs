//! SQL-facing tables built from loaded logs.

use anyhow::Result;
use polars::prelude::*;

use crate::load::{LoadedLog, base_entry};

pub const KEYS: [&str; 3] = ["file", "t", "ts_us"];

/// Exact µs -> s conversion (`x / 1e6`, correctly rounded; Polars would use `x * 1e-6`).
fn ts_seconds(ts: &Column) -> Result<Column> {
    let ca: Float64Chunked = ts.i64()?.iter().map(|v| v.map(|v| v as f64 / 1_000_000.0)).collect();
    Ok(ca.into_series().into_column())
}

/// `files(file, path, kind, start_s, end_s, rows)`
pub fn files(logs: &[LoadedLog]) -> Result<DataFrame> {
    let mut file = Vec::new();
    let mut path = Vec::new();
    let mut kind = Vec::new();
    let mut start = Vec::new();
    let mut end = Vec::new();
    let mut rows = Vec::new();
    for l in logs {
        let ts = l.df.column("timestamp")?.i64()?;
        file.push(l.file.clone());
        path.push(l.path.to_string_lossy().replace('\\', "/"));
        kind.push(l.kind.as_str());
        start.push(ts.min().map(|v| v as f64 / 1e6));
        end.push(ts.max().map(|v| v as f64 / 1e6));
        rows.push(l.df.height() as u64);
    }
    Ok(DataFrame::new_infer_height(vec![
        Column::new("file".into(), file),
        Column::new("path".into(), path),
        Column::new("kind".into(), kind),
        Column::new("start_s".into(), start),
        Column::new("end_s".into(), end),
        Column::new("rows".into(), rows),
    ])?)
}

/// `entries(file, name, type, dtype, unit, metadata, count, first_s, last_s)`
pub fn entries(logs: &[LoadedLog]) -> Result<DataFrame> {
    let mut file = Vec::new();
    let mut name = Vec::new();
    let mut ty = Vec::new();
    let mut dtype = Vec::new();
    let mut unit: Vec<Option<String>> = Vec::new();
    let mut metadata: Vec<Option<String>> = Vec::new();
    let mut count = Vec::new();
    let mut first = Vec::new();
    let mut last = Vec::new();
    for l in logs {
        let ts = l.df.column("timestamp")?.i64()?;
        for c in l.df.columns() {
            if c.name() == "timestamp" {
                continue;
            }
            let n = c.len() - c.null_count();
            if n == 0 {
                continue;
            }
            let mask = c.is_not_null();
            let present = ts.filter(&mask)?;
            let m = l.meta.get(base_entry(c.name(), &l.meta));
            file.push(l.file.clone());
            name.push(c.name().to_string());
            ty.push(m.map(|m| m.type_name.clone()).unwrap_or_default());
            dtype.push(c.dtype().to_string());
            unit.push(m.and_then(|m| m.unit.clone()));
            metadata.push(m.and_then(|m| m.metadata.clone()));
            count.push(n as u64);
            first.push(present.first().map(|v| v as f64 / 1e6));
            last.push(present.last().map(|v| v as f64 / 1e6));
        }
    }
    Ok(DataFrame::new_infer_height(vec![
        Column::new("file".into(), file),
        Column::new("name".into(), name),
        Column::new("type".into(), ty),
        Column::new("dtype".into(), dtype),
        Column::new("unit".into(), unit),
        Column::new("metadata".into(), metadata),
        Column::new("count".into(), count),
        Column::new("first_s".into(), first),
        Column::new("last_s".into(), last),
    ])?)
}

fn wide_one(l: &LoadedLog) -> Result<LazyFrame> {
    let ts = l.df.column("timestamp")?;
    let mut cols = Vec::with_capacity(l.df.width() + 2);
    cols.push(Column::new_scalar("file".into(), Scalar::from(PlSmallStr::from(l.file.as_str())), l.df.height()));
    cols.push(ts_seconds(ts)?.with_name("t".into()));
    cols.push(ts.clone().with_name("ts_us".into()));
    for c in l.df.columns() {
        if c.name() != "timestamp" {
            cols.push(c.clone());
        }
    }
    Ok(DataFrame::new_infer_height(cols)?.lazy())
}

/// `wide(file, t, ts_us, "<entry>"...)`: one row per distinct timestamp per file.
pub fn wide(logs: &[LoadedLog]) -> Result<LazyFrame> {
    let lfs: Vec<LazyFrame> = logs.iter().map(wide_one).collect::<Result<_>>()?;
    if lfs.len() == 1 {
        return Ok(lfs.into_iter().next().unwrap());
    }
    Ok(concat_lf_diagonal(lfs, UnionArgs { rechunk: false, parallel: true, ..Default::default() })?)
}

/// `wide` with every entry column forward-filled within each file.
pub fn wide_ffill(wide: LazyFrame) -> Result<LazyFrame> {
    let mut wide = wide;
    let schema = wide.collect_schema()?;
    let exprs: Vec<Expr> = schema
        .iter_names()
        .filter(|n| !KEYS.contains(&n.as_str()))
        .map(|n| {
            col(n.clone())
                .fill_null_with_strategy(FillNullStrategy::Forward(None))
                .over([col("file")])
        })
        .collect::<PolarsResult<_>>()?;
    Ok(wide.with_columns(exprs))
}

/// `samples(file, t, ts_us, name, value, text)`: one row per logged value.
pub fn samples(logs: &[LoadedLog]) -> Result<DataFrame> {
    let mut parts: Vec<DataFrame> = Vec::new();
    for l in logs {
        let ts = l.df.column("timestamp")?.i64()?;
        for c in l.df.columns() {
            if c.name() == "timestamp" || c.null_count() == c.len() {
                continue;
            }
            let mask = c.is_not_null();
            let s = c.as_materialized_series().filter(&mask)?;
            let n = s.len();
            let t_us = ts.filter(&mask)?.into_series();
            let (value, text) = value_text(&s)?;
            let df = DataFrame::new(
                n,
                vec![
                    Column::new_scalar("file".into(), Scalar::from(PlSmallStr::from(l.file.as_str())), n),
                    ts_seconds(&t_us.clone().into_column())?.with_name("t".into()),
                    t_us.with_name("ts_us".into()).into_column(),
                    Column::new_scalar("name".into(), Scalar::from(PlSmallStr::from(c.name().as_str())), n),
                    value.with_name("value".into()).into_column(),
                    text.with_name("text".into()).into_column(),
                ],
            )?;
            parts.push(df);
        }
    }
    if parts.is_empty() {
        return Ok(DataFrame::new_infer_height(vec![
            Column::new_empty("file".into(), &DataType::String),
            Column::new_empty("t".into(), &DataType::Float64),
            Column::new_empty("ts_us".into(), &DataType::Int64),
            Column::new_empty("name".into(), &DataType::String),
            Column::new_empty("value".into(), &DataType::Float64),
            Column::new_empty("text".into(), &DataType::String),
        ])?);
    }
    let mut out = parts.remove(0);
    for p in &parts {
        out.vstack_mut(p)?;
    }
    // Materialize scalar columns and make chunks contiguous.
    out.rechunk_mut_par();
    Ok(out.sort(["file", "ts_us"], SortMultipleOptions::default().with_maintain_order(true))?)
}

/// Split a non-null series into a numeric `value` and a textual `text` column.
fn value_text(s: &Series) -> Result<(Series, Series)> {
    let n = s.len();
    let null_f = || Series::full_null("".into(), n, &DataType::Float64);
    let null_s = || Series::full_null("".into(), n, &DataType::String);
    Ok(match s.dtype() {
        DataType::Boolean => (s.cast(&DataType::Float64)?, s.cast(&DataType::String)?),
        d if d.is_primitive_numeric() => (s.cast(&DataType::Float64)?, null_s()),
        DataType::String => (null_f(), s.clone()),
        _ => {
            let strings: Vec<String> = s
                .iter()
                .map(|av| crate::output::any_to_json(&av).to_string())
                .collect();
            (null_f(), Series::new("".into(), strings))
        }
    })
}
