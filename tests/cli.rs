mod common;

use std::process::Command;

fn run(args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_wpilog2sql"))
        .args(args)
        .output()
        .unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn query(files: &[&std::path::Path], sql: &str) -> Vec<serde_json::Value> {
    let mut args: Vec<String> = Vec::new();
    args.extend(files.iter().map(|f| f.to_string_lossy().into_owned()));
    args.extend(["-q".into(), sql.into()]);
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (code, out, err) = run(&a);
    assert_eq!(code, 0, "stderr: {err}");
    out.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn samples_scalar_aggregate() {
    let f = common::sample_log("agg.wpilog", 0.0);
    let rows = query(
        &[&f],
        "SELECT max(value) AS mx, min(value) AS mn, count(*) AS n FROM samples WHERE name = '/Robot/Voltage'",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["mx"], 12.0);
    assert!((rows[0]["mn"].as_f64().unwrap() - 11.1).abs() < 1e-9);
    assert_eq!(rows[0]["n"], 10);
}

#[test]
fn struct_flattened_and_wide_quoted() {
    let f = common::sample_log("struct.wpilog", 0.0);
    let rows = query(
        &[&f],
        r#"SELECT t, "/Pose.x" AS x, "/Pose.y" AS y FROM wide WHERE "/Pose.x" IS NOT NULL ORDER BY t"#,
    );
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[1]["x"], 2.0);
    assert_eq!(rows[1]["y"], -2.0);
    assert_eq!(rows[1]["t"], 1.20005);
}

#[test]
fn ffill_gives_latest_value() {
    let f = common::sample_log("ffill.wpilog", 0.0);
    let rows = query(
        &[&f],
        r#"SELECT "/Mode" AS mode, "/DS/Enabled" AS en FROM wide_ffill WHERE t = 1.7"#,
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["mode"], "teleop");
    assert_eq!(rows[0]["en"], true);
}

#[test]
fn multi_file_union() {
    let a = common::sample_log("m1.wpilog", 0.0);
    let b = common::sample_log("m2.wpilog", -1.0);
    let rows = query(
        &[&a, &b],
        "SELECT file, min(value) AS mn FROM samples WHERE name = '/Robot/Voltage' GROUP BY file ORDER BY mn",
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["file"], "m2.wpilog");
    let files = query(&[&a, &b], "SELECT file FROM files ORDER BY file");
    assert_eq!(files.len(), 2);
}

#[test]
fn entries_have_types_and_units() {
    let f = common::sample_log("entries.wpilog", 0.0);
    let rows = query(
        &[&f],
        "SELECT name, type, unit, count, columns FROM entries ORDER BY name",
    );
    let volt = rows.iter().find(|r| r["name"] == "/Robot/Voltage").unwrap();
    assert_eq!(volt["type"], "double");
    assert_eq!(volt["unit"], "volts");
    assert_eq!(volt["count"], 10);
    let pose = rows.iter().find(|r| r["name"] == "/Pose").unwrap();
    assert_eq!(pose["type"], "struct:Translation2d");
    assert_eq!(pose["count"], 5);
    assert!(
        !rows
            .iter()
            .any(|r| r["name"].as_str().unwrap().contains(".schema"))
    );
}

#[test]
fn arrays_and_strings_in_text() {
    let f = common::sample_log("text.wpilog", 0.0);
    let rows = query(
        &[&f],
        "SELECT name, text FROM samples WHERE name IN ('/Arr', '/Mode') ORDER BY t",
    );
    assert_eq!(rows[0]["text"], "auto");
    assert!(rows.iter().any(|r| r["text"] == "[1.0,2.5]"));
}

#[test]
fn overview_groups_entries() {
    let f = common::sample_log("overview.wpilog", 0.0);
    let (code, out, _) = run(&[f.to_str().unwrap()]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["entries"], 5);
    assert_eq!(v["files"][0]["kind"], "wpilog");
    let groups: Vec<(&str, u64)> = v["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["group"].as_str().unwrap(), g["entries"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        groups,
        [
            ("/Arr", 1),
            ("/DS", 1),
            ("/Mode", 1),
            ("/Pose", 1),
            ("/Robot", 1)
        ]
    );
    // The suggested next query runs.
    let next = v["next"].as_str().unwrap();
    let rows = query(&[&f], next);
    assert!(!rows.is_empty());
}

#[test]
fn default_row_cap_and_limit() {
    let mut l = common::Log::new();
    let id = l.start("/N", "int64", "");
    for i in 0..1500u64 {
        l.int(id, i + 1, i as i64);
    }
    let f = l.save("cap.wpilog");
    let f = f.to_str().unwrap();
    let (code, out, err) = run(&[f, "-q", "SELECT value FROM samples"]);
    assert_eq!(code, 0);
    assert_eq!(out.lines().count(), 1000);
    assert!(err.contains("1500 rows"), "{err}");
    let (_, out, err) = run(&[f, "--limit", "0", "-q", "SELECT value FROM samples"]);
    assert_eq!(out.lines().count(), 1500);
    assert!(err.is_empty());
    let (_, out, _) = run(&[f, "--limit", "3", "-q", "SELECT value FROM samples"]);
    assert_eq!(out.lines().count(), 3);
}

#[test]
fn errors_and_exit_codes() {
    let f = common::sample_log("err.wpilog", 0.0);
    let (code, out, err) = run(&[f.to_str().unwrap(), "-q", "SELECT nope FROM samples"]);
    assert_eq!(code, 1);
    assert!(out.is_empty());
    assert!(err.starts_with("error:"));
    let (code, _, _) = run(&[]);
    assert_eq!(code, 2);
    let (code, _, _) = run(&[f.to_str().unwrap(), "-e", "/x"]);
    assert_eq!(code, 2);
    let (code, _, _) = run(&["missing.wpilog", "-q", "SELECT 1"]);
    assert_eq!(code, 1);
}

fn query_args(args: &[&str]) -> Vec<serde_json::Value> {
    let (code, out, err) = run(args);
    assert_eq!(code, 0, "stderr: {err}");
    out.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn entries_columns_list_flattened_struct_fields() {
    let f = common::sample_log("cols.wpilog", 0.0);
    let rows = query(
        &[&f],
        "SELECT name, columns FROM entries WHERE name IN ('/Pose', '/Robot/Voltage') ORDER BY name",
    );
    assert_eq!(
        rows[0]["columns"],
        serde_json::json!(["/Pose.x", "/Pose.y"])
    );
    assert_eq!(rows[1]["columns"], serde_json::json!(["/Robot/Voltage"]));
}

/// Pruned loading must give the same answers as loading everything.
#[test]
fn pruned_matches_all() {
    let f = common::sample_log("prune.wpilog", 0.0);
    let f = f.to_str().unwrap();
    for sql in [
        "SELECT name, max(value) mx FROM samples WHERE name LIKE '%Volt%' GROUP BY name",
        r#"SELECT max(s.value) v FROM samples s JOIN wide_ffill w ON s.file = w.file AND s.ts_us = w.ts_us WHERE s.name = '/Robot/Voltage' AND w."/DS/Enabled""#,
        r#"SELECT "/Pose.x" x FROM wide_ffill WHERE t IN (SELECT t FROM samples WHERE name = '/Robot/Voltage') ORDER BY t"#,
        "SELECT name, count(*) n FROM samples WHERE name != '/Mode' GROUP BY name ORDER BY name",
        "SELECT count(*) n FROM samples",
        r#"SELECT count(*) n, max("/Mode") m FROM wide_ffill WHERE t = 1.7"#,
        r#"SELECT count(*) n FROM wide WHERE "/Robot/Voltage" IS NULL"#,
    ] {
        let pruned = query_args(&[f, "-q", sql]);
        let all = query_args(&[f, "--all", "-q", sql]);
        assert_eq!(pruned, all, "query: {sql}");
    }
}

#[test]
fn non_finite_values_are_null() {
    let mut l = common::Log::new();
    let id = l.start("/X", "double", "");
    l.double(id, 1, 1.0);
    l.double(id, 2, f64::NAN);
    l.double(id, 3, f64::INFINITY);
    l.double(id, 4, 3.0);
    let f = l.save("nan.wpilog");
    let rows = query(
        &[&f],
        "SELECT count(value) n, avg(value) mean, max(value) mx FROM samples WHERE name = '/X'",
    );
    assert_eq!(rows[0], serde_json::json!({"n": 2, "mean": 2.0, "mx": 3.0}));
}

#[test]
fn files_and_info_span_whole_log() {
    let f = common::sample_log("span.wpilog", 0.0);
    let rows = query(&[&f], "SELECT start_s, end_s FROM files");
    assert_eq!(rows[0]["start_s"], 1.0);
    assert_eq!(rows[0]["end_s"], 1.9);
}

/// Hoot entry stats come from the schema pass; they must agree with decoded data.
#[test]
fn hoot_entry_stats_match_samples() {
    let f = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/synthetic-two-double.hoot");
    let f = f.to_str().unwrap();
    let entries = query_args(&[
        f,
        "-q",
        "SELECT name, count, first_s, last_s FROM entries ORDER BY name",
    ]);
    let samples = query_args(&[
        f,
        "--all",
        "-q",
        "SELECT name, count(*) count, min(t) first_s, max(t) last_s FROM samples GROUP BY name ORDER BY name",
    ]);
    assert!(!entries.is_empty());
    assert_eq!(entries, samples);
}
