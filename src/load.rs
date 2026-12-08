//! Loading `.wpilog` / `.hoot` files into Polars DataFrames.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use globset::{GlobSet, GlobSetBuilder};
use polars::prelude::*;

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

/// Per-entry metadata that is not carried by the DataFrame itself.
#[derive(Clone, Debug, Default)]
pub struct EntryMeta {
    pub type_name: String,
    pub unit: Option<String>,
    pub metadata: Option<String>,
}

pub struct LoadedLog {
    /// Short label used in the `file` column (file name, or path if ambiguous).
    pub file: String,
    pub path: PathBuf,
    pub kind: Kind,
    /// `timestamp` (Int64 µs) followed by one column per entry. Struct columns
    /// are flattened into `parent.field` leaf columns.
    pub df: DataFrame,
    /// Keyed by top-level entry name (before struct flattening).
    pub meta: HashMap<String, EntryMeta>,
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
                // `*` should match across `/` like wpilog2json's globs.
                b.add(
                    globset::GlobBuilder::new(p)
                        .literal_separator(false)
                        .build()
                        .with_context(|| format!("bad glob {p:?}"))?,
                );
            }
            Ok(Some(b.build()?))
        }
        Ok(Self { include: build(include)?, exclude: build(exclude)? })
    }

    pub fn is_noop(&self) -> bool {
        self.include.is_none() && self.exclude.is_none()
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
        p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("wpilog") | Some("hoot")
    )
}

/// Labels for the `file` column: bare file names unless they collide.
pub fn labels(paths: &[PathBuf]) -> Vec<String> {
    let names: Vec<String> = paths
        .iter()
        .map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
        .collect();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for n in &names {
        *seen.entry(n.as_str()).or_default() += 1;
    }
    names
        .iter()
        .zip(paths)
        .map(|(n, p)| if seen[n.as_str()] > 1 { p.to_string_lossy().replace('\\', "/") } else { n.clone() })
        .collect()
}

pub fn load(path: &Path, label: String, filter: &EntryFilter) -> Result<LoadedLog> {
    let kind = match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("hoot") => Kind::Hoot,
        _ => Kind::Wpilog,
    };
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let (df, meta) = match kind {
        Kind::Wpilog => {
            let meta = wpilog_meta(&data)?;
            let df = wpilog_polars::WpilogParser::from_bytes(data)
                .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
            (df, meta)
        }
        Kind::Hoot => {
            let report = hoot_polars::HootParser::inspect(&data)
                .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
            let meta = report
                .schema
                .signals()
                .map(|s| {
                    (
                        s.name.clone(),
                        EntryMeta {
                            type_name: s.original_type.clone(),
                            unit: (!s.units.is_empty()).then(|| s.units.clone()),
                            metadata: (!s.metadata.is_empty()).then(|| s.metadata.clone()),
                        },
                    )
                })
                .collect();
            let df = hoot_polars::HootParser::from_bytes(data)
                .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
            (df, meta)
        }
    };

    let df = if filter.is_noop() {
        df
    } else {
        let keep: Vec<PlSmallStr> = df
            .get_column_names()
            .into_iter()
            .filter(|n| n.as_str() == "timestamp" || filter.wants(n))
            .cloned()
            .collect();
        df.select(keep)?
    };
    let df = flatten_structs(df)?;
    Ok(LoadedLog { file: label, path: path.to_path_buf(), kind, df, meta })
}

/// Scan WPILog control records for entry types and metadata.
fn wpilog_meta(data: &[u8]) -> Result<HashMap<String, EntryMeta>> {
    use wpilog_polars::datalog::DataLogReader;
    let reader = DataLogReader::new(data);
    let mut by_id: HashMap<u32, String> = HashMap::new();
    let mut out: HashMap<String, EntryMeta> = HashMap::new();
    let records = reader.records().map_err(|e| anyhow::anyhow!("{e}"))?;
    for rec in records {
        let Ok(rec) = rec else { break }; // truncated tail
        if !rec.is_control() {
            continue;
        }
        if rec.is_start() {
            if let Ok(s) = rec.get_start_data() {
                let m = out.entry(s.name.clone()).or_default();
                if m.type_name.is_empty() {
                    m.type_name = s.type_name;
                }
                if !s.metadata.is_empty() {
                    m.metadata = Some(s.metadata);
                }
                by_id.insert(s.entry, s.name);
            }
        } else if rec.is_set_metadata()
            && let Ok(md) = rec.get_set_metadata_data()
            && let Some(name) = by_id.get(&md.entry)
            && let Some(m) = out.get_mut(name)
        {
            m.metadata = Some(md.metadata);
        }
    }
    // Pull a unit out of JSON metadata when present (AdvantageKit/Epilogue style).
    for m in out.values_mut() {
        if let Some(md) = &m.metadata
            && let Ok(serde_json::Value::Object(o)) = serde_json::from_str::<serde_json::Value>(md)
        {
            for k in ["unit", "units"] {
                if let Some(serde_json::Value::String(u)) = o.get(k) {
                    m.unit = Some(u.clone());
                }
            }
        }
    }
    Ok(out)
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

/// The top-level entry a (possibly flattened) column belongs to.
pub fn base_entry<'a>(col: &'a str, meta: &HashMap<String, EntryMeta>) -> &'a str {
    if meta.contains_key(col) {
        return col;
    }
    let mut s = col;
    while let Some(i) = s.rfind('.') {
        s = &s[..i];
        if meta.contains_key(s) {
            return s;
        }
    }
    col
}
