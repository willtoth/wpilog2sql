# Benchmark: wpilog2json + jq vs wpilog2sql

Thirty questions about real robot logs, each answered two ways: with [wpilog2json](https://github.com/tervay/wpilog2json) and `jq`, and with `wpilog2sql`. The runner measures command speed, and it can hand each question to Claude Code to measure correctness, tokens, cost and turns when an agent has to work the answer out itself.

## Layout

```
bench/
  tasks/NN-name.toml     one question per file
  run.py                 runner (Python 3.11+, no packages)
  corpus.example.toml    template for bench/local/corpus.toml
  local/                 gitignored: your log paths, tools, expected answers
  results/               gitignored: one folder per run
```

Log paths and expected answers stay in `bench/local/` because they come from real team logs.

## Task file

```toml
title = "Peak drive current during autonomous"
category = "robot state"          # used to group results
favors = "sql"                    # which approach we expect to do better: json, sql or tie
files = ["e11.akit"]              # keys from bench/local/corpus.toml
prompt = "What was the peak drive current of swerve module 2 ... while the robot was enabled in autonomous?"
answer = { amps = "number" }      # fields: number, string, bool, or file (compared by file name)
rows = false                      # true when the answer is a list of objects
ordered = false                   # for rows: does order matter?
tol = 0.01                        # absolute tolerance for numbers
json = '''<bash command using wpilog2json and jq>'''
sql  = '''<bash command using wpilog2sql>'''
```

`{e11.akit}` in a command is replaced with the quoted path. A list key such as `{elims}` becomes several quoted paths. Both reference commands must print the answer fields as JSON: one object, or one object per line when `rows = true`.

## Setup

1. `cargo build --release`
2. Download the [wpilog2json](https://github.com/tervay/wpilog2json/releases) and [jq](https://github.com/jqlang/jq/releases) binaries.
3. `cp bench/corpus.example.toml bench/local/corpus.toml` and fill in the tool and log paths.
4. Record the expected answers:

```console
python bench/run.py check --save-expected
```

`check` runs both reference commands for every task (3 times by default) and prints the median time, output size, and whether the two tools agree. With `--save-expected`, answers the tools agree on are saved to `bench/local/expected.json`. Tasks marked `expected_from = "sql"` save the wpilog2sql answer instead (see the notes below).

## Agent runs

```console
python bench/run.py agent --tool both --reps 3 --model claude-sonnet-5-5 --budget-usd 1
python bench/run.py agent --only 13,21 --tool sql          # a subset
python bench/run.py report                                  # summarize the latest run
```

Each run starts `claude -p` in an empty temporary folder:

- The only tool is Bash (`--tools Bash`). MCP servers and user settings are off.
- `PATH` has one of `wpilog2json` or `wpilog2sql`, plus `jq` and the usual shell utilities. Python is removed.
- The prompt is the same for both tools: the tool name, the log files, the question, and a request to finish with `ANSWER: {...}` in the task's answer format.
- Runs are shuffled. Pass `--seed` to change the order.

Results go to `bench/results/<time>-agent/`: `results.jsonl` with one line per run, `transcripts/` with the full stream-json output, and `report.md`.

| Metric | Source |
|---|---|
| correct | `ANSWER` line compared with `expected.json` |
| tokens (input, cache read/write, output), cost, turns | final stream-json `result` event |
| tool calls, failed calls, tool output bytes | tool_use and tool_result events |
| `--help` calls, tables used (sql), `jq` calls and raw `read` calls (json) | the commands the agent ran |
| wall time | measured by the runner |

The model choice matters most for cost. Pin it with `--model` so runs are comparable.

## Tasks

| # | Category | Favors | Question |
|---|---|---|---|
| 01-03 | discovery | tie | supply-current entries, CANivore motor IDs, log time range |
| 04-05 | point lookup | json | pose at a time, robot mode at a time |
| 06-07 | single-entry stats | json | min/max/mean of one entry, peak of one entry |
| 08-09 | across entries | tie/sql | top 3 stator currents, hottest motor |
| 10-12 | aggregate | sql | median, 95th percentile, count above a threshold |
| 13-15 | robot state | sql | value during auto, while at target, disabled vs enabled |
| 16-18 | event | tie/sql | first enable, number of enables, teleop start to first on-target |
| 19-20 | duration | sql | time below 9 V, total time enabled |
| 21-23 | two signals | sql | voltage at peak current, voltage under load, pose at teleop start |
| 24-26 | multi-file | sql | lowest voltage across 5 matches, loop time per match, motors over a limit |
| 27-29 | hoot | tie/sql | peak current, top motors while enabled, time below 10 V |
| 30 | data quality | tie | longest gap in voltage logging while enabled |

## Notes from building it

- **owlet failures.** wpilog2json converts `.hoot` files with CTRE's owlet. In these logs owlet failed outright on 6 of 10 CANivore logs and 1 of 10 roboRIO logs ("Could not read to end of input file"). On the E13 CANivore log it reported success but stopped at 456.6 s of a 584 s log. hoot-polars reads all of them. Tasks 09, 28 and 29 use that log, so their expected answers come from wpilog2sql and wpilog2json's reference answers differ. Treat the hoot category as a test of the whole tool, decoder included.
- **Full loads of `.hoot` files run out of memory.** A query that wpilog2sql cannot narrow to specific entries decodes every signal into one table. For a 54 MB CANivore log that needs more than 12 GB. Applying a function to `name` anywhere in the query, even in `SELECT`, currently causes a full load. The reference queries avoid this; an agent may not.
- **Tie-breaking and percentile definitions are stated in the prompts** (tasks 08, 09 and 11) so each question has one correct answer.
- **Command timing** on E11 (median of 3): the AdvantageKit tasks take 0.15 to 0.8 s with either tool. The hoot tasks take 10 to 57 s with wpilog2json (owlet conversion on every call) and 1 to 8 s with wpilog2sql.
