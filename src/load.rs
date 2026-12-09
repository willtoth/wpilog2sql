//! Loading `.wpilog` / `.hoot` files into Polars DataFrames.
//!
//! Each file is first scanned cheaply for its entry list and per-entry
//! statistics; only the entries a query needs are then decoded.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use globset::{GlobSet, GlobSetBuilder};
use polars::prelude::*;

use crate::refs::Selection;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Wpilog,
    Hoot,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Wpilog => "wpilog",
            Kind::Hoot => "hoot",
        }
    }
}

/// One logged entry (signal) and its statistics.
#[derive(Clone, Debug, Default)]
pub struct EntryInfo {
    pub name: String,
    pub type_name: String,
    pub unit: Option<String>,
    pub metadata: Option<String>,
    /// `None` when unknown without a full decode (hoot files).
    pub count: Option<u64>,
    pub first_us: Option<i64>,
    pub last_us: Option<i64>,
    /// Column names in `wide` (struct fields are flattened); empty = just `name`.
    pub columns: Vec<String>,
}

pub struct LoadedLog {
    /// Short label used in the `file` column (file name, or path if ambiguous).
    pub file: String,
    pub path: PathBuf,
    pub kind: Kind,
    pub start_us: Option<i64>,
    pub end_us: Option<i64>,
    /// Every entry in the file (after `-e`/`-x`), whether decoded or not.
    pub entries: Vec<EntryInfo>,
    /// `timestamp` (Int64 µs) + decoded entry columns, structs flattened.
    pub df: DataFrame,
}

/// What a command needs from each file.
pub struct Plan<'a> {
    /// Decode entry data at all (false for queries over `files`/`entries` only).
    pub data: bool,
    /// Which entries to decode, given one file's entry names.
    pub select: &'a (dyn Fn(&[&str]) -> Selection + Sync),
    /// Hoot entry counts need a full decode; request it.
    pub hoot_stats: bool,
}

/// Include/exclude globs on entry names.
pub struct EntryFilter {
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
}

impl EntryFilter {
    pub fn new(include: &[String], exclude: &[String]) -> Result<Self> {
        fn build(pats: &[String]) -> Result<Option<GlobSet>> {
            if pats.is_empty() {
                return Ok(None);
            }
            let mut b = GlobSetBuilder::new();
            for p in pats {
                // `*` matches across `/`, like wpilog2json's globs.
                b.add(
                    globset::GlobBuilder::new(p)
                        .literal_separator(false)
                        .build()
                        .with_context(|| format!("bad glob {p:?}"))?,
                );
            }
            Ok(Some(b.build()?))
        }
        Ok(Self {
            include: build(include)?,
            exclude: build(exclude)?,
        })
    }

    pub fn wants(&self, name: &str) -> bool {
        if let Some(inc) = &self.include
            && !inc.is_match(name)
        {
            return false;
        }
        if let Some(exc) = &self.exclude
            && exc.is_match(name)
        {
            return false;
        }
        true
    }
}

/// Expand CLI file arguments: plain files, directories (recursive), and globs.
pub fn expand_inputs(args: &[String]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for a in args {
        let p = Path::new(a);
        if p.is_dir() {
            walk_dir(p, &mut out)?;
        } else if p.is_file() {
            out.push(p.to_path_buf());
        } else if a.contains(['*', '?', '[']) {
            let mut any = false;
            for e in glob::glob(a).with_context(|| format!("bad file glob {a:?}"))? {
                let e = e?;
                if e.is_file() && is_log(&e) {
                    out.push(e);
                    any = true;
                }
            }
            if !any {
                bail!("no log files match {a:?}");
            }
        } else {
            bail!("no such file: {a}");
        }
    }
    if out.is_empty() {
        bail!("no .wpilog or .hoot files found");
    }
    Ok(out)
}

fn walk_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.path());
    for e in entries {
        let p = e.path();
        if p.is_dir() {
            walk_dir(&p, out)?;
        } else if is_log(&p) {
            out.push(p);
        }
    }
    Ok(())
}

fn is_log(p: &Path) -> bool {
    matches!(
        p.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("wpilog") | Some("hoot")
    )
}

/// Labels for the `file` column: bare file names unless they collide.
pub fn labels(paths: &[PathBuf]) -> Vec<String> {
    let names: Vec<String> = paths
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
        .collect();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for n in &names {
        *seen.entry(n.as_str()).or_default() += 1;
    }
    names
        .iter()
        .zip(paths)
        .map(|(n, p)| {
            if seen[n.as_str()] > 1 {
                p.to_string_lossy().replace('\\', "/")
            } else {
                n.clone()
            }
        })
        .collect()
}

fn empty_df() -> Result<DataFrame> {
    Ok(DataFrame::new_infer_height(vec![Column::new_empty(
        "timestamp".into(),
        &DataType::Int64,
    )])?)
}

pub fn load(path: &Path, label: String, filter: &EntryFilter, plan: &Plan) -> Result<LoadedLog> {
    let kind = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("hoot") => Kind::Hoot,
        _ => Kind::Wpilog,
    };
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let err = |e: &dyn std::fmt::Display| anyhow::anyhow!("{}: {e}", path.display());

    let (mut entries, start_us, end_us, df) = match kind {
        Kind::Wpilog => {
            let scan = scan_wpilog(&data, |n| filter.wants(n)).map_err(|e| err(&e))?;
            let mut entries = scan.entries;
            entries.retain(|e| filter.wants(&e.name));
            let df = if plan.data {
                let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
                let sel = (plan.select)(&names);
                let df = wpilog_polars::WpilogParser::from_bytes_selected(&data, |n| {
                    filter.wants(n) && sel.wants(n)
                })
                .map_err(|e| err(&e))?;
                match sel {
                    Selection::All => df,
                    // Keep one row per timestamp of every entry, as a full load would.
                    Selection::Only(_) => onto_grid(df, scan.timestamps)?,
                }
            } else {
                empty_df()?
            };
            (entries, scan.start_us, scan.end_us, df)
        }
        Kind::Hoot => {
            let report = hoot_polars::HootParser::inspect(&data).map_err(|e| err(&e))?;
            let entries: Vec<EntryInfo> = report
                .schema
                .signals()
                .filter(|s| filter.wants(&s.name))
                .map(|s| EntryInfo {
                    name: s.name.clone(),
                    type_name: s.original_type.clone(),
                    unit: (!s.units.is_empty()).then(|| s.units.clone()),
                    metadata: (!s.metadata.is_empty()).then(|| s.metadata.clone()),
                    ..Default::default()
                })
                .collect();
            let df = if plan.data || plan.hoot_stats {
                let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
                let sel = if plan.hoot_stats {
                    Selection::All
                } else {
                    (plan.select)(&names)
                };
                let wanted: Vec<&str> = names.iter().copied().filter(|n| sel.wants(n)).collect();
                if wanted.is_empty() {
                    empty_df()?
                } else {
                    hoot_polars::HootParser::from_bytes_selected(data, &wanted)
                        .map_err(|e| err(&e))?
                }
            } else {
                empty_df()?
            };
            (
                entries,
                report.min_timestamp_us,
                report.max_timestamp_us,
                df,
            )
        }
    };

    if kind == Kind::Hoot {
        fill_stats_from_df(&mut entries, &df)?;
    }
    let df = flatten_structs(df)?;
    Ok(LoadedLog {
        file: label,
        path: path.to_path_buf(),
        kind,
        start_us,
        end_us,
        entries,
        df,
    })
}

/// Count / first / last for entries that were decoded (hoot has no cheap scan).
fn fill_stats_from_df(entries: &mut [EntryInfo], df: &DataFrame) -> Result<()> {
    let Ok(ts) = df.column("timestamp") else {
        return Ok(());
    };
    let ts = ts.i64()?;
    for e in entries {
        if let Ok(c) = df.column(&e.name) {
            let mask = c.is_not_null();
            let present = ts.filter(&mask)?;
            e.count = Some(present.len() as u64);
            e.first_us = present.first();
            e.last_us = present.last();
        }
    }
    Ok(())
}

struct WpilogScan {
    entries: Vec<EntryInfo>,
    start_us: Option<i64>,
    end_us: Option<i64>,
    /// Sorted distinct timestamps of data records of wanted entries.
    timestamps: Vec<i64>,
}

/// Left-join a pruned frame onto the full timestamp grid.
fn onto_grid(df: DataFrame, grid: Vec<i64>) -> Result<DataFrame> {
    let grid = DataFrame::new_infer_height(vec![Column::new("timestamp".into(), grid)])?;
    Ok(grid
        .lazy()
        .join(
            df.lazy(),
            [col("timestamp")],
            [col("timestamp")],
            JoinArgs::new(JoinType::Left),
        )
        .sort(["timestamp"], SortMultipleOptions::default())
        .collect()?)
}

/// One pass over record headers: entry list, types, metadata, counts, time span,
/// and struct schemas (to name flattened struct columns).
fn scan_wpilog(data: &[u8], wants: impl Fn(&str) -> bool) -> Result<WpilogScan> {
    use wpilog_polars::datalog::DataLogReader;
    enum Slot {
        Entry(usize, bool),
        Schema(String),
    }
    let mut timestamps: Vec<i64> = Vec::new();
    let reader = DataLogReader::new(data);
    if !reader.is_valid() {
        bail!("not a WPILOG file");
    }
    let mut by_name: HashMap<String, usize> = HashMap::new();
    let mut live: HashMap<u32, Slot> = HashMap::new();
    let mut entries: Vec<EntryInfo> = Vec::new();
    let mut schemas: HashMap<String, String> = HashMap::new();
    let (mut start, mut end) = (None::<i64>, None::<i64>);

    for rec in reader.records().map_err(|e| anyhow::anyhow!("{e}"))? {
        let Ok(rec) = rec else { break }; // truncated tail
        if rec.is_control() {
            if rec.is_start() {
                let Ok(s) = rec.get_start_data() else {
                    continue;
                };
                if s.type_name == "structschema" {
                    let n = s
                        .name
                        .strip_prefix("/.schema/struct:")
                        .unwrap_or(&s.name)
                        .to_string();
                    live.insert(s.entry, Slot::Schema(n));
                    continue;
                }
                let i = *by_name.entry(s.name.clone()).or_insert_with(|| {
                    entries.push(EntryInfo {
                        name: s.name.clone(),
                        type_name: s.type_name.clone(),
                        ..Default::default()
                    });
                    entries.len() - 1
                });
                if !s.metadata.is_empty() {
                    entries[i].metadata = Some(s.metadata);
                }
                live.insert(s.entry, Slot::Entry(i, wants(&s.name)));
            } else if rec.is_finish() {
                if let Ok(id) = rec.get_finish_entry() {
                    live.remove(&id);
                }
            } else if rec.is_set_metadata()
                && let Ok(md) = rec.get_set_metadata_data()
                && let Some(Slot::Entry(i, _)) = live.get(&md.entry)
            {
                entries[*i].metadata = Some(md.metadata);
            }
            continue;
        }
        let t = rec.timestamp as i64;
        match live.get(&rec.entry) {
            Some(Slot::Entry(i, wanted)) => {
                if *wanted && timestamps.last() != Some(&t) {
                    timestamps.push(t);
                }
                let e = &mut entries[*i];
                e.count = Some(e.count.unwrap_or(0) + 1);
                e.first_us = Some(e.first_us.map_or(t, |f| f.min(t)));
                e.last_us = Some(e.last_us.map_or(t, |l| l.max(t)));
                start = Some(start.map_or(t, |s| s.min(t)));
                end = Some(end.map_or(t, |s| s.max(t)));
            }
            Some(Slot::Schema(n)) => {
                schemas.insert(n.clone(), rec.get_string());
            }
            None => {}
        }
    }

    for e in &mut entries {
        // Unit from JSON metadata (AdvantageKit / Epilogue style).
        if let Some(md) = &e.metadata
            && let Ok(serde_json::Value::Object(o)) = serde_json::from_str::<serde_json::Value>(md)
        {
            for k in ["unit", "units"] {
                if let Some(serde_json::Value::String(u)) = o.get(k) {
                    e.unit = Some(u.clone());
                }
            }
        }
        if let Some(st) = e.type_name.strip_prefix("struct:")
            && !st.ends_with("[]")
        {
            let mut cols = Vec::new();
            struct_leaves(st, &e.name, &schemas, 0, &mut cols);
            if !cols.is_empty() {
                e.columns = cols;
            }
        }
    }
    entries.retain(|e| e.count.is_some() && !e.name.contains("/.schema/"));
    timestamps.sort_unstable();
    timestamps.dedup();
    Ok(WpilogScan {
        entries,
        start_us: start,
        end_us: end,
        timestamps,
    })
}

/// Flattened leaf column names of a struct, following nested (non-array) structs.
fn struct_leaves(
    st: &str,
    prefix: &str,
    schemas: &HashMap<String, String>,
    depth: u32,
    out: &mut Vec<String>,
) {
    let Some(text) = schemas.get(st) else { return };
    if depth > 32 {
        return;
    }
    for decl in text.split(';') {
        let mut d = decl.trim();
        if d.is_empty() {
            continue;
        }
        if d.starts_with("enum")
            && let Some(close) = d.find('}')
        {
            d = d[close + 1..].trim();
        }
        let mut parts = d.split_whitespace();
        let (Some(ty), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let is_array = name.contains('[');
        let name = name.split([':', '[']).next().unwrap_or(name);
        let full = format!("{prefix}.{name}");
        if !is_array && schemas.contains_key(ty) {
            struct_leaves(ty, &full, schemas, depth + 1, out);
        } else {
            out.push(full);
        }
    }
}

/// Recursively unnest struct columns into `parent.field` columns.
fn flatten_structs(mut df: DataFrame) -> Result<DataFrame> {
    loop {
        let structs: Vec<PlSmallStr> = df
            .columns()
            .iter()
            .filter(|c| matches!(c.dtype(), DataType::Struct(_)))
            .map(|c| c.name().clone())
            .collect();
        if structs.is_empty() {
            return Ok(df);
        }
        df = df.unnest(structs, Some("."))?;
    }
}
