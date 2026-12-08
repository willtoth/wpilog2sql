mod common;

use std::process::Command;

fn run(args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_wpilog2sql")).args(args).output().unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn query(files: &[&std::path::Path], sql: &str) -> Vec<serde_json::Value> {
    let mut args: Vec<String> = vec!["query".into()];
    args.extend(files.iter().map(|f| f.to_string_lossy().into_owned()));
    args.extend(["-q".into(), sql.into()]);
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (code, out, err) = run(&a);
    assert_eq!(code, 0, "stderr: {err}");
    out.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[test]
fn samples_scalar_aggregate() {
    let f = common::sample_log("agg.wpilog", 0.0);
    let rows = query(&[&f], "SELECT max(value) AS mx, min(value) AS mn, count(*) AS n FROM samples WHERE name = '/Robot/Voltage'");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["mx"], 12.0);
    assert!((rows[0]["mn"].as_f64().unwrap() - 11.1).abs() < 1e-9);
    assert_eq!(rows[0]["n"], 10);
}

#[test]
fn struct_flattened_and_wide_quoted() {
    let f = common::sample_log("struct.wpilog", 0.0);
    let rows = query(&[&f], r#"SELECT t, "/Pose.x" AS x, "/Pose.y" AS y FROM wide WHERE "/Pose.x" IS NOT NULL ORDER BY t"#);
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[1]["x"], 2.0);
    assert_eq!(rows[1]["y"], -2.0);
    assert_eq!(rows[1]["t"], 1.20005);
}

#[test]
fn ffill_gives_latest_value() {
    let f = common::sample_log("ffill.wpilog", 0.0);
    let rows = query(&[&f], r#"SELECT "/Mode" AS mode, "/DS/Enabled" AS en FROM wide_ffill WHERE t = 1.7"#);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["mode"], "teleop");
    assert_eq!(rows[0]["en"], true);
}

#[test]
fn multi_file_union() {
    let a = common::sample_log("m1.wpilog", 0.0);
    let b = common::sample_log("m2.wpilog", -1.0);
    let rows = query(&[&a, &b], "SELECT file, min(value) AS mn FROM samples WHERE name = '/Robot/Voltage' GROUP BY file ORDER BY mn");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["file"], "m2.wpilog");
    let files = query(&[&a, &b], "SELECT file FROM files ORDER BY file");
    assert_eq!(files.len(), 2);
}

#[test]
fn entries_have_types_and_units() {
    let f = common::sample_log("entries.wpilog", 0.0);
    let rows = query(&[&f], "SELECT name, type, unit, count FROM entries ORDER BY name");
    let volt = rows.iter().find(|r| r["name"] == "/Robot/Voltage").unwrap();
    assert_eq!(volt["type"], "double");
    assert_eq!(volt["unit"], "volts");
    assert_eq!(volt["count"], 10);
    let px = rows.iter().find(|r| r["name"] == "/Pose.x").unwrap();
    assert_eq!(px["type"], "struct:Translation2d");
    assert!(!rows.iter().any(|r| r["name"].as_str().unwrap().contains(".schema")));
}

#[test]
fn arrays_and_strings_in_text() {
    let f = common::sample_log("text.wpilog", 0.0);
    let rows = query(&[&f], "SELECT name, text FROM samples WHERE name IN ('/Arr', '/Mode') ORDER BY t");
    assert_eq!(rows[0]["text"], "auto");
    assert!(rows.iter().any(|r| r["text"] == "[1.0,2.5]"));
}

#[test]
fn entry_filter_and_info() {
    let f = common::sample_log("info.wpilog", 0.0);
    let (code, out, _) = run(&["info", f.to_str().unwrap(), "-e", "/Robot/*"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let names: Vec<&str> = v["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["/Robot/Voltage"]);
}

#[test]
fn errors_and_exit_codes() {
    let f = common::sample_log("err.wpilog", 0.0);
    let (code, out, err) = run(&["query", f.to_str().unwrap(), "-q", "SELECT nope FROM samples"]);
    assert_eq!(code, 1);
    assert!(out.is_empty());
    assert!(err.starts_with("error:"));
    let (code, _, _) = run(&["query", f.to_str().unwrap()]);
    assert_eq!(code, 2);
    let (code, _, _) = run(&["query", "missing.wpilog", "-q", "SELECT 1"]);
    assert_eq!(code, 1);
}
