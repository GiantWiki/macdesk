//! Durable on-disk mirror of the hidden-preview leases.
//!
//! The guard's shared-memory table covers a single MacDesk process crash. If the guard
//! dies too, or the machine loses power, this file is the only surviving record. Every
//! live lease is therefore written here before the target window is mutated, and removed
//! only after the parent verified a restore/forget. The next MacDesk launch scans the file
//! and restores windows that still match all recorded identity and hidden-style checks.
//!
//! The file is rewritten atomically (unique temp file, flushed, then renamed over the
//! destination). A corrupt or unknown-version file is quarantined instead of silently
//! overwriting records the user may still need.

use crate::recovery::{Attempt, restore_attempt};
use crate::LeaseRecord;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PERSIST_FILE_NAME: &str = "preview-leases.json";
const PERSIST_VERSION: u32 = 1;
const RETRY_SLEEP: Duration = Duration::from_millis(10);

static FILE_LOCK: Mutex<()> = Mutex::new(());
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoverySummary {
    pub restored: usize,
    pub dropped: usize,
    pub pending: usize,
}

impl RecoverySummary {
    pub fn is_empty(&self) -> bool {
        self.restored == 0 && self.dropped == 0 && self.pending == 0
    }
}

#[derive(Serialize, Deserialize)]
struct PersistedFile {
    version: u32,
    leases: Vec<LeaseRecord>,
}

/// Path of the persisted lease file inside a MacDesk data directory.
pub fn lease_file(data_dir: &Path) -> PathBuf {
    data_dir.join(PERSIST_FILE_NAME)
}

fn lock_files() -> std::sync::MutexGuard<'static, ()> {
    FILE_LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

/// Moves an unreadable file aside so a later write cannot destroy diagnostic evidence.
fn quarantine(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let backup = path.with_extension(format!("json.corrupt-{stamp}"));
    fs::rename(path, backup)
}

/// Returns `Ok(None)` when the file does not exist (or was just quarantined as corrupt).
fn load(path: &Path) -> io::Result<Option<Vec<LeaseRecord>>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    match serde_json::from_slice::<PersistedFile>(&bytes) {
        Ok(file) if file.version == PERSIST_VERSION => Ok(Some(file.leases)),
        Ok(_) | Err(_) => {
            quarantine(path)?;
            Ok(None)
        }
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!(
        "json.{}.{seq}.{nonce}.tmp",
        std::process::id()
    ));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn write_records(data_dir: &Path, records: &[LeaseRecord]) -> io::Result<()> {
    let path = lease_file(data_dir);
    if records.is_empty() {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
    }
    fs::create_dir_all(data_dir)?;
    let bytes = serde_json::to_vec_pretty(&PersistedFile {
        version: PERSIST_VERSION,
        leases: records.to_vec(),
    })
    .map_err(io::Error::other)?;
    atomic_write(&path, &bytes)
}

/// Adds or replaces the record for this HWND, then flushes it before returning.
pub fn add_lease(data_dir: &Path, record: LeaseRecord) -> io::Result<()> {
    let _guard = lock_files();
    let mut records = load(&lease_file(data_dir))?.unwrap_or_default();
    records.retain(|existing| existing.hwnd != record.hwnd);
    records.push(record);
    write_records(data_dir, &records)
}

/// Removes the record for this HWND after a verified parent-side restore/forget.
pub fn remove_lease(data_dir: &Path, hwnd: u64) -> io::Result<()> {
    let _guard = lock_files();
    let path = lease_file(data_dir);
    let Some(mut records) = load(&path)? else {
        return Ok(());
    };
    let before = records.len();
    records.retain(|existing| existing.hwnd != hwnd);
    if records.len() == before {
        return Ok(());
    }
    write_records(data_dir, &records)
}

/// Startup sweep: validates and restores every still-matching persisted lease within
/// `budget`. Resolved records (restored or proven stale/foreign) are removed from the file;
/// transient failures stay for the next launch. Never panics on a missing/corrupt file.
pub fn recover_persisted_leases(data_dir: &Path, budget: Duration) -> RecoverySummary {
    let _guard = lock_files();
    let path = lease_file(data_dir);
    let mut records = match load(&path) {
        Ok(Some(records)) => records,
        Ok(None) | Err(_) => return RecoverySummary::default(),
    };
    let mut summary = RecoverySummary::default();
    let deadline = Instant::now() + budget;
    let mut changed = false;
    loop {
        let mut remaining = Vec::new();
        for record in records {
            match unsafe { restore_attempt(&record) } {
                Attempt::Done => {
                    summary.restored += 1;
                    changed = true;
                }
                Attempt::Drop => {
                    summary.dropped += 1;
                    changed = true;
                }
                Attempt::Retry => remaining.push(record),
            }
        }
        records = remaining;
        if records.is_empty() || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(RETRY_SLEEP);
    }
    summary.pending = records.len();
    if changed {
        let _ = write_records(data_dir, &records);
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LeasePlacement, LeasePoint, LeaseRect};
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU32;

    static DIR_SEQ: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "macdesk-preview-lease-persist-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp lease dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn record(hwnd: u64) -> LeaseRecord {
        LeaseRecord {
            hwnd,
            pid: 4242,
            process_start_time: 0x1122_3344_5566_7788,
            placement: LeasePlacement {
                length: std::mem::size_of::<LeasePlacement>() as u32,
                flags: 0,
                show_cmd: 7,
                min_position: LeasePoint { x: -32000, y: -32000 },
                max_position: LeasePoint { x: -32000, y: -32000 },
                normal_position: LeaseRect {
                    left: 100,
                    top: 120,
                    right: 900,
                    bottom: 700,
                },
            },
            original_exstyle: 0x0000_0100,
        }
    }

    #[test]
    fn add_replace_remove_round_trips_atomically() {
        let dir = TempDir::new("roundtrip");
        let path = lease_file(dir.path());
        assert!(!path.exists());

        add_lease(dir.path(), record(0x1111)).unwrap();
        add_lease(dir.path(), record(0x2222)).unwrap();
        let parsed: PersistedFile =
            serde_json::from_slice(&fs::read(&path).unwrap()).expect("valid lease file");
        assert_eq!(parsed.version, PERSIST_VERSION);
        assert_eq!(parsed.leases, vec![record(0x1111), record(0x2222)]);
        // No temp files are left behind by an atomic rewrite.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "atomic temp files must be renamed");

        // Re-adding the same HWND replaces the old record instead of duplicating it.
        let mut updated = record(0x1111);
        updated.original_exstyle = 0x200;
        add_lease(dir.path(), updated).unwrap();
        let parsed: PersistedFile = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed.leases, vec![record(0x2222), updated]);

        remove_lease(dir.path(), 0x2222).unwrap();
        remove_lease(dir.path(), 0x1111).unwrap();
        assert!(!path.exists(), "empty lease file is removed");
    }

    #[test]
    fn corrupt_file_is_quarantined_and_does_not_block_new_leases() {
        let dir = TempDir::new("corrupt");
        let path = lease_file(dir.path());
        fs::write(&path, b"{not-json").unwrap();
        add_lease(dir.path(), record(0x3333)).unwrap();
        let parsed: PersistedFile =
            serde_json::from_slice(&fs::read(&path).unwrap()).expect("new valid lease file");
        assert_eq!(parsed.leases, vec![record(0x3333)]);
        let quarantined: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(quarantined.len(), 1, "corrupt payload must be preserved aside");
    }

    #[test]
    fn startup_sweep_drops_records_for_windows_that_no_longer_exist() {
        let dir = TempDir::new("gone");
        add_lease(dir.path(), record(0x7fff_fffe)).unwrap();
        let summary = recover_persisted_leases(dir.path(), Duration::from_millis(50));
        assert_eq!(
            summary,
            RecoverySummary {
                restored: 0,
                dropped: 1,
                pending: 0
            }
        );
        assert!(!lease_file(dir.path()).exists(), "stale record is removed");
        // A second sweep has nothing left to do.
        assert_eq!(
            recover_persisted_leases(dir.path(), Duration::from_millis(50)),
            RecoverySummary::default()
        );
    }

    #[test]
    fn startup_sweep_is_a_no_op_for_missing_or_corrupt_files() {
        let dir = TempDir::new("missing");
        assert!(recover_persisted_leases(dir.path(), Duration::from_millis(10)).is_empty());
        let path = lease_file(dir.path());
        fs::write(&path, b"garbage").unwrap();
        assert!(recover_persisted_leases(dir.path(), Duration::from_millis(10)).is_empty());
        assert!(!path.exists(), "corrupt file was quarantined");
    }
}
