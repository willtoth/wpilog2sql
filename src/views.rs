//! SQL-facing tables built from loaded logs.

use anyhow::Result;
use polars::prelude::*;
use rayon::prelude::*;

use crate::load::LoadedLog;

pub const KEYS: [&str; 3] = ["file", "t", "ts_us"];

fn secs(us: i64) -> f64 {
    us as f64 / 1_000_000.0
}

/// Exact µs -> s conversion (`x / 1e6`, correctly rounded; Polars would use `x * 1e-6`).
fn ts_seconds(ts: &Column) -> Result<Column> {
    let ca: Float64Chunked = ts.i64()?.iter().map(|v| v.map(secs)).collect();
    Ok(ca.into_series().into_column())
}

/// `files(file, path, kind, start_s, end_s)`
pub fn files(logs: &[LoadedLog]) -> Result<DataFrame> {
    Ok(DataFrame::new_infer_height(vec![
        Column::new(
            "file".into(),
            logs.iter().map(|l| l.file.clone()).collect::<Vec<_>>(),
        ),
        Column::new(
            "path".into(),
            logs.iter()
                .map(|l| l.path.to_string_lossy().replace('\\', "/"))
                .collect::<Vec<_>>(),
        ),
        Column::new(
            "kind".into(),
            logs.iter().map(|l| l.kind.as_str()).collect::<Vec<_>>(),
        ),
        Column::new(
            "start_s".into(),
            logs.iter()
                .map(|l| l.start_us.map(secs))
                .collect::<Vec<_>>(),
        ),
        Column::new(
            "end_s".into(),
            logs.iter().map(|l| l.end_us.map(secs)).collect::<Vec<_>>(),
        ),
    ])?)
}

/// `entries(file, name, type, unit, metadata, count, first_s, last_s, columns)`
pub fn entries(logs: &[LoadedLog]) -> Result<DataFrame> {
    let all = || {
        logs.iter()
            .flat_map(|l| l.entries.iter().map(move |e| (l, e)))
    };
    let columns: Vec<Series> = all()
        .map(|(_, e)| {
            let v: Vec<&str> = if e.columns.is_empty() {
                vec![e.name.as_str()]
            } else {
                e.columns.iter().map(|s| s.as_str()).collect()
            };
            Series::new("".into(), v)
        })
        .collect();
    let columns = if columns.is_empty() {
        Series::new_empty(
            "columns".into(),
            &DataType::List(Box::new(DataType::String)),
        )
    } else {
        Series::new("columns".into(), columns)
    };
    Ok(DataFrame::new_infer_height(vec![
        Column::new(
            "file".into(),
            all().map(|(l, _)| l.file.as_str()).collect::<Vec<_>>(),
        ),
        Column::new(
            "name".into(),
            all().map(|(_, e)| e.name.as_str()).collect::<Vec<_>>(),
        ),
        Column::new(
            "type".into(),
            all().map(|(_, e)| e.type_name.as_str()).collect::<Vec<_>>(),
        ),
        Column::new(
            "unit".into(),
            all().map(|(_, e)| e.unit.as_deref()).collect::<Vec<_>>(),
        ),
        Column::new(
            "metadata".into(),
            all()
                .map(|(_, e)| e.metadata.as_deref())
                .collect::<Vec<_>>(),
        ),
        Column::new(
            "count".into(),
            all().map(|(_, e)| e.count).collect::<Vec<_>>(),
        ),
        Column::new(
            "first_s".into(),
            all().map(|(_, e)| e.first_us.map(secs)).collect::<Vec<_>>(),
        ),
        Column::new(
            "last_s".into(),
            all().map(|(_, e)| e.last_us.map(secs)).collect::<Vec<_>>(),
        ),
        columns.into_column(),
    ])?)
}

fn wide_one(l: &LoadedLog) -> Result<LazyFrame> {
    let ts = l.df.column("timestamp")?;
    let mut cols = Vec::with_capacity(l.df.width() + 2);
    cols.push(Column::new_scalar(
        "file".into(),
        Scalar::from(PlSmallStr::from(l.file.as_str())),
        l.df.height(),
    ));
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
    Ok(concat_lf_diagonal(
        lfs,
        UnionArgs {
            rechunk: false,
            parallel: true,
            ..Default::default()
        },
    )?)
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
/// Rows are grouped by file and entry, time-ordered within each entry; use
/// ORDER BY for any other order. `with_text` = render non-scalar values as JSON.
pub fn samples(logs: &[LoadedLog], with_text: bool) -> Result<DataFrame> {
    let jobs: Vec<(&LoadedLog, &Column)> = logs
        .iter()
        .flat_map(|l| l.df.columns().iter().map(move |c| (l, c)))
        .filter(|(_, c)| c.name() != "timestamp" && c.null_count() < c.len())
        .collect();
    let parts: Vec<DataFrame> = jobs
        .par_iter()
        .map(|(l, c)| -> Result<DataFrame> {
            let ts = l.df.column("timestamp")?.i64()?;
            let mask = c.is_not_null();
            let s = c.as_materialized_series().filter(&mask)?;
            let n = s.len();
            let t_us = ts.filter(&mask)?;
            let t: Float64Chunked = t_us.iter().map(|v| v.map(secs)).collect();
            let (value, text) = value_text(&s, with_text)?;
            Ok(DataFrame::new(
                n,
                vec![
                    Column::new_scalar(
                        "file".into(),
                        Scalar::from(PlSmallStr::from(l.file.as_str())),
                        n,
                    ),
                    t.into_series().with_name("t".into()).into_column(),
                    t_us.into_series().with_name("ts_us".into()).into_column(),
                    Column::new_scalar(
                        "name".into(),
                        Scalar::from(PlSmallStr::from(c.name().as_str())),
                        n,
                    ),
                    value.with_name("value".into()).into_column(),
                    text.with_name("text".into()).into_column(),
                ],
            )?)
        })
        .collect::<Result<_>>()?;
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
    let mut out = parts[0].clone();
    for p in &parts[1..] {
        out.vstack_mut(p)?;
    }
    out.rechunk_mut_par();
    Ok(out)
}

/// Split a non-null series into a numeric `value` and a textual `text` column.
fn value_text(s: &Series, with_text: bool) -> Result<(Series, Series)> {
    let n = s.len();
    let null_f = || Series::full_null("".into(), n, &DataType::Float64);
    let null_s = || Series::full_null("".into(), n, &DataType::String);
    Ok(match s.dtype() {
        DataType::Boolean => (s.cast(&DataType::Float64)?, s.cast(&DataType::String)?),
        d if d.is_primitive_numeric() => {
            // Non-finite numbers become NULL so aggregates skip them (as wpilog2json stats does).
            let v = s.cast(&DataType::Float64)?;
            let v: Float64Chunked = v
                .f64()?
                .iter()
                .map(|x| x.filter(|x| x.is_finite()))
                .collect();
            (v.into_series(), null_s())
        }
        DataType::String => (null_f(), s.clone()),
        _ if !with_text => (null_f(), null_s()),
        _ => {
            let strings: Vec<String> = s
                .iter()
                .map(|av| crate::output::any_to_json(&av).to_string())
                .collect();
            (null_f(), Series::new("".into(), strings))
        }
    })
}
