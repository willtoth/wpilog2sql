#!/usr/bin/env python3
"""Benchmark runner: wpilog2json + jq vs wpilog2sql.

  python bench/run.py check  [--reps N] [--only 01,13] [--save-expected]
  python bench/run.py agent  --tool json|sql|both [--reps N] [--only ...] [--model M]
  python bench/run.py report [RESULTS_DIR]

`check` runs each task's reference commands for both tools, times them, and
compares the answers with each other and with bench/local/expected.json.
`agent` asks Claude Code (headless) each task's question with only one tool
on PATH and records correctness, tokens, cost, turns and tool calls.
Needs Python 3.11+ (tomllib); no third-party packages.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import random
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import tomllib
from pathlib import Path

BENCH = Path(__file__).resolve().parent
ROOT = BENCH.parent
LOCAL = BENCH / "local"
RESULTS = BENCH / "results"
TOOL_NAMES = {"json": "wpilog2json", "sql": "wpilog2sql"}
FILE_KINDS = {
    "akit": "AdvantageKit .wpilog log",
    "can": "CTRE .hoot log from the CANivore bus",
    "rio": "CTRE .hoot log from the roboRIO CAN bus",
}


# ---------------------------------------------------------------- config ---

def load_corpus() -> dict:
    path = LOCAL / "corpus.toml"
    if not path.exists():
        sys.exit(f"missing {path}; copy bench/corpus.example.toml there and edit it")
    cfg = tomllib.loads(path.read_text(encoding="utf-8"))
    for name in ("wpilog2json", "wpilog2sql", "jq"):
        p = Path(cfg["tools"][name])
        cfg["tools"][name] = str(p if p.is_absolute() else (ROOT / p).resolve())
        if not Path(cfg["tools"][name]).exists():
            sys.exit(f"tool not found: {cfg['tools'][name]}")
    return cfg


def load_tasks(only: str | None) -> list[dict]:
    tasks = []
    for f in sorted((BENCH / "tasks").glob("*.toml")):
        t = tomllib.loads(f.read_text(encoding="utf-8"))
        t["id"] = f.stem
        t.setdefault("rows", False)
        t.setdefault("ordered", False)
        t.setdefault("tol", 1e-9)
        tasks.append(t)
    if only:
        keys = [k.strip() for k in only.split(",")]
        tasks = [t for t in tasks if any(t["id"].startswith(k) for k in keys)]
    return tasks


def file_paths(cfg: dict, key: str) -> list[str]:
    v = cfg["files"][key]
    return [p.replace("\\", "/") for p in (v if isinstance(v, list) else [v])]


def shq(s: str) -> str:
    return "'" + s.replace("'", "'\\''") + "'"


def fill(cmd: str, cfg: dict) -> str:
    return re.sub(
        r"\{([a-z0-9_.]+)\}",
        lambda m: " ".join(shq(p) for p in file_paths(cfg, m.group(1)))
        if m.group(1) in cfg["files"] else m.group(0),
        cmd,
    )


def bash_exe(cfg: dict) -> str:
    for c in (cfg.get("bash"), r"C:\Program Files\Git\bin\bash.exe", shutil.which("bash")):
        if c and Path(c).exists():
            return c
    sys.exit("bash not found; set `bash = ...` in bench/local/corpus.toml")


# --------------------------------------------------------------- answers ---

def parse_output(text: str, rows: bool):
    """Command or agent output -> object (rows=False) or list of objects."""
    text = text.strip()
    if text.startswith("["):
        v = json.loads(text)
        return v if rows else (v[0] if len(v) == 1 else v)
    items = [json.loads(line) for line in text.splitlines() if line.strip()]
    if rows:
        return items
    if len(items) != 1:
        raise ValueError(f"expected one JSON object, got {len(items)}")
    return items[0]


def project(ans, task):
    keys = list(task["answer"])
    if task["rows"]:
        return [{k: r.get(k) for k in keys} for r in ans]
    return {k: ans.get(k) for k in keys}


def same_value(got, exp, kind: str, tol: float) -> bool:
    if exp is None or got is None:
        return got is None and exp is None
    if kind == "number":
        try:
            g, e = float(got), float(exp)
        except (TypeError, ValueError):
            return False
        return abs(g - e) <= max(tol, 1e-9 * abs(e))
    if kind == "bool":
        if isinstance(got, str):
            got = got.strip().lower() == "true"
        return bool(got) == bool(exp)
    if kind == "file":
        g, e = str(got).replace("\\", "/").lower(), str(exp).replace("\\", "/").lower()
        return g.rsplit("/", 1)[-1] == e.rsplit("/", 1)[-1] or e.rsplit("/", 1)[-1] in g
    return str(got).strip().lower() == str(exp).strip().lower()


def same_row(g: dict, e: dict, task) -> bool:
    return all(same_value(g.get(k), e.get(k), kind, task["tol"]) for k, kind in task["answer"].items())


def compare(got, exp, task) -> tuple[bool, str]:
    if not task["rows"]:
        bad = [k for k, kind in task["answer"].items()
               if not same_value(got.get(k), exp.get(k), kind, task["tol"])]
        return (not bad, "" if not bad else f"mismatch in {', '.join(bad)}")
    if len(got) != len(exp):
        return False, f"{len(got)} rows, expected {len(exp)}"
    if task["ordered"]:
        for i, (g, e) in enumerate(zip(got, exp)):
            if not same_row(g, e, task):
                return False, f"row {i} differs"
        return True, ""
    unused = list(got)
    for e in exp:
        match = next((g for g in unused if same_row(g, e, task)), None)
        if match is None:
            return False, f"missing row {e}"
        unused.remove(match)
    return True, ""


def load_expected() -> dict:
    p = LOCAL / "expected.json"
    return json.loads(p.read_text(encoding="utf-8")) if p.exists() else {}


# ----------------------------------------------------------------- check ---

def run_cmd(cmd: str, cfg: dict, env: dict) -> tuple[float, int, str, str]:
    start = time.perf_counter()
    p = subprocess.run([bash_exe(cfg), "-c", cmd], capture_output=True, env=env)
    secs = time.perf_counter() - start
    return secs, p.returncode, p.stdout.decode("utf-8", "replace"), p.stderr.decode("utf-8", "replace")


def cmd_check(args):
    cfg = load_corpus()
    tasks = load_tasks(args.only)
    expected = load_expected()
    env = dict(os.environ, MSYS_NO_PATHCONV="1")
    dirs = {str(Path(cfg["tools"][n]).parent) for n in ("wpilog2json", "wpilog2sql", "jq")}
    env["PATH"] = os.pathsep.join([*dirs, env["PATH"]])
    out_dir = RESULTS / f"{stamp()}-check"
    out_dir.mkdir(parents=True)
    results = []
    print(f"{'task':34} {'json s':>8} {'sql s':>8} {'json B':>8} {'sql B':>8}  agree  vs expected")
    for t in tasks:
        row = {"task": t["id"], "category": t["category"], "favors": t["favors"]}
        answers = {}
        for tool in ("json", "sql"):
            cmd = fill(t[tool], cfg)
            times, last = [], None
            for _ in range(args.reps):
                secs, code, out, err = run_cmd(cmd, cfg, env)
                times.append(secs)
                last = (code, out, err)
            code, out, err = last
            row[f"{tool}_s"] = statistics.median(times)
            row[f"{tool}_times"] = times
            row[f"{tool}_bytes"] = len(out.encode())
            try:
                if code != 0:
                    raise ValueError(f"exit {code}: {err.strip()[:200]}")
                answers[tool] = project(parse_output(out, t["rows"]), t)
            except Exception as e:  # noqa: BLE001
                answers[tool] = None
                row[f"{tool}_error"] = str(e)
        row["answers"] = answers
        agree = all(answers.values()) and compare(answers["json"], answers["sql"], t)[0]
        row["agree"] = agree
        exp = expected.get(t["id"])
        verdict = []
        for tool in ("json", "sql"):
            if exp is None or answers[tool] is None:
                ok = None
            else:
                ok = compare(answers[tool], exp, t)[0]
            row[f"{tool}_correct"] = ok
            verdict.append({True: "ok", False: "WRONG", None: "-"}[ok] if exp else "-")
        source = t.get("expected_from")
        if args.save_expected and (agree or (source and answers.get(source) is not None)):
            expected[t["id"]] = answers[source or "sql"]
        results.append(row)
        print(f"{t['id']:34} {row['json_s']:8.2f} {row['sql_s']:8.2f} {row['json_bytes']:8} "
              f"{row['sql_bytes']:8}  {'yes' if agree else 'NO ':5}  json {verdict[0]}, sql {verdict[1]}")
        for tool in ("json", "sql"):
            if f"{tool}_error" in row:
                print(f"    {tool} error: {row[tool + '_error']}")
        if not agree and all(answers.values()):
            print(f"    json: {json.dumps(answers['json'])[:300]}")
            print(f"    sql:  {json.dumps(answers['sql'])[:300]}")
    write_jsonl(out_dir / "results.jsonl", results)
    if args.save_expected:
        (LOCAL / "expected.json").write_text(json.dumps(expected, indent=1), encoding="utf-8")
        print(f"\nsaved {len(expected)} expected answers to {LOCAL / 'expected.json'}")
    total = {tool: sum(r[f"{tool}_s"] for r in results) for tool in ("json", "sql")}
    print(f"\ntotal median time: json {total['json']:.1f}s, sql {total['sql']:.1f}s")
    print(f"results: {out_dir}")


# ----------------------------------------------------------------- agent ---

def agent_prompt(t: dict, tool: str, cfg: dict) -> str:
    name = TOOL_NAMES[tool]
    lines = []
    for key in t["files"]:
        kind = FILE_KINDS.get(key.rsplit(".", 1)[-1], "AdvantageKit .wpilog logs, one per match")
        for p in file_paths(cfg, key):
            lines.append(f"- {p} ({kind})")
    fields = ", ".join(f'"{k}": <{v}>' for k, v in t["answer"].items())
    example = f"[{{{fields}}}, ...]" if t["rows"] else f"{{{fields}}}"
    return (
        f"You are analyzing FRC robot logs with the command-line tool `{name}`. "
        f"Run `{name} --help` to learn how to use it. `jq` and standard shell utilities are also available.\n\n"
        f"Log files:\n" + "\n".join(lines) + "\n\n"
        f"Question: {t['prompt']}\n\n"
        "Report numbers at full precision; do not round them.\n"
        "End your reply with a final line in exactly this form, containing valid JSON:\n"
        f"ANSWER: {example}\n"
    )


def agent_env(tool: str, cfg: dict, workdir: Path) -> dict:
    """PATH with only this condition's tool (+ jq) and the shell basics."""
    bin_dir = workdir / "bin"
    bin_dir.mkdir()
    exe = Path(cfg["tools"][TOOL_NAMES[tool]])
    shutil.copy2(exe, bin_dir / exe.name)
    shutil.copy2(cfg["tools"]["jq"], bin_dir / Path(cfg["tools"]["jq"]).name)
    if tool == "json":  # wpilog2json caches CTRE's owlet next to itself for .hoot
        for owlet in exe.parent.glob("owlet-*"):
            shutil.copy2(owlet, bin_dir / owlet.name)
    tool_dirs = {str(Path(cfg["tools"][n]).parent).lower() for n in ("wpilog2json", "wpilog2sql", "jq")}
    keep = [p for p in os.environ["PATH"].split(os.pathsep)
            if p and p.lower() not in tool_dirs and "python" not in p.lower()]
    return dict(os.environ, PATH=os.pathsep.join([str(bin_dir), *keep]), MSYS_NO_PATHCONV="1")


def summarize_stream(lines: list[str], tool: str) -> dict:
    m = {"tool_calls": 0, "failed_calls": 0, "tool_output_bytes": 0, "help_calls": 0,
         "commands": [], "result": None}
    for line in lines:
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        if ev.get("type") == "assistant":
            for c in ev.get("message", {}).get("content", []):
                if c.get("type") == "tool_use":
                    m["tool_calls"] += 1
                    cmd = str(c.get("input", {}).get("command", ""))
                    m["commands"].append(cmd)
                    m["help_calls"] += "--help" in cmd
        elif ev.get("type") == "user":
            content = ev.get("message", {}).get("content", [])
            for c in content if isinstance(content, list) else []:
                if c.get("type") == "tool_result":
                    body = c.get("content")
                    text = body if isinstance(body, str) else json.dumps(body)
                    m["tool_output_bytes"] += len(text.encode())
                    m["failed_calls"] += bool(c.get("is_error"))
        elif ev.get("type") == "result":
            m["result"] = ev
    cmds = " ".join(m["commands"])
    if tool == "sql":
        for table in ("samples", "wide_ffill", "entries", "files"):
            m[f"uses_{table}"] = len(re.findall(rf"\b{table}\b", cmds))
        m["uses_wide"] = len(re.findall(r"\bwide\b(?!_)", cmds))
    else:
        m["jq_calls"] = sum("jq" in c for c in m["commands"])
        m["read_without_jq"] = sum(" read " in f" {c} " and "jq" not in c for c in m["commands"])
    return m


def extract_answer(text: str, rows: bool):
    lines = [l for l in (text or "").splitlines() if l.strip().startswith("ANSWER:")]
    if not lines:
        raise ValueError("no ANSWER line")
    body = lines[-1].split("ANSWER:", 1)[1].strip().strip("`")
    return parse_output(body, rows)


def run_agent_once(t: dict, tool: str, cfg: dict, args, out_dir: Path, rep: int) -> dict:
    claude = shutil.which("claude")
    if not claude:
        sys.exit("claude not found on PATH")
    prompt = agent_prompt(t, tool, cfg)
    with tempfile.TemporaryDirectory(prefix="wpilog-bench-") as tmp:
        work = Path(tmp)
        env = agent_env(tool, cfg, work)
        (work / "run").mkdir()
        cmd = [claude, "-p", "--output-format", "stream-json", "--verbose",
               "--tools", "Bash", "--allowedTools", "Bash",
               "--strict-mcp-config", "--setting-sources", "project",
               "--no-session-persistence", "--max-turns", str(args.max_turns)]
        if args.model:
            cmd += ["--model", args.model]
        if args.budget_usd:
            cmd += ["--max-budget-usd", str(args.budget_usd)]
        start = time.perf_counter()
        try:
            p = subprocess.run(cmd, input=prompt.encode(), capture_output=True,
                               cwd=work / "run", env=env, timeout=args.timeout)
            stdout, timed_out = p.stdout.decode("utf-8", "replace"), False
        except subprocess.TimeoutExpired as e:
            stdout, timed_out = (e.stdout or b"").decode("utf-8", "replace"), True
        wall = time.perf_counter() - start
    lines = stdout.splitlines()
    tdir = out_dir / "transcripts"
    tdir.mkdir(exist_ok=True)
    (tdir / f"{t['id']}-{tool}-{rep}.jsonl").write_text(stdout, encoding="utf-8")
    m = summarize_stream(lines, tool)
    res = m.pop("result") or {}
    usage = res.get("usage", {})
    row = {
        "task": t["id"], "category": t["category"], "favors": t["favors"], "tool": tool, "rep": rep,
        "wall_s": wall, "timed_out": timed_out,
        "duration_api_s": (res.get("duration_api_ms") or 0) / 1000,
        "turns": res.get("num_turns"), "cost_usd": res.get("total_cost_usd"),
        "input_tokens": usage.get("input_tokens", 0),
        "cache_creation_tokens": usage.get("cache_creation_input_tokens", 0),
        "cache_read_tokens": usage.get("cache_read_input_tokens", 0),
        "output_tokens": usage.get("output_tokens", 0),
        "is_error": res.get("is_error", True), "stop": res.get("subtype"),
        **{k: v for k, v in m.items() if k != "commands"},
        "commands": m["commands"],
    }
    row["total_tokens"] = (row["input_tokens"] + row["cache_creation_tokens"]
                           + row["cache_read_tokens"] + row["output_tokens"])
    try:
        got = project(extract_answer(res.get("result", ""), t["rows"]), t)
        row["answer"] = got
        exp = load_expected().get(t["id"])
        row["correct"], row["reason"] = compare(got, exp, t) if exp is not None else (None, "no expected answer")
    except Exception as e:  # noqa: BLE001
        row["answer"], row["correct"], row["reason"] = None, False, f"answer: {e}"
    return row


def cmd_agent(args):
    cfg = load_corpus()
    tasks = load_tasks(args.only)
    if not load_expected():
        sys.exit("no bench/local/expected.json; run `check --save-expected` first")
    tools = ["json", "sql"] if args.tool == "both" else [args.tool]
    jobs = [(t, tool, rep) for t in tasks for tool in tools for rep in range(args.reps)]
    random.Random(args.seed).shuffle(jobs)
    out_dir = RESULTS / f"{stamp()}-agent"
    out_dir.mkdir(parents=True)
    (out_dir / "run.json").write_text(json.dumps({k: v for k, v in vars(args).items() if k != "fn"}, indent=1), encoding="utf-8")
    print(f"{len(jobs)} runs -> {out_dir}")
    with open(out_dir / "results.jsonl", "a", encoding="utf-8") as f:
        for i, (t, tool, rep) in enumerate(jobs, 1):
            row = run_agent_once(t, tool, cfg, args, out_dir, rep)
            f.write(json.dumps(row) + "\n")
            f.flush()
            mark = {True: "ok", False: "WRONG", None: "?"}[row["correct"]]
            print(f"[{i}/{len(jobs)}] {t['id']:34} {tool:4} {mark:5} {row['total_tokens']:>8} tok "
                  f"${row['cost_usd'] or 0:.3f} {row['turns']} turns {row['wall_s']:.0f}s  {row['reason']}")
    report(out_dir)


# ---------------------------------------------------------------- report ---

def report(out_dir: Path):
    rows = [json.loads(l) for l in (out_dir / "results.jsonl").read_text(encoding="utf-8").splitlines() if l]
    if not rows or "tool" not in rows[0]:
        print("report covers agent runs only")
        return

    def med(rs, k):
        vals = [r[k] for r in rs if r.get(k) is not None]
        return statistics.median(vals) if vals else float("nan")

    def acc(rs):
        scored = [r for r in rs if r.get("correct") is not None]
        return 100 * sum(r["correct"] for r in scored) / len(scored) if scored else float("nan")

    lines = ["| tool | runs | correct % | median tokens | median output tokens | median cost $ | median turns "
             "| median tool calls | failed calls | median tool output KB | median wall s |",
             "|---|---|---|---|---|---|---|---|---|---|---|"]
    for tool in ("json", "sql"):
        rs = [r for r in rows if r["tool"] == tool]
        if rs:
            lines.append(
                f"| {tool} | {len(rs)} | {acc(rs):.0f} | {med(rs, 'total_tokens'):.0f} | "
                f"{med(rs, 'output_tokens'):.0f} | {med(rs, 'cost_usd'):.3f} | {med(rs, 'turns'):.0f} | "
                f"{med(rs, 'tool_calls'):.0f} | {sum(r['failed_calls'] for r in rs)} | "
                f"{med(rs, 'tool_output_bytes') / 1024:.1f} | {med(rs, 'wall_s'):.0f} |")
    lines += ["", "| category | json correct % | sql correct % | json median tokens | sql median tokens |",
              "|---|---|---|---|---|"]
    for cat in sorted({r["category"] for r in rows}):
        j = [r for r in rows if r["category"] == cat and r["tool"] == "json"]
        s = [r for r in rows if r["category"] == cat and r["tool"] == "sql"]
        lines.append(f"| {cat} | {acc(j):.0f} | {acc(s):.0f} | {med(j, 'total_tokens'):.0f} | "
                     f"{med(s, 'total_tokens'):.0f} |")
    text = "\n".join(lines)
    (out_dir / "report.md").write_text(text + "\n", encoding="utf-8")
    print("\n" + text)


def cmd_report(args):
    if args.dir:
        out_dir = Path(args.dir)
    else:
        dirs = sorted(RESULTS.glob("*-agent"))
        if not dirs:
            sys.exit("no agent results yet")
        out_dir = dirs[-1]
    report(out_dir)


# ------------------------------------------------------------------ main ---

def stamp() -> str:
    return dt.datetime.now().strftime("%Y%m%d-%H%M%S")


def write_jsonl(path: Path, rows: list[dict]):
    path.write_text("".join(json.dumps(r) + "\n" for r in rows), encoding="utf-8")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("check", help="run reference commands for both tools")
    c.add_argument("--reps", type=int, default=3)
    c.add_argument("--only", help="comma-separated task id prefixes, e.g. 01,13")
    c.add_argument("--save-expected", action="store_true",
                   help="store answers where both tools agree in bench/local/expected.json")
    c.set_defaults(fn=cmd_check)
    a = sub.add_parser("agent", help="ask Claude Code each task with one tool")
    a.add_argument("--tool", choices=["json", "sql", "both"], default="both")
    a.add_argument("--reps", type=int, default=1)
    a.add_argument("--only")
    a.add_argument("--model", help="model for every run; pin it for comparable results")
    a.add_argument("--max-turns", type=int, default=30)
    a.add_argument("--budget-usd", type=float, help="per-run spending cap")
    a.add_argument("--timeout", type=int, default=900, help="seconds per run")
    a.add_argument("--seed", type=int, default=1, help="shuffle seed for run order")
    a.set_defaults(fn=cmd_agent)
    r = sub.add_parser("report", help="summarize an agent results directory")
    r.add_argument("dir", nargs="?")
    r.set_defaults(fn=cmd_report)
    args = ap.parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()
