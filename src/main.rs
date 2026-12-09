mod load;
mod output;
mod refs;
mod views;

use std::collections::BTreeMap;
use std::io::{BufWriter, Read, Write};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Parser;
use polars::prelude::*;
use polars::sql::SQLContext;
use rayon::prelude::*;

use load::{LoadedLog, Plan};
use output::Format;
use refs::{Refs, Selection};

const DEFAULT_LIMIT: usize = 1000;

const HELP: &str = "\
START HERE:
  wpilog2sql match.wpilog
      Prints an overview: files, tables, and entry names grouped by prefix.
  wpilog2sql match.wpilog -q \"SELECT name, type, count, columns FROM entries WHERE name ILIKE '%drive%'\"
      Finds entries. Then query their data with the tables below.

TABLES (all files are loaded together; every table has a `file` column):
  files    (file, path, kind, start_s, end_s)
  entries  (file, name, type, unit, metadata, count, first_s, last_s, columns)
           `columns` lists the entry's column names in `wide` (struct fields
           are flattened, e.g. /Drive/Pose -> \"/Drive/Pose.translation.x\").
  samples  (file, t, ts_us, name, value, text)
           One row per logged value. Numbers and booleans (1/0) are in
           `value`; strings in `text`; arrays and structs as JSON in `text`.
  wide     (file, t, ts_us, \"<entry name>\", ...)
           One row per timestamp per file, one column per entry.
           NULL where the entry was not logged at that timestamp.
  wide_ffill
           Same as `wide`, with each entry holding its last known value.
  t and *_s are seconds; ts_us is integer microseconds.

  Value of X at the moments Y was logged (sample-and-hold):
    SELECT s.t, s.value AS y, w.\"X\" FROM samples s
    JOIN wide_ffill w ON s.file = w.file AND s.ts_us = w.ts_us
    WHERE s.name = 'Y'

SQL NOTES (Polars SQL dialect):
  Quote entry names with double quotes: SELECT \"/Robot/Voltage\" FROM wide
  String literals use single quotes:    WHERE name = '/Robot/Voltage'
  Supports JOIN, GROUP BY, HAVING, window functions (OVER), CTEs (WITH),
  UNION, LIKE/ILIKE, regexp_like, CASE, median, quantile_cont, and the
  usual aggregates. Compare to a subquery with IN, not =:
    WHERE t IN (SELECT ...)
  Only entries named in the query are decoded, which keeps queries fast.

EXAMPLES:
  wpilog2sql logs/ -q \"SELECT file, max(value) AS peak FROM samples WHERE name = '/PDP/Current' GROUP BY file\"
  wpilog2sql a.wpilog -q \"SELECT t, \\\"/Drive/Pose.translation.x\\\" AS x FROM wide_ffill WHERE t BETWEEN 10 AND 12\"";

/// Query WPILib .wpilog and CTRE .hoot logs with SQL. Results print as JSON.
///
/// Without -q, prints an overview of the files and their entries.
#[derive(Parser)]
#[command(name = "wpilog2sql", version, after_help = HELP)]
struct Cli {
    /// Log files, directories, or globs (.wpilog / .hoot)
    #[arg(required = true, value_name = "FILE")]
    files: Vec<String>,
    /// SQL query. `@file.sql` reads it from a file, `-` from stdin
    #[arg(short = 'q', long = "sql", value_name = "SQL")]
    sql: Option<String>,
    /// Output format
    #[arg(short, long, value_enum, default_value_t = Format::Jsonl)]
    format: Format,
    /// Print at most N rows (0 = no limit)
    #[arg(long, value_name = "N", default_value_t = DEFAULT_LIMIT)]
    limit: usize,
    /// Decode every entry instead of only the ones the query names
    #[arg(long, hide = true)]
    all: bool,
}

fn load_all(files: &[String], plan: &Plan) -> Result<Vec<LoadedLog>> {
    let paths = load::expand_inputs(files)?;
    let labels = load::labels(&paths);
    paths
        .par_iter()
        .zip(labels)
        .map(|(p, label)| load::load(p, label, plan))
        .collect()
}

fn read_sql(arg: &str) -> Result<String> {
    if arg == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        Ok(s)
    } else if let Some(path) = arg.strip_prefix('@') {
        std::fs::read_to_string(path).with_context(|| format!("reading {path}"))
    } else {
        Ok(arg.to_string())
    }
}

/// Register only the tables the query mentions, so unused views cost nothing.
fn context(logs: &[LoadedLog], refs: &Refs) -> Result<SQLContext> {
    let mentions = |t: &str| refs.mentions(t);
    let ctx = SQLContext::new();
    if mentions("files") {
        ctx.register("files", views::files(logs)?.lazy());
    }
    if mentions("entries") {
        ctx.register("entries", views::entries(logs)?.lazy());
    }
    if mentions("samples") {
        ctx.register("samples", views::samples(logs, refs.needs_text())?.lazy());
    }
    if mentions("wide") || mentions("wide_ffill") {
        let wide = views::wide(logs)?;
        if mentions("wide_ffill") {
            ctx.register("wide_ffill", views::wide_ffill(wide.clone())?);
        }
        ctx.register("wide", wide);
    }
    Ok(ctx)
}

/// Prefix used to group entry names in the overview: `/Drive/...` -> `/Drive`,
/// `NT:/SmartDashboard/...` -> `NT:/SmartDashboard`, hoot `device_10_...` -> `device_10`.
fn group_of(name: &str) -> &str {
    if let Some(first) = name.find('/') {
        return match name[first + 1..].find('/') {
            Some(second) => &name[..first + 1 + second],
            None => name,
        };
    }
    if let Some(rest) = name.strip_prefix("device_")
        && let Some(end) = rest.find('_')
        && end > 0
        && rest[..end].bytes().all(|b| b.is_ascii_digit())
    {
        return &name[.."device_".len() + end];
    }
    name
}

fn overview(logs: &[LoadedLog]) -> Result<serde_json::Value> {
    let mut files = views::files(logs)?;
    let mut buf = Vec::new();
    output::write(&mut files, Format::Json, &mut buf)?;
    let files: serde_json::Value = serde_json::from_slice(&buf)?;

    let mut groups: BTreeMap<&str, std::collections::BTreeSet<&str>> = BTreeMap::new();
    for e in logs.iter().flat_map(|l| &l.entries) {
        groups.entry(group_of(&e.name)).or_default().insert(&e.name);
    }
    let total: usize = groups.values().map(|g| g.len()).sum();
    let groups: Vec<serde_json::Value> = groups
        .iter()
        .map(|(g, names)| serde_json::json!({"group": g, "entries": names.len()}))
        .collect();
    // Suggest searching the largest real prefix group, ending the pattern at the
    // separator so `/Drive/%` does not also match `/DriverStation/...`.
    let pattern = groups
        .iter()
        .filter(|g| g["entries"].as_u64().unwrap_or(0) > 1)
        .max_by_key(|g| g["entries"].as_u64().unwrap_or(0))
        .and_then(|g| g["group"].as_str())
        .map(|g| {
            if g.starts_with("device_") {
                format!("{g}_%")
            } else {
                format!("{g}/%")
            }
        })
        .unwrap_or_else(|| "%".to_string());
    Ok(serde_json::json!({
        "files": files,
        "entries": total,
        "groups": groups,
        "tables": {
            "files": ["file", "path", "kind", "start_s", "end_s"],
            "entries": ["file", "name", "type", "unit", "metadata", "count", "first_s", "last_s", "columns"],
            "samples": ["file", "t", "ts_us", "name", "value", "text"],
            "wide": "file, t, ts_us, then one column per entry",
            "wide_ffill": "same as wide, each entry holding its last known value",
        },
        "next": format!(
            "SELECT name, type, count, columns FROM entries WHERE name LIKE '{pattern}'"
        ),
    }))
}

fn run(cli: Cli) -> Result<()> {
    let stdout = std::io::stdout();
    let mut out = BufWriter::with_capacity(1 << 20, stdout.lock());
    let Some(sql) = &cli.sql else {
        let plan = Plan {
            data: false,
            select: &|_| Selection::All,
        };
        let logs = load_all(&cli.files, &plan)?;
        serde_json::to_writer(&mut out, &overview(&logs)?)?;
        out.write_all(b"\n")?;
        out.flush()?;
        return Ok(());
    };

    let sql = read_sql(sql)?;
    let refs = Refs::parse(&sql);
    let all = cli.all;
    let select = |names: &[&str]| {
        if all {
            Selection::All
        } else {
            refs.select(names)
        }
    };
    let plan = Plan {
        data: ["samples", "wide", "wide_ffill"]
            .iter()
            .any(|t| refs.mentions(t)),
        select: &select,
    };
    let logs = load_all(&cli.files, &plan)?;
    let mut ctx = context(&logs, &refs)?;
    let mut df = ctx.execute(&sql)?.collect()?;
    if cli.limit > 0 && df.height() > cli.limit {
        eprintln!(
            "note: {} rows, showing the first {}; use --limit N (0 for all)",
            df.height(),
            cli.limit
        );
        df = df.head(Some(cli.limit));
    }
    output::write(&mut df, cli.format, &mut out)?;
    out.flush()?;
    Ok(())
}

fn is_broken_pipe(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

fn main() -> ExitCode {
    let cli = Cli::parse(); // usage errors exit 2
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if is_broken_pipe(&e) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::group_of;

    #[test]
    fn groups() {
        assert_eq!(group_of("/Drive/Module0/Speed"), "/Drive");
        assert_eq!(group_of("/Timestamp"), "/Timestamp");
        assert_eq!(group_of("NT:/SmartDashboard/x"), "NT:/SmartDashboard");
        assert_eq!(group_of("device_10_supply_current"), "device_10");
        assert_eq!(group_of("device_x_y"), "device_x_y");
        assert_eq!(group_of("RobotEnable"), "RobotEnable");
    }
}
