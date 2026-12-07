use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value};

use crate::event_serde::format_timestamp;
use crate::store::{JsonObject, StoreError, TelemetryRecord, TelemetrySink};
use crate::task::python_float_repr;

pub const DEFAULT_LOGS_ROOT: &str = ".flywheel/logs";

pub const RUNS_DIRNAME: &str = "runs";

pub const TRANSCRIPTS_DIRNAME: &str = "transcripts";

pub const PROJECT_MARKER_FILENAME: &str = "meta.json";

pub fn runs_dir_for_logs_root(logs_root: &Path) -> PathBuf {
    if let Some(project_dir) = logs_root.parent()
        && logs_root.file_name().is_some_and(|name| name == "logs")
        && project_dir.join(PROJECT_MARKER_FILENAME).is_file()
    {
        return project_dir.join(TRANSCRIPTS_DIRNAME);
    }
    logs_root.join(RUNS_DIRNAME)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("run_id {0:?} is not a valid file key")]
pub struct InvalidRunId(pub String);

pub fn validate_run_id(run_id: &str) -> Result<(), InvalidRunId> {
    if run_id.is_empty()
        || run_id.contains('/')
        || run_id.contains('\\')
        || run_id == "."
        || run_id == ".."
    {
        return Err(InvalidRunId(run_id.to_owned()));
    }
    Ok(())
}

#[derive(Debug)]
pub struct FileTelemetrySink {
    runs_dir: PathBuf,
    handles: Mutex<HashMap<String, File>>,
}

impl Default for FileTelemetrySink {
    fn default() -> Self {
        Self::new(DEFAULT_LOGS_ROOT)
    }
}

impl FileTelemetrySink {
    pub fn new(logs_root: impl AsRef<Path>) -> Self {
        Self {
            runs_dir: runs_dir_for_logs_root(logs_root.as_ref()),
            handles: Mutex::new(HashMap::new()),
        }
    }

    pub fn runs_dir(&self) -> &Path {
        &self.runs_dir
    }

    pub fn path_for(&self, run_id: &str) -> Result<PathBuf, InvalidRunId> {
        validate_run_id(run_id)?;
        Ok(self.runs_dir.join(format!("{run_id}.jsonl")))
    }

    pub fn close(&self) {
        let mut handles = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        handles.clear();
    }

    fn append_line(&self, run_id: &str, line: &[u8]) -> Result<(), StoreError> {
        let path = self.path_for(run_id).map_err(StoreError::backend)?;
        let mut handles = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        let handle = match handles.entry(run_id.to_owned()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                std::fs::create_dir_all(&self.runs_dir)?;
                let file = OpenOptions::new().append(true).create(true).open(&path)?;
                entry.insert(file)
            }
        };
        handle.write_all(line)?;
        handle.flush()?;
        Ok(())
    }
}

impl TelemetrySink for FileTelemetrySink {
    fn append_telemetry(&self, record: &TelemetryRecord) -> Result<(), StoreError> {
        let mut line = telemetry_line(record);
        line.push('\n');
        self.append_line(&record.run_id, line.as_bytes())
    }
}

impl Drop for FileTelemetrySink {
    fn drop(&mut self) {
        self.close();
    }
}

pub fn telemetry_record_to_json(record: &TelemetryRecord) -> JsonObject {
    let mut obj = Map::with_capacity(6);
    obj.insert("kind".to_owned(), Value::String(record.kind.clone()));
    obj.insert("ts".to_owned(), Value::String(format_timestamp(&record.ts)));
    obj.insert("run_id".to_owned(), Value::String(record.run_id.clone()));
    obj.insert(
        "attempt_number".to_owned(),
        record.attempt_number.map_or(Value::Null, Value::from),
    );
    obj.insert(
        "iteration_number".to_owned(),
        record.iteration_number.map_or(Value::Null, Value::from),
    );
    obj.insert("payload".to_owned(), Value::Object(record.payload.clone()));
    obj
}

pub fn telemetry_line(record: &TelemetryRecord) -> String {
    let style = &JsonStyle::SINK_LINE;
    let mut out = String::new();
    let field = |out: &mut String, key: &str| {
        out.push_str(if out.is_empty() {
            "{"
        } else {
            style.item_separator
        });
        write_python_string(key, style.ensure_ascii, out);
        out.push_str(style.key_separator);
    };
    let write_count = |out: &mut String, count: Option<u32>| match count {
        Some(n) => {
            let _ = write!(out, "{n}");
        }
        None => out.push_str("null"),
    };
    field(&mut out, "kind");
    write_python_string(&record.kind, style.ensure_ascii, &mut out);
    field(&mut out, "ts");
    write_python_string(&format_timestamp(&record.ts), style.ensure_ascii, &mut out);
    field(&mut out, "run_id");
    write_python_string(&record.run_id, style.ensure_ascii, &mut out);
    field(&mut out, "attempt_number");
    write_count(&mut out, record.attempt_number);
    field(&mut out, "iteration_number");
    write_count(&mut out, record.iteration_number);
    field(&mut out, "payload");
    write_object(&record.payload, style, &mut out);
    out.push('}');
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonStyle {
    pub item_separator: &'static str,
    pub key_separator: &'static str,
    pub ensure_ascii: bool,
    pub sort_keys: bool,
}

impl JsonStyle {
    pub const PYTHON_DEFAULT: JsonStyle = JsonStyle {
        item_separator: ", ",
        key_separator: ": ",
        ensure_ascii: true,
        sort_keys: false,
    };

    pub const SINK_LINE: JsonStyle = JsonStyle {
        ensure_ascii: false,
        ..JsonStyle::PYTHON_DEFAULT
    };

    pub const SORTED: JsonStyle = JsonStyle {
        sort_keys: true,
        ..JsonStyle::PYTHON_DEFAULT
    };

    pub const COMPACT_SORTED: JsonStyle = JsonStyle {
        item_separator: ",",
        key_separator: ":",
        ensure_ascii: true,
        sort_keys: true,
    };
}

impl Default for JsonStyle {
    fn default() -> Self {
        JsonStyle::PYTHON_DEFAULT
    }
}

pub fn python_json_dumps(value: &Value, style: &JsonStyle) -> String {
    let mut out = String::new();
    write_value(value, style, &mut out);
    out
}

fn write_value(value: &Value, style: &JsonStyle, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if n.is_f64() {
                out.push_str(&python_float_repr(n.as_f64().unwrap_or(0.0)));
            } else {
                let _ = write!(out, "{n}");
            }
        }
        Value::String(s) => write_python_string(s, style.ensure_ascii, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(style.item_separator);
                }
                write_value(item, style, out);
            }
            out.push(']');
        }
        Value::Object(obj) => write_object(obj, style, out),
    }
}

fn write_object(obj: &Map<String, Value>, style: &JsonStyle, out: &mut String) {
    let member = |i: usize, key: &str, item: &Value, out: &mut String| {
        if i > 0 {
            out.push_str(style.item_separator);
        }
        write_python_string(key, style.ensure_ascii, out);
        out.push_str(style.key_separator);
        write_value(item, style, out);
    };
    out.push('{');
    if style.sort_keys {
        let mut entries: Vec<(&String, &Value)> = obj.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (i, (key, item)) in entries.into_iter().enumerate() {
            member(i, key, item, out);
        }
    } else {
        for (i, (key, item)) in obj.iter().enumerate() {
            member(i, key, item, out);
        }
    }
    out.push('}');
}

fn write_python_string(s: &str, ensure_ascii: bool, out: &mut String) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let verbatim = match b {
            b'"' | b'\\' | 0x00..=0x1f => false,
            0x20..=0x7e => true,
            _ => !ensure_ascii,
        };
        if verbatim {
            i += 1;
            continue;
        }
        out.push_str(&s[start..i]);
        let Some(ch) = s[i..].chars().next() else {
            break;
        };
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\u{00}'..='\u{1f}' => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            _ => {
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
        i += ch.len_utf8();
        start = i;
    }
    out.push_str(&s[start..]);
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use serde_json::json;
    use std::sync::{Arc, Barrier};

    fn ts(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn record(run_id: &str, kind: &str, payload: Value) -> TelemetryRecord {
        let mut record = TelemetryRecord::new(run_id, ts("2026-06-11T12:00:00+00:00"), kind);
        record.payload = payload.as_object().unwrap().clone();
        record.attempt_number = Some(1);
        record.iteration_number = Some(1);
        record
    }

    fn lines(path: &Path) -> Vec<Value> {
        let raw = std::fs::read_to_string(path).unwrap();
        assert!(raw.ends_with('\n'));
        raw.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    const GOLDEN_LINE_1: &str = r#"{"kind": "message_turn", "ts": "2026-06-11T12:00:00+00:00", "run_id": "run-1", "attempt_number": 1, "iteration_number": 1, "payload": {"text": "hello"}}"#;
    const GOLDEN_LINE_2: &str = "{\"kind\": \"harness.iteration_start\", \"ts\": \"2026-06-11T12:00:01.123456+00:00\", \"run_id\": \"run-1\", \"attempt_number\": null, \"iteration_number\": null, \"payload\": {\"u\": \"\u{e9}\u{1F600} \\u0001\\t\\\"q\\\"\\\\ /\", \"f\": [1e+16, 1e-05, 2.5, 100.0, -0.0, 0.30000000000000004], \"i\": [0, -7, 9007199254740993], \"n\": null, \"b\": [true, false], \"nested\": {\"z\": {\"y\": []}, \"a\": {}}}}";
    const GOLDEN_LINE_3: &str = r#"{"kind": "domain.landed", "ts": "2026-06-11T12:00:00+00:00", "run_id": "run-1", "attempt_number": 2, "iteration_number": null, "payload": {"strategy": "merge"}}"#;

    fn golden_records() -> Vec<TelemetryRecord> {
        let mut second = TelemetryRecord::new(
            "run-1",
            ts("2026-06-11T12:00:01.123456+00:00"),
            "harness.iteration_start",
        );
        second.payload = json!({
            "u": "\u{e9}\u{1F600} \u{01}\t\"q\"\\ /",
            "f": [1e16, 1e-05, 2.5, 100.0, -0.0, 0.30000000000000004],
            "i": [0, -7, 9007199254740993u64],
            "n": null,
            "b": [true, false],
            "nested": {"z": {"y": []}, "a": {}},
        })
        .as_object()
        .unwrap()
        .clone();
        let mut third =
            TelemetryRecord::new("run-1", ts("2026-06-11T12:00:00+00:00"), "domain.landed");
        third.payload = json!({"strategy": "merge"}).as_object().unwrap().clone();
        third.attempt_number = Some(2);
        vec![
            record("run-1", "message_turn", json!({"text": "hello"})),
            second,
            third,
        ]
    }

    #[test]
    fn writer_output_matches_golden() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileTelemetrySink::new(dir.path());
        for record in golden_records() {
            sink.append_telemetry(&record).unwrap();
        }
        let written = std::fs::read_to_string(sink.path_for("run-1").unwrap()).unwrap();
        let expected = format!("{GOLDEN_LINE_1}\n{GOLDEN_LINE_2}\n{GOLDEN_LINE_3}\n");
        assert_eq!(written, expected);
    }

    #[test]
    fn golden_lines_parse_into_equal_records() {
        for (line, expected) in [GOLDEN_LINE_1, GOLDEN_LINE_2, GOLDEN_LINE_3]
            .into_iter()
            .zip(golden_records())
        {
            let parsed: TelemetryRecord = serde_json::from_str(line).unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(telemetry_line(&parsed), line);
        }
    }

    #[test]
    fn python_json_dumps_matches_cpython_styles() {
        let value = json!({"b": [1, 2.0, null, true, 1e-05], "a": {"z": "\u{e9}\u{7f}\u{01}\n\"/\\", "y": []}});
        assert_eq!(
            python_json_dumps(&value, &JsonStyle::PYTHON_DEFAULT),
            r#"{"b": [1, 2.0, null, true, 1e-05], "a": {"z": "\u00e9\u007f\u0001\n\"/\\", "y": []}}"#
        );
        assert_eq!(
            python_json_dumps(&value, &JsonStyle::SINK_LINE),
            "{\"b\": [1, 2.0, null, true, 1e-05], \"a\": {\"z\": \"\u{e9}\u{7f}\\u0001\\n\\\"/\\\\\", \"y\": []}}"
        );
        assert_eq!(
            python_json_dumps(&value, &JsonStyle::SORTED),
            r#"{"a": {"y": [], "z": "\u00e9\u007f\u0001\n\"/\\"}, "b": [1, 2.0, null, true, 1e-05]}"#
        );
        assert_eq!(
            python_json_dumps(&value, &JsonStyle::COMPACT_SORTED),
            crate::loaders::canonical_json(&value)
        );
        assert_eq!(
            python_json_dumps(&json!({"a": "\u{1F600}"}), &JsonStyle::PYTHON_DEFAULT),
            r#"{"a": "\ud83d\ude00"}"#
        );
        assert_eq!(JsonStyle::default(), JsonStyle::PYTHON_DEFAULT);
    }

    #[test]
    fn python_json_dumps_escapes_at_string_edges_and_between_verbatim_runs() {
        let value = json!({
            "s": "\"\"start\\\u{7f}\u{e9}\u{1F600}\u{0}\u{1f} end\n tail\u{1F600}",
            "e": "",
            "k\u{e9}\n": ["\u{7f}", "plain"],
        });
        assert_eq!(
            python_json_dumps(&value, &JsonStyle::PYTHON_DEFAULT),
            r#"{"s": "\"\"start\\\u007f\u00e9\ud83d\ude00\u0000\u001f end\n tail\ud83d\ude00", "e": "", "k\u00e9\n": ["\u007f", "plain"]}"#
        );
        assert_eq!(
            python_json_dumps(&value, &JsonStyle::SINK_LINE),
            "{\"s\": \"\\\"\\\"start\\\\\u{7f}\u{e9}\u{1F600}\\u0000\\u001f end\\n tail\u{1F600}\", \"e\": \"\", \"k\u{e9}\\n\": [\"\u{7f}\", \"plain\"]}"
        );
    }

    #[test]
    fn telemetry_line_equals_dumping_the_record_object() {
        let mut with_counts = record(
            "run-1",
            "message.assistant",
            json!({"text": "a \"quoted\"\nline \u{e9}\u{1F600}", "n": [1, 2.5, null], "o": {}}),
        );
        with_counts.attempt_number = Some(3);
        with_counts.iteration_number = Some(0);
        let mut empty = record("run-2", "k\u{e9}\t", json!({}));
        empty.ts = ts("2026-06-11T12:00:01.123456+00:00");
        for rec in [with_counts, empty] {
            assert_eq!(
                telemetry_line(&rec),
                python_json_dumps(
                    &Value::Object(telemetry_record_to_json(&rec)),
                    &JsonStyle::SINK_LINE
                )
            );
        }
    }

    #[test]
    fn default_logs_root_and_path_for() {
        let sink = FileTelemetrySink::default();
        assert_eq!(
            sink.path_for("run-x").unwrap(),
            PathBuf::from(".flywheel/logs/runs/run-x.jsonl")
        );
        assert_eq!(sink.runs_dir(), Path::new(".flywheel/logs/runs"));
    }

    #[test]
    fn append_writes_jsonl_under_runs_dir_in_emission_order() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileTelemetrySink::new(dir.path());
        for n in 0..50 {
            sink.append_telemetry(&record("run-1", "tick", json!({"n": n})))
                .unwrap();
        }
        let path = dir.path().join("runs").join("run-1.jsonl");
        assert!(path.is_file());
        let payloads: Vec<Value> = lines(&path)
            .into_iter()
            .map(|l| l["payload"].clone())
            .collect();
        assert_eq!(
            payloads,
            (0..50).map(|n| json!({"n": n})).collect::<Vec<_>>()
        );
        assert_eq!(
            lines(&path)[0],
            json!({"kind": "tick", "ts": "2026-06-11T12:00:00+00:00", "run_id": "run-1",
                   "attempt_number": 1, "iteration_number": 1, "payload": {"n": 0}})
        );
    }

    #[test]
    fn each_line_is_visible_before_append_returns_and_none_is_null() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileTelemetrySink::new(dir.path());
        let mut record = record("run-1", "message_turn", json!({"n": 0}));
        record.attempt_number = None;
        record.iteration_number = None;
        sink.append_telemetry(&record).unwrap();
        let line = &lines(&sink.path_for("run-1").unwrap())[0];
        assert_eq!(line["payload"], json!({"n": 0}));
        assert_eq!(line["attempt_number"], Value::Null);
        assert_eq!(line["iteration_number"], Value::Null);
    }

    #[test]
    fn new_sink_appends_and_close_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        {
            let sink = FileTelemetrySink::new(dir.path());
            sink.append_telemetry(&record("run-1", "k", json!({"n": 0})))
                .unwrap();
        }
        let sink = FileTelemetrySink::new(dir.path());
        sink.append_telemetry(&record("run-1", "k", json!({"n": 1})))
            .unwrap();
        sink.close();
        sink.close();
        sink.append_telemetry(&record("run-1", "k", json!({"n": 2})))
            .unwrap();
        sink.close();
        let payloads: Vec<Value> = lines(&sink.path_for("run-1").unwrap())
            .into_iter()
            .map(|l| l["payload"].clone())
            .collect();
        assert_eq!(
            payloads,
            vec![json!({"n": 0}), json!({"n": 1}), json!({"n": 2})]
        );
    }

    #[test]
    fn concurrent_runs_write_disjoint_files() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Arc::new(FileTelemetrySink::new(dir.path()));
        let threads: Vec<_> = ["run-a", "run-b"]
            .into_iter()
            .map(|run_id| {
                let sink = Arc::clone(&sink);
                std::thread::spawn(move || {
                    for n in 0..25 {
                        sink.append_telemetry(&record(run_id, "tick", json!({"n": n})))
                            .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        for run_id in ["run-a", "run-b"] {
            let lines = lines(&sink.path_for(run_id).unwrap());
            assert!(lines.iter().all(|l| l["run_id"] == run_id));
            let payloads: Vec<Value> = lines.into_iter().map(|l| l["payload"].clone()).collect();
            assert_eq!(
                payloads,
                (0..25).map(|n| json!({"n": n})).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn two_sinks_race_on_first_append_in_same_root() {
        let dir = tempfile::tempdir().unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let threads: Vec<_> = ["run-a", "run-b"]
            .into_iter()
            .map(|run_id| {
                let root = dir.path().to_path_buf();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let sink = FileTelemetrySink::new(&root);
                    barrier.wait();
                    sink.append_telemetry(&record(run_id, "k", json!({})))
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap().unwrap();
        }
        assert!(dir.path().join("runs/run-a.jsonl").is_file());
        assert!(dir.path().join("runs/run-b.jsonl").is_file());
    }

    #[test]
    fn unsafe_run_ids_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileTelemetrySink::new(dir.path());
        for bad in ["", ".", "..", "a/b", "a\\b", "../escape"] {
            assert_eq!(
                sink.path_for(bad).unwrap_err(),
                InvalidRunId(bad.to_owned())
            );
            let err = sink
                .append_telemetry(&record(bad, "k", json!({})))
                .unwrap_err();
            assert!(matches!(err, StoreError::Backend(_)));
            assert_eq!(
                err.to_string(),
                format!("store backend: run_id {bad:?} is not a valid file key")
            );
        }
        assert!(!dir.path().join("runs").exists());
    }
}
