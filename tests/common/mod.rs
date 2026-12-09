//! Minimal WPILog v1.0 writer for building test fixtures.
#![allow(dead_code)]

use std::path::PathBuf;

pub struct Log {
    buf: Vec<u8>,
    next: u32,
}

fn lp(s: &[u8]) -> Vec<u8> {
    let mut v = (s.len() as u32).to_le_bytes().to_vec();
    v.extend_from_slice(s);
    v
}

impl Log {
    pub fn new() -> Self {
        let mut buf = b"WPILOG".to_vec();
        buf.extend_from_slice(&0x0100u16.to_le_bytes());
        buf.extend(lp(b""));
        Self { buf, next: 1 }
    }

    /// Record with full-width (4/4/8 byte) header fields.
    pub fn record(&mut self, entry: u32, us: u64, data: &[u8]) {
        self.buf.push(0b0111_1111);
        self.buf.extend_from_slice(&entry.to_le_bytes());
        self.buf
            .extend_from_slice(&(data.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(&us.to_le_bytes());
        self.buf.extend_from_slice(data);
    }

    pub fn start(&mut self, name: &str, ty: &str, meta: &str) -> u32 {
        let id = self.next;
        self.next += 1;
        let mut d = vec![0u8];
        d.extend_from_slice(&id.to_le_bytes());
        for s in [name, ty, meta] {
            d.extend(lp(s.as_bytes()));
        }
        self.record(0, 0, &d);
        id
    }

    pub fn double(&mut self, id: u32, us: u64, v: f64) {
        self.record(id, us, &v.to_le_bytes());
    }
    pub fn int(&mut self, id: u32, us: u64, v: i64) {
        self.record(id, us, &v.to_le_bytes());
    }
    pub fn boolean(&mut self, id: u32, us: u64, v: bool) {
        self.record(id, us, &[v as u8]);
    }
    pub fn string(&mut self, id: u32, us: u64, v: &str) {
        self.record(id, us, v.as_bytes());
    }
    pub fn doubles(&mut self, id: u32, us: u64, v: &[f64]) {
        let d: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
        self.record(id, us, &d);
    }

    pub fn save(&self, name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let p = dir.join(name);
        std::fs::write(&p, &self.buf).unwrap();
        p
    }
}

/// A small "match": voltage, enabled flag, mode string, array, struct pose.
pub fn sample_log(name: &str, volt_offset: f64) -> PathBuf {
    let mut l = Log::new();
    let schema = l.start("/.schema/struct:Translation2d", "structschema", "");
    l.string(schema, 1, "double x;double y");
    let volt = l.start("/Robot/Voltage", "double", r#"{"unit":"volts"}"#);
    let en = l.start("/DS/Enabled", "boolean", "");
    let mode = l.start("/Mode", "string", "");
    let arr = l.start("/Arr", "double[]", "");
    let pose = l.start("/Pose", "struct:Translation2d", "");
    for i in 0..10u64 {
        let t = 1_000_000 + i * 100_000; // 1.0 .. 1.9 s
        l.double(volt, t, 12.0 + volt_offset - i as f64 * 0.1);
        if i % 3 == 0 {
            l.boolean(en, t, i >= 3);
        }
        if i == 0 || i == 5 {
            l.string(mode, t, if i == 0 { "auto" } else { "teleop" });
        }
        if i == 2 {
            l.doubles(arr, t, &[1.0, 2.5]);
        }
        if i % 2 == 0 {
            let mut d = (i as f64).to_le_bytes().to_vec();
            d.extend_from_slice(&(-(i as f64)).to_le_bytes());
            l.record(pose, t + 50, &d);
        }
    }
    l.save(name)
}
