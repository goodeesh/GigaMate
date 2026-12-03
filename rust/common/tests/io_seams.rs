//! Integration tests for `gigamate_common` I/O seams (zero external crates).
//!
//! Covers:
//! - Concurrent `config_store::update_config_at` under `flock(2)` contention
//! - `config_store::load_config_at` `.bak` recovery on truncated/corrupted primary
//! - `inotify::InotifyWatcher` detection of `ac-event` writes & `config.json` atomic rename
//! - `wake_pipe::WakePipe` multi-wake coalescing & non-blocking drain
//! - `json::JsonValue` round-trip parsing/rendering of nested structures & escapes

use std::fs;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use gigamate_common::config_store::{load_config_at, update_config_at};
use gigamate_common::inotify::InotifyWatcher;
use gigamate_common::json::JsonValue;
use gigamate_common::wake_pipe::WakePipe;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "gigamate-io-seams-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const POLLIN: i16 = 0x001;

extern "C" {
    fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
}

fn is_readable(fd: RawFd) -> bool {
    let mut pfd = PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };
    let n = unsafe { poll(&mut pfd, 1, 0) };
    n > 0 && (pfd.revents & POLLIN) != 0
}

fn upsert_key(cfg: &mut JsonValue, key: String, value: JsonValue) {
    if cfg.as_object_mut().is_none() {
        *cfg = JsonValue::Object(Vec::new());
    }
    let pairs = cfg.as_object_mut().expect("object");
    if let Some(slot) = pairs.iter_mut().find(|(k, _)| k == &key) {
        slot.1 = value;
    } else {
        pairs.push((key, value));
    }
}

#[test]
fn config_store_concurrent_updates_preserve_all_keys() {
    let dir = TempDir::new("concurrent-config");
    let cfg_path = dir.path().join("config.json");
    let lock_path = dir.path().join("config.lock");

    const THREADS: usize = 4;
    const ITERS: usize = 10;

    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::with_capacity(THREADS);

    for tid in 0..THREADS {
        let cfg_p = cfg_path.clone();
        let lock_p = lock_path.clone();
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            for iter in 0..ITERS {
                let key = format!("thread_{tid}_step_{iter}");
                let count_key = format!("thread_{tid}_count");
                update_config_at(&cfg_p, &lock_p, |cfg| {
                    let prev = cfg.get_i64(&count_key).unwrap_or(0);
                    upsert_key(cfg, count_key, JsonValue::Int(prev + 1));
                    upsert_key(cfg, key, JsonValue::Int((tid * 100 + iter) as i64));
                })
                .expect("concurrent update_config_at must succeed");
            }
        }));
    }

    for h in handles {
        h.join().expect("worker thread must not panic");
    }

    // Raw file on disk must be valid JSON object.
    let raw = fs::read_to_string(&cfg_path).expect("read final config.json");
    let parsed = JsonValue::parse(&raw).expect("final config.json must parse as valid JSON");
    assert!(parsed.as_object().is_some(), "config root must be an object");

    // Verify no lost updates from any thread.
    let loaded = load_config_at(&cfg_path);
    assert_eq!(loaded, parsed);
    for tid in 0..THREADS {
        let count_key = format!("thread_{tid}_count");
        assert_eq!(
            loaded.get_i64(&count_key),
            Some(ITERS as i64),
            "lost counter update for {count_key}"
        );
        for iter in 0..ITERS {
            let key = format!("thread_{tid}_step_{iter}");
            assert_eq!(
                loaded.get_i64(&key),
                Some((tid * 100 + iter) as i64),
                "lost key {key}"
            );
        }
    }
}

#[test]
fn config_store_recovers_from_bak_when_primary_truncated_or_corrupted() {
    let dir = TempDir::new("bak-recovery");
    let cfg_path = dir.path().join("config.json");
    let lock_path = dir.path().join("config.lock");

    // Write v1, then v2 so `config.json.bak` holds v1 and `config.json` holds v2.
    update_config_at(&cfg_path, &lock_path, |cfg| {
        upsert_key(cfg, "acpi_profile".into(), JsonValue::Int(2));
        upsert_key(cfg, "rgb_hex".into(), JsonValue::Str("#00ccff".into()));
    })
    .expect("write v1");

    update_config_at(&cfg_path, &lock_path, |cfg| {
        upsert_key(cfg, "acpi_profile".into(), JsonValue::Int(3));
    })
    .expect("write v2");

    // Simulate power-loss truncation of primary config.json.
    fs::write(&cfg_path, "").expect("truncate primary");
    let recovered = load_config_at(&cfg_path);
    assert_eq!(recovered.get_i64("acpi_profile"), Some(2));
    assert_eq!(recovered.get_str("rgb_hex"), Some("#00ccff"));

    // Simulate partial/corrupted JSON in primary config.json.
    fs::write(&cfg_path, r##"{"acpi_profile": 3, "rgb_hex": "#00"##).expect("corrupt primary");
    let recovered2 = load_config_at(&cfg_path);
    assert_eq!(recovered2.get_i64("acpi_profile"), Some(2));
    assert_eq!(recovered2.get_str("rgb_hex"), Some("#00ccff"));
}

#[test]
fn inotify_detects_ac_event_and_config_atomic_rename() {
    let dir = TempDir::new("inotify");
    let watch_dir = dir.path().join("watched");
    let staging_dir = dir.path().join("staging");
    fs::create_dir_all(&watch_dir).expect("create watch_dir");
    fs::create_dir_all(&staging_dir).expect("create staging_dir");

    let mut watcher = InotifyWatcher::new().expect("InotifyWatcher::new");
    watcher.watch_dir(&watch_dir).expect("watch_dir");

    // 1. Creation of `ac-event`.
    let ac_event = watch_dir.join("ac-event");
    fs::write(&ac_event, "1\n").expect("create ac-event");
    let events = watcher.drain_events();
    assert!(
        events.iter().any(|name| name == "ac-event"),
        "expected ac-event creation event, got {events:?}"
    );

    // 2. Modification of `ac-event`.
    fs::write(&ac_event, "0\n").expect("modify ac-event");
    let events = watcher.drain_events();
    assert!(
        events.iter().any(|name| name == "ac-event"),
        "expected ac-event modification event, got {events:?}"
    );

    // 3. Atomic rename (`IN_MOVED_TO`) of `config.json` from staging directory.
    let staged_cfg = staging_dir.join("config.json.tmp");
    fs::write(&staged_cfg, r#"{"acpi_profile": 1}"#).expect("write staged config");
    fs::rename(&staged_cfg, watch_dir.join("config.json")).expect("atomic rename into watch_dir");
    let events = watcher.drain_events();
    assert!(
        events.iter().any(|name| name == "config.json"),
        "expected config.json IN_MOVED_TO event, got {events:?}"
    );

    // 4. Subsequent drain must be empty and non-blocking.
    let empty = watcher.drain_events();
    assert!(empty.is_empty(), "expected empty drain, got {empty:?}");
}

#[test]
fn wake_pipe_coalesces_multiple_wakes_and_drains_non_blocking() {
    let pipe = WakePipe::new().expect("WakePipe::new");
    assert!(!is_readable(pipe.read_fd()), "new pipe must not be readable");

    // Coalesce many wakes from multiple threads and raw wake_fd.
    let worker_pipe = pipe.clone();
    let handle = thread::spawn(move || {
        for _ in 0..50 {
            worker_pipe.wake();
        }
    });
    for _ in 0..50 {
        pipe.wake();
    }
    WakePipe::wake_raw(pipe.write_fd());
    handle.join().expect("worker join");

    assert!(
        is_readable(pipe.read_fd()),
        "pipe must be readable after wakes"
    );

    // A single drain must clear all coalesced wake bytes.
    pipe.drain();
    assert!(
        !is_readable(pipe.read_fd()),
        "pipe must be empty after single drain"
    );

    // Draining an already-empty pipe must return immediately without blocking.
    pipe.drain();
    assert!(!is_readable(pipe.read_fd()));
}

#[test]
fn json_value_roundtrip_nested_arrays_escapes_floats_and_booleans() {
    let original = JsonValue::obj(vec![
        (
            "nested",
            JsonValue::obj(vec![
                ("enabled", JsonValue::Bool(true)),
                ("disabled", JsonValue::Bool(false)),
                ("empty", JsonValue::Null),
                (
                    "deep",
                    JsonValue::obj(vec![
                        ("temp_c", JsonValue::Float(62.5)),
                        ("offset", JsonValue::Float(-12.25)),
                        ("rpm", JsonValue::Int(3200)),
                    ]),
                ),
            ]),
        ),
        (
            "items",
            JsonValue::Array(vec![
                JsonValue::Int(-7),
                JsonValue::Float(0.75),
                JsonValue::Bool(true),
                JsonValue::Null,
                JsonValue::Array(vec![
                    JsonValue::Str("inner".into()),
                    JsonValue::obj(vec![("k", JsonValue::Int(1))]),
                ]),
            ]),
        ),
        (
            "escaped",
            JsonValue::Str("line1\nline2\r\t\"quoted\"\\slash\u{0007}—✓".into()),
        ),
        ("empty_arr", JsonValue::Array(vec![])),
        ("empty_obj", JsonValue::Object(vec![])),
    ]);

    let rendered = original.render();
    let parsed = JsonValue::parse(&rendered).expect("rendered JSON must parse back");

    // Re-rendering must be byte-identical (canonical sorted keys).
    assert_eq!(parsed.render(), rendered);

    // Spot-check all nested types and values.
    let nested = parsed.get("nested").expect("nested object");
    assert_eq!(nested.get_bool("enabled"), Some(true));
    assert_eq!(nested.get_bool("disabled"), Some(false));
    assert_eq!(nested.get("empty"), Some(&JsonValue::Null));

    let deep = nested.get("deep").expect("deep object");
    assert_eq!(deep.get_f64("temp_c"), Some(62.5));
    assert_eq!(deep.get_f64("offset"), Some(-12.25));
    assert_eq!(deep.get_i64("rpm"), Some(3200));

    assert_eq!(
        parsed.get_str("escaped"),
        Some("line1\nline2\r\t\"quoted\"\\slash\u{0007}—✓")
    );

    let items = parsed.get_array("items").expect("items array");
    assert_eq!(items.len(), 5);
    assert_eq!(items[0], JsonValue::Int(-7));
    assert_eq!(items[1], JsonValue::Float(0.75));
    assert_eq!(items[2], JsonValue::Bool(true));
    assert_eq!(items[3], JsonValue::Null);

    assert_eq!(parsed.get_array("empty_arr"), Some(&[][..]));
    assert!(parsed.get("empty_obj").unwrap().is_empty_object());
}
