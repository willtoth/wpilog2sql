# Benchmark results

Status as of 2026-12-08. The reference-command check is complete. The agent benchmark has had a two-run smoke test only, so there are no agent conclusions yet.

Machine: Intel Core i7-8700K, 32 GB RAM, Windows 11, Git Bash. Tools: wpilog2json 0.7.1 with CTRE owlet 26.3.0, jq 1.8.2, wpilog2sql at commit 64822e1.

Data: one elimination match (an AdvantageKit `.wpilog` of 106 MB and its CANivore `.hoot`) plus the AdvantageKit logs of five elimination matches for the multi-file tasks. The `.hoot` tasks use a different match's CANivore log (54 MB), because owlet cannot read the first one. Log values are not published here.

## Reference commands

Each task's hand-written reference command, run 3 times per tool. Times are medians and include process start-up. "Correct" means the answer matches `bench/local/expected.json` within the task's tolerance.

| Logs | Tasks | wpilog2json correct | wpilog2sql correct | wpilog2json total s | wpilog2sql total s |
|---|---|---|---|---|---|
| AdvantageKit .wpilog (01, 03-08, 10-26, 30) | 25 | 25/25 | 25/25 | 8.6 | 8.8 |
| CTRE .hoot (02, 09, 27-29) | 5 | 2/5 | 5/5 | 105.5 | 21.0 |
| All | 30 | 27/30 | 30/30 | 114.1 | 29.8 |

Per task:

| # | Task | Category | Favors | json s | sql s | json bytes | sql bytes | json correct | sql correct | Note |
|---|---|---|---|---|---|---|---|---|---|---|
| 01 | Find the supply-current entries | discovery | tie | 0.18 | 0.22 | 505 | 494 | yes | yes |  |
| 02 | List the TalonFX motors on the CANivore | discovery | tie | 10.83 | 0.97 | 176 | 160 | yes | yes |  |
| 03 | Log time range | discovery | tie | 0.16 | 0.21 | 41 | 40 | yes | yes |  |
| 04 | Robot pose at a time | point lookup | json | 0.17 | 0.34 | 48 | 47 | yes | yes |  |
| 05 | Robot mode at a time | point lookup | json | 0.18 | 0.33 | 36 | 35 | yes | yes |  |
| 06 | Min, max and mean of one entry | single-entry stats | json | 0.15 | 0.33 | 80 | 79 | yes | yes |  |
| 07 | Peak of one entry | single-entry stats | json | 0.19 | 0.33 | 29 | 28 | yes | yes |  |
| 08 | Top 3 motors by peak stator current | across entries | tie | 0.15 | 0.35 | 192 | 189 | yes | yes |  |
| 09 | Hottest motor on the CANivore | across entries | sql | 9.67 | 8.13 | 25 | 48 | no | yes | owlet stops early |
| 10 | Median battery voltage, ignoring zeros | aggregate | sql | 0.36 | 0.34 | 21 | 20 | yes | yes |  |
| 11 | 95th percentile loop time | aggregate | sql | 0.77 | 0.35 | 16 | 15 | yes | yes |  |
| 12 | Samples above a threshold | aggregate | sql | 0.19 | 0.37 | 14 | 13 | yes | yes |  |
| 13 | Peak drive current during autonomous | robot state | sql | 0.71 | 0.34 | 17 | 16 | yes | yes |  |
| 14 | Mean flywheel speed while at target | robot state | sql | 0.26 | 0.34 | 29 | 28 | yes | yes |  |
| 15 | Lowest voltage, disabled vs enabled | robot state | sql | 0.34 | 0.37 | 52 | 51 | yes | yes |  |
| 16 | First enable | event | tie | 0.18 | 0.35 | 18 | 17 | yes | yes |  |
| 17 | Number of enables | event | sql | 0.17 | 0.34 | 13 | 12 | yes | yes |  |
| 18 | Teleop start to first turret on-target | event | sql | 0.34 | 0.34 | 32 | 31 | yes | yes |  |
| 19 | Time below 9 V | duration | sql | 0.31 | 0.34 | 30 | 29 | yes | yes |  |
| 20 | Total time enabled | duration | sql | 0.32 | 0.34 | 24 | 23 | yes | yes |  |
| 21 | Battery voltage at peak flywheel current | two signals | sql | 0.42 | 0.40 | 49 | 48 | yes | yes |  |
| 22 | Lowest voltage while flywheel current is high | two signals | sql | 0.41 | 0.34 | 18 | 17 | yes | yes |  |
| 23 | Robot position when teleop started | two signals | sql | 0.38 | 0.39 | 49 | 48 | yes | yes |  |
| 24 | Match with the lowest battery voltage | multi-file | sql | 0.79 | 0.45 | 68 | 67 | yes | yes |  |
| 25 | Mean loop time per match | multi-file | sql | 0.54 | 0.42 | 396 | 392 | yes | yes |  |
| 26 | Motors over a supply-current limit | multi-file | sql | 0.50 | 0.45 | 517 | 512 | yes | yes |  |
| 27 | Peak supply current of one motor (hoot) | hoot | tie | 11.71 | 3.45 | 29 | 28 | yes | yes |  |
| 28 | Top 3 motors by supply current while enabled (hoot) | hoot | sql | 56.82 | 4.69 | 84 | 83 | no | yes | owlet stops early |
| 29 | Time a motor saw under 10 V (hoot) | hoot | sql | 16.52 | 3.79 | 30 | 31 | no | yes | owlet stops early |
| 30 | Largest gap in voltage logging while enabled | data quality | tie | 0.39 | 0.42 | 50 | 49 | yes | yes |  |

What this shows:

- **Single `.wpilog` files:** both tools take well under a second on every task. wpilog2json is faster on lookups and single-entry statistics (about 0.16 s vs 0.34 s). wpilog2sql is faster once a task reads several entries or needs a second pass (tasks 10, 11, 13 and 22).
- **Several files:** wpilog2sql reads them in parallel in one call. Tasks 24-26 take 0.42-0.45 s vs 0.50-0.79 s for a shell loop over wpilog2json.
- **`.hoot` files:** wpilog2json converts the file with owlet on every call, which takes 10-57 s per task. wpilog2sql decodes the needed signals directly in 1-8 s.
- **Output size:** within a few bytes, because both reference commands print the same answer. Output size will matter in the agent runs, where agents choose what to print.
- **Correctness:** the three wpilog2json misses (tasks 09, 28, 29) come from owlet, not jq. See the findings below.

## Agent runs

Smoke test only: one task (16, first enable), one run per tool, model `claude-sonnet-5-5`, Bash as the only tool.

| Task | Tool | Correct | Total tokens | Output tokens | Cost | Turns | Tool calls | Failed calls | Tool output KB | Wall s |
|---|---|---|---|---|---|---|---|---|---|---|
| 16-first-enable | json | yes | 28,217 | 553 | $0.032 | 4 | 3 | 0 | 5.0 | 10 |
| 16-first-enable | sql | yes | 20,383 | 395 | $0.024 | 3 | 2 | 0 | 3.0 | 10 |

One run per tool is not enough to compare. The planned full run is 30 tasks x 2 tools x 3 reps (180 runs).

## Findings so far

1. **owlet is unreliable on these logs.** It failed with "Could not read to end of input file" on 6 of 10 CANivore logs and 1 of 10 roboRIO logs from the elimination matches. On the CANivore log used for the `.hoot` tasks, it reported success but stopped at 456.6 s of a 584 s log, dropping the end of teleop. hoot-polars reads every one of these files. The `.hoot` category therefore measures each tool's decoder as well as its query interface.
2. **wpilog2sql runs out of memory on full `.hoot` loads.** A query that wpilog2sql cannot narrow to specific entries decodes every signal of a CANivore log into one table, which needed more than 12 GB for the 54 MB log. Applying a function to `name` anywhere in a query (even `split_part(name, ...)` in `SELECT`) currently triggers this. The reference queries avoid it; agents may not. This should be fixed before the full agent run.
3. **Polars SQL quirk:** `SELECT min(x) - key ... GROUP BY key` returns a list per group instead of a number. Task 18's first reference query hit this.
4. **Questions need exact definitions.** Ties (tasks 08 and 09) and the percentile method (task 11) are now stated in the prompts. Without that, both tools gave correct but different answers.

## Reproducing

```console
python bench/run.py check --reps 3 --save-expected
python bench/run.py agent --tool both --reps 3 --model claude-sonnet-5-5 --budget-usd 1
```

Raw results are in `bench/results/` (gitignored): `20261208-214817-check` for the check and `20261208-215546-agent` for the smoke test.
