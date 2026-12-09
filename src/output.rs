//! Rendering query results.

use std::io::Write;

use anyhow::Result;
use polars::prelude::*;
use serde_json::{Map, Number, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// One JSON object per row (default)
    Jsonl,
    /// A single JSON array of row objects
    Json,
    /// CSV with a header row
    Csv,
    /// Human-readable table
    Table,
}

fn float(v: f64) -> Value {
    Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

pub fn any_to_json(av: &AnyValue) -> Value {
    use AnyValue as A;
    match av {
        A::Null => Value::Null,
        A::Boolean(b) => Value::Bool(*b),
        A::Int8(v) => (*v).into(),
        A::Int16(v) => (*v).into(),
        A::Int32(v) => (*v).into(),
        A::Int64(v) => (*v).into(),
        A::UInt8(v) => (*v).into(),
        A::UInt16(v) => (*v).into(),
        A::UInt32(v) => (*v).into(),
        A::UInt64(v) => (*v).into(),
        A::Float32(v) => float(*v as f64),
        A::Float64(v) => float(*v),
        A::String(s) => Value::String((*s).to_string()),
        A::StringOwned(s) => Value::String(s.to_string()),
        A::List(s) => Value::Array(s.iter().map(|v| any_to_json(&v)).collect()),
        A::Struct(_, _, fields) => {
            let mut m = Map::new();
            for (f, v) in fields.iter().zip(av._iter_struct_av()) {
                m.insert(f.name().to_string(), any_to_json(&v));
            }
            Value::Object(m)
        }
        A::StructOwned(p) => {
            let mut m = Map::new();
            for (v, f) in p.0.iter().zip(p.1.iter()) {
                m.insert(f.name().to_string(), any_to_json(v));
            }
            Value::Object(m)
        }
        other => Value::String(other.to_string()),
    }
}

pub fn write(df: &mut DataFrame, fmt: Format, out: &mut impl Write) -> Result<()> {
    match fmt {
        Format::Jsonl | Format::Json => {
            let names: Vec<String> = df
                .get_column_names()
                .iter()
                .map(|n| n.to_string())
                .collect();
            let cols: Vec<Series> = df
                .columns()
                .iter()
                .map(|c| c.as_materialized_series().clone())
                .collect();
            if fmt == Format::Json {
                out.write_all(b"[")?;
            }
            for i in 0..df.height() {
                let mut m = Map::with_capacity(names.len());
                for (n, c) in names.iter().zip(&cols) {
                    m.insert(n.clone(), any_to_json(&c.get(i)?));
                }
                if fmt == Format::Json && i > 0 {
                    out.write_all(b",")?;
                }
                serde_json::to_writer(&mut *out, &Value::Object(m))?;
                if fmt == Format::Jsonl {
                    out.write_all(b"\n")?;
                }
            }
            if fmt == Format::Json {
                out.write_all(b"]\n")?;
            }
        }
        Format::Csv => {
            // CSV cannot hold nested values; render them as JSON text.
            let mut flat = df.clone();
            for c in df.columns() {
                if c.dtype().is_nested() {
                    let s: Vec<String> = c
                        .as_materialized_series()
                        .iter()
                        .map(|v| any_to_json(&v).to_string())
                        .collect();
                    flat.with_column(Column::new(c.name().clone(), s))?;
                }
            }
            CsvWriter::new(out).include_header(true).finish(&mut flat)?;
        }
        Format::Table => {
            // Safe: single-threaded CLI; these only affect Display formatting.
            unsafe {
                std::env::set_var("POLARS_FMT_MAX_ROWS", "-1");
                std::env::set_var("POLARS_FMT_MAX_COLS", "-1");
                std::env::set_var("POLARS_FMT_STR_LEN", "80");
            }
            writeln!(out, "{df}")?;
        }
    }
    Ok(())
}
