mod load;
mod output;
mod refs;
mod views;

use std::io::{BufWriter, Read, Write};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use polars::prelude::*;
use polars::sql::SQLContext;
use rayon::prelude::*;

use load::{EntryFilter, LoadedLog, Plan};
use output::Format;
use refs::{Refs, Selection};

const TABLES: &str = "\
TABLES (all files are loaded together; every table has a `file` column):
  files    (file, path, kind, start_s, end_s)
  entries  (file, name, type, unit, metadata, count, first_s, last_s, columns)
           `columns` lists the entry's column names in `wide` (struct fields
           are flattened, e.g. /Drive/Pose -> \"/Drive/Pose.translation.x\").
  samples  (file, t, ts_us, name, value, text)
           Long format: one row per logged value. Numbers and booleans (1/0)
           are in `value` (DOUBLE); strings in `text`; arrays and other
           non-scalar values as JSON in `text`.
  wide     (file, t, ts_us, \"<entry name>\", ...)
           One row per distinct timestamp per file, one column per entry.
           NULL where the entry was not logged at that timestamp.
  wide_ffill
           Same as `wide` but each entry forward-filled within its file
           (the latest known value at every timestamp).
  t is seconds (DOUBLE); ts_us is integer microseconds.
  Only the entries a query names are loaded, so `wide` rows are the
  timestamps of those entries. Pass --all to load every entry.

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

EXAMPLES:
  wpilog2sql info match.wpilog
  wpilog2sql query logs/ -q \"SELECT file, max(value) FROM samples WHERE name = '/PDP/Current' GROUP BY file\"
  wpilog2sql query a.wpilog -q \"SELECT t, \\\"/Drive/Pose.translation.x\\\" AS x FROM wide_ffill WHERE t BETWEEN 10 AND 12\"";

#[derive(Parser)]
#[command(
    name = "wpilog2sql",
    version,
    about = "Query WPILib .wpilog and CTRE .hoot logs with SQL; results print as JSON.",
    after_help = TABLES,
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Summarize files and entries (names, types, units, counts, time ranges) as JSON
    Info {
        #[command(flatten)]
        input: Input,
    },
    /// Run one SQL query over the loaded logs
    #[command(after_help = TABLES)]
    Query {
        #[command(flatten)]
        input: Input,
        /// SQL text, `@path.sql` to read from a file, or `-` for stdin
        #[arg(short = 'q', long = "sql", value_name = "SQL")]
        sql: String,
        /// Output format
        #[arg(short, long, value_enum, default_value_t = Format::Jsonl)]
        format: Format,
        /// Print at most N rows
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Load every entry, not just the ones the query names
        #[arg(long)]
        all: bool,
    },
}

#[derive(Args)]
struct Input {
    /// Log files, directories, or globs (.wpilog / .hoot)
    #[arg(required = true, value_name = "FILE")]
    files: Vec<String>,
    /// Only load entries whose name matches GLOB (repeatable)
    #[arg(short = 'e', long = "entry", value_name = "GLOB")]
    entry: Vec<String>,
    /// Skip entries whose name matches GLOB (repeatable)
    #[arg(short = 'x', long = "exclude", value_name = "GLOB")]
    exclude: Vec<String>,
}

fn load_all(input: &Input, plan: &Plan) -> Result<Vec<LoadedLog>> {
    let paths = load::expand_inputs(&input.files)?;
    let labels = load::labels(&paths);
    let filter = EntryFilter::new(&input.entry, &input.exclude)?;
    paths
        .par_iter()
        .zip(labels)
        .map(|(p, label)| load::load(p, label, &filter, plan))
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

fn info(logs: &[LoadedLog]) -> Result<serde_json::Value> {
    let mut files = views::files(logs)?;
    let mut entries = views::entries(logs)?;
    let rows = |df: &mut DataFrame| -> Result<serde_json::Value> {
        let mut buf = Vec::new();
        output::write(df, Format::Json, &mut buf)?;
        Ok(serde_json::from_slice(&buf)?)
    };
    Ok(serde_json::json!({
        "files": rows(&mut files)?,
        "tables": {
            "files": ["file", "path", "kind", "start_s", "end_s"],
            "entries": ["file", "name", "type", "unit", "metadata", "count", "first_s", "last_s", "columns"],
            "samples": ["file", "t", "ts_us", "name", "value", "text"],
            "wide": "file, t, ts_us, then one column per entry name",
            "wide_ffill": "same as wide, forward-filled per file",
        },
        "entries": rows(&mut entries)?,
    }))
}

fn run(cli: Cli) -> Result<()> {
    let stdout = std::io::stdout();
    let mut out = BufWriter::with_capacity(1 << 20, stdout.lock());
    match cli.cmd {
        Cmd::Info { input } => {
            let plan = Plan {
                data: false,
                select: &|_| Selection::All,
                hoot_stats: true,
            };
            let logs = load_all(&input, &plan)?;
            let v = info(&logs)?;
            serde_json::to_writer(&mut out, &v)?;
            out.write_all(b"\n")?;
        }
        Cmd::Query {
            input,
            sql,
            format,
            limit,
            all,
        } => {
            let sql = read_sql(&sql)?;
            let refs = Refs::parse(&sql);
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
                hoot_stats: refs.mentions("entries"),
            };
            let logs = load_all(&input, &plan)?;
            let mut ctx = context(&logs, &refs)?;
            let mut lf = ctx.execute(&sql)?;
            if let Some(n) = limit {
                lf = lf.limit(n as IdxSize);
            }
            let mut df = lf.collect()?;
            output::write(&mut df, format, &mut out)?;
        }
    }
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
