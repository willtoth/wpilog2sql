# wpilog2sql

`wpilog2sql` runs SQL queries over WPILib `.wpilog` and CTRE `.hoot` robot logs and prints the result as JSON.

It reads any number of log files into memory, exposes them as tables, and runs the query with [Polars SQL](https://docs.pola.rs/api/python/stable/reference/sql/). Only the entries a query names are decoded, so most queries on a 50 MB match log finish in about 0.3 s.

```console
$ wpilog2sql match.wpilog -q "SELECT min(t) AS t FROM samples WHERE name = '/DriverStation/Enabled' AND value = 1"
{"t":101.823556}
```

It is a SQL counterpart to [wpilog2json](https://github.com/tervay/wpilog2json), which prints records as JSON for `jq`.

## Install

With Rust 1.96 or later:

```console
cargo install --git https://github.com/willtoth/wpilog2sql
```

This builds the binary and puts it in `~/.cargo/bin`.

## Usage

```
wpilog2sql FILE...                                    print an overview
wpilog2sql FILE... -q SQL [-f FORMAT] [--limit N]     run a query
```

`FILE` can be a log file, a directory (searched recursively), or a glob. All files are loaded together, and every table has a `file` column.

| Option | Description |
|---|---|
| `-q, --sql SQL` | Query text. `@query.sql` reads it from a file, `-` reads stdin. |
| `-f, --format` | `jsonl` (default, one object per row), `json` (one array), `csv`, or `table`. |
| `--limit N` | Print at most N rows. The default is 1000; `0` prints everything. When rows are cut, a note goes to stderr. |

Exit status is 0 on success, 1 on a runtime error (bad SQL, unreadable file), and 2 on a usage error. Errors go to stderr as one `error: ...` line, and nothing is written to stdout.

### 1. Get an overview

Run it with no query to see the files, the tables, and how many entries share each name prefix:

```console
$ wpilog2sql match.wpilog
{"files":[{"file":"match.wpilog","path":"logs/match.wpilog","kind":"wpilog","start_s":3.18139,"end_s":325.77893}],
 "entries":611,
 "groups":[{"group":"/Drive","entries":65},{"group":"/DriverStation","entries":61},{"group":"/Flywheels","entries":18}, ...],
 "tables":{...},
 "next":"SELECT name, type, count, columns FROM entries WHERE name LIKE '/NetworkInputs/%'"}
```

The overview stays small however many entries a log has. Use the `entries` table to list them.

### 2. Find entries

```console
$ wpilog2sql match.wpilog -q "SELECT name, type, count, columns FROM entries WHERE name ILIKE '%odometry/robot'"
{"name":"/RealOutputs/Odometry/Robot","type":"struct:Pose2d","count":9854,
 "columns":["/RealOutputs/Odometry/Robot.translation.x","/RealOutputs/Odometry/Robot.translation.y","/RealOutputs/Odometry/Robot.rotation.value"]}
```

`columns` gives the column names to use in the `wide` tables.

### 3. Query the data

See the tables and examples below.

## Tables

| Table | Columns | One row per |
|---|---|---|
| `files` | `file, path, kind, start_s, end_s` | log file |
| `entries` | `file, name, type, unit, metadata, count, first_s, last_s, columns` | entry with data |
| `samples` | `file, t, ts_us, name, value, text` | logged value |
| `wide` | `file, t, ts_us, "<entry>", ...` | timestamp, with one column per entry |
| `wide_ffill` | same as `wide` | timestamp, with each entry holding its last known value |

- `t` and `*_s` are seconds. `ts_us` is integer microseconds.
- In `samples`, numbers go in `value` and strings in `text`. Booleans appear in both (`1`/`0` and `"true"`/`"false"`). Arrays and structs are JSON text in `text`. NaN and infinity become NULL.
- In `wide`, a struct entry becomes one column per field, such as `"/Drive/Pose.translation.x"`. A cell is NULL when the entry was not logged at that timestamp.

## Example queries

Quote entry names with double quotes and string values with single quotes.

Peak supply current per motor across a folder of matches (entry names depend on your robot code):

```sql
SELECT file, name, max(value) AS peak
FROM samples
WHERE name LIKE '%CurrentSupplyAmps'
GROUP BY file, name
ORDER BY peak DESC
LIMIT 5
```

Robot pose at t = 60 s:

```sql
SELECT t, "/RealOutputs/Odometry/Robot.translation.x" AS x, "/RealOutputs/Odometry/Robot.translation.y" AS y
FROM wide_ffill
WHERE t <= 60
ORDER BY t DESC
LIMIT 1
```

Highest flywheel current while enabled in teleop. Join `samples` (the actual readings) to `wide_ffill` (the robot state at that moment):

```sql
SELECT max(s.value) AS amps
FROM samples s
JOIN wide_ffill w ON s.file = w.file AND s.ts_us = w.ts_us
WHERE s.name = '/Flywheels/CurrentStatorAmps'
  AND w."/DriverStation/Enabled" AND NOT w."/DriverStation/Autonomous"
```

Seconds the battery spent below 8 V, holding each reading until the next. Zero readings are skipped because the power distribution hub logs 0 V before it starts reporting:

```sql
SELECT sum(dt) AS seconds
FROM (SELECT value, lead(t) OVER (ORDER BY t) - t AS dt
      FROM samples WHERE name = '/PowerDistribution/Voltage')
WHERE value > 0 AND value < 8
```

### SQL notes

- Compare against a subquery with `IN`, not `=`: `WHERE t IN (SELECT ...)`.
- Name aggregate columns with `AS`. An unnamed `count(*)` comes out as `len`.
- Filter entries in SQL with `WHERE name LIKE ...` or `ILIKE ...`. There are no command-line filters.

## How loading works

1. A quick pass over each file reads the entry list, types, counts, and time ranges. The overview and queries that use only `files` or `entries` stop here.
2. The query text is scanned for quoted entry names, string literals, and `LIKE` patterns. Only matching entries are decoded.
3. Everything is decoded when the query could need entries it doesn't name. That happens with `!=`, `NOT LIKE`, `NOT IN`, a function applied to `name`, `SELECT *`, or no recognizable entry names. These queries return the same results, but take about 1.3 s on a 50 MB log instead of about 0.3 s.

Decoded `.wpilog` tables keep one row for every timestamp in the file, so the result never depends on which entries were decoded.

## Limitations

- `.hoot` decoding uses [hoot-polars](https://github.com/willtoth/hoot-polars), which supports HOOT compliancy 19 and decodes TalonFX (firmware 26) and custom signals only. CANcoder, Pigeon 2, and Pro differential signals are not decoded. Signal names are `device_<id>_<signal>`, such as `device_10_supply_current`, not CTRE's `Phoenix6/TalonFX-10/SupplyCurrent`.
- For `.hoot` files, `wide` has rows only at the timestamps of the signals that were decoded.
- `metadata` is the raw string from the log. `unit` is filled in only when the metadata is JSON with a `unit` or `units` key.

## Development

```console
cargo test
```

Tests write small synthetic `.wpilog` files at run time and use a synthetic `.hoot` fixture from hoot-polars. `.wpilog` parsing comes from [wpilog-polars](https://github.com/willtoth/wpilog-polars).

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
