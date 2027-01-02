//! Tests for `ctl::image`. Spec §11.1: lock acquire/release, stale-lock
//! takeover, busy detection with a live PID, guard removal on drop, and an
//! open against an image built in a `TempDir`.
//!
//! Every test stays inside its own `TempDir` — no lock file and no sidecar is
//! ever left behind (§11.3). The `Ctx`-taking entry points are exercised
//! through their `Ctx`-free core (`open_inner`) so these tests do not depend
//! on the argument parser.

use super::*;
use crate::ctl::diag::ErrClass;
use crate::fsck;
use tempfile::TempDir;

/// `Result::expect_err` needs `T: Debug`; `Image`, `LockGuard`, `ObjectMap`
/// and `Passphrase` deliberately have no `Debug` impl.
fn expect_err<T>(result: Result<T, CtlError>, what: &str) -> CtlError {
    match result {
        Ok(_) => panic!("expected an error: {}", what),
        Err(e) => e,
    }
}

/// Blocks for a test image: the documented minimum (16 MiB).
const TEST_BLOCKS: u64 = 4096;

/// Build a formatted image inside a fresh `TempDir`.
fn image_fixture() -> (TempDir, String) {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("test.img");
    let path = path.to_string_lossy().to_string();
    crate::fuse_fs::mkfs(&path, TEST_BLOCKS).expect("mkfs");
    (dir, path)
}

/// A PID that certainly does not exist: the largest value the kernel will
/// never hand out (`/proc/sys/kernel/pid_max` is far below it).
const DEAD_PID: u32 = 4_000_000_000;

// -------------------------------------------------------------------- lock --

/// t-2153: kill(pid, 0) == EPERM is a live process owned by another user.
/// PID 1 always exists; as a normal user it answers EPERM, as root 0.
/// Either way the lock is held, not stale.
#[test]
fn lock_held_by_another_users_live_process_is_not_stale() {
    let dir = TempDir::new().expect("temp dir");
    let img = dir.path().join("x.img").to_string_lossy().into_owned();
    std::fs::write(lock_path(&img), "1\n").unwrap();
    assert_eq!(lock_state(&img), LockState::Held(1));
    let err = acquire_lock(&img).err().expect("a live holder's lock must be refused");
    assert_eq!(err.class, ErrClass::Busy);
    assert_eq!(std::fs::read_to_string(lock_path(&img)).unwrap(), "1\n", "the holder's lock file was replaced");
}

/// t-2153: many starters at once, exactly one takes the lock (O_EXCL). The
/// check-then-write let every one of them see "unlocked" and succeed.
#[test]
fn concurrent_acquire_lock_has_exactly_one_winner() {
    let dir = TempDir::new().expect("temp dir");
    let img = dir.path().join("race.img").to_string_lossy().into_owned();
    for round in 0..20 {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8).map(|_| {
            let (b, img) = (barrier.clone(), img.clone());
            std::thread::spawn(move || { b.wait(); acquire_lock(&img).ok() })
        }).collect();
        let guards: Vec<_> = handles.into_iter().filter_map(|h| h.join().unwrap()).collect();
        assert_eq!(guards.len(), 1, "round {}: {} starters took the lock", round, guards.len());
        drop(guards);
        assert!(!lock_path(&img).exists());
    }
}


#[test]
fn lock_path_is_the_image_path_plus_suffix() {
    assert_eq!(
        lock_path("/srv/main.img"),
        std::path::PathBuf::from("/srv/main.img.lock")
    );
}

#[test]
fn lock_state_is_unlocked_without_a_sidecar() {
    let dir = TempDir::new().expect("temp dir");
    let image = dir.path().join("absent.img").to_string_lossy().to_string();
    assert_eq!(lock_state(&image), LockState::Unlocked);
}

#[test]
fn lock_state_reports_a_live_holder_as_held() {
    let dir = TempDir::new().expect("temp dir");
    let image = dir.path().join("live.img").to_string_lossy().to_string();
    let pid = std::process::id();
    std::fs::write(lock_path(&image), format!("{}\n", pid)).expect("write lock");
    assert_eq!(lock_state(&image), LockState::Held(pid));
}

#[test]
fn lock_state_reports_a_dead_holder_as_stale() {
    let dir = TempDir::new().expect("temp dir");
    let image = dir.path().join("dead.img").to_string_lossy().to_string();
    std::fs::write(lock_path(&image), format!("{}\n", DEAD_PID)).expect("write lock");
    assert_eq!(lock_state(&image), LockState::Stale(DEAD_PID));
}

#[test]
fn lock_state_reports_garbage_content_as_stale() {
    let dir = TempDir::new().expect("temp dir");
    let image = dir.path().join("junk.img").to_string_lossy().to_string();
    std::fs::write(lock_path(&image), "not-a-pid\n").expect("write lock");
    assert_eq!(lock_state(&image), LockState::Stale(0));
}

#[test]
fn acquire_lock_writes_our_pid_and_drop_removes_the_file() {
    let dir = TempDir::new().expect("temp dir");
    let image = dir.path().join("guard.img").to_string_lossy().to_string();
    {
        let _guard = acquire_lock(&image).expect("lock is free");
        let content = std::fs::read_to_string(lock_path(&image)).expect("lock file exists");
        assert_eq!(content, format!("{}\nflock\n", std::process::id()));
        assert_eq!(lock_state(&image), LockState::Held(std::process::id()));
    }
    assert!(!lock_path(&image).exists(), "guard must remove the lock file");
    assert_eq!(lock_state(&image), LockState::Unlocked);
}

#[test]
fn acquire_lock_refuses_a_live_holder_with_busy_class() {
    let dir = TempDir::new().expect("temp dir");
    let image = dir.path().join("busy.img").to_string_lossy().to_string();
    std::fs::write(lock_path(&image), format!("{}\n", std::process::id())).expect("write lock");

    let err = expect_err(acquire_lock(&image), "a live holder blocks the lock");
    assert_eq!(err.code, "ENG-E-0902");
    assert_eq!(err.class, ErrClass::Busy);
    assert_eq!(err.exit_code(), 4);
    assert_eq!(
        err.context.get("pid"),
        Some(&JsonValue::u(std::process::id() as u64))
    );
    // The foreign lock is left untouched.
    assert!(lock_path(&image).exists());
    std::fs::remove_file(lock_path(&image)).expect("cleanup");
}

#[test]
fn acquire_lock_takes_over_a_stale_lock() {
    let dir = TempDir::new().expect("temp dir");
    let image = dir.path().join("stale.img").to_string_lossy().to_string();
    std::fs::write(lock_path(&image), format!("{}\n", DEAD_PID)).expect("write lock");

    let guard = acquire_lock(&image).expect("a stale lock is replaceable");
    let content = std::fs::read_to_string(lock_path(&image)).expect("lock file exists");
    assert_eq!(content, format!("{}\nflock\n", std::process::id()));
    drop(guard);
    assert!(!lock_path(&image).exists());
}

// -------------------------------------------------------------------- open --

#[test]
fn open_read_only_takes_no_lock_and_refuses_to_commit() {
    let (_dir, path) = image_fixture();
    let mut image = open_inner(&path, None, false).expect("open");

    assert!(image.is_read_only());
    assert_eq!(image.consistency(), "stable");
    assert!(!lock_path(&path).exists(), "a read-only open must not lock");

    let err = expect_err(image.commit(None), "a read-only handle cannot commit");
    assert_eq!(err.code, "ENG-E-0106");
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn open_reports_the_point_in_time_caveat_when_mounted() {
    let (_dir, path) = image_fixture();
    let image = open_inner(&path, None, true).expect("open");
    assert_eq!(image.consistency(), "point-in-time-unstable");
    assert_eq!(
        image.identity_json().get("consistency"),
        Some(&JsonValue::s("point-in-time-unstable"))
    );
}

#[test]
fn open_fails_with_a_registered_code_on_a_missing_image() {
    let dir = TempDir::new().expect("temp dir");
    let missing = dir.path().join("nope.img").to_string_lossy().to_string();
    let err = expect_err(open_inner(&missing, None, false), "no such image");
    assert_eq!(err.code, "ENG-E-0100");
    assert_eq!(err.context.get("image"), Some(&JsonValue::s(missing)));
}

#[test]
fn open_fails_with_a_registered_code_on_a_non_engram_file() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("garbage.img");
    std::fs::write(&path, vec![0u8; 1 << 20]).expect("write garbage");
    let path = path.to_string_lossy().to_string();
    let err = expect_err(open_inner(&path, None, false), "not an ENGRAM image");
    assert_eq!(err.code, "ENG-E-0104");
}

#[test]
fn identity_json_carries_the_documented_keys() {
    let (_dir, path) = image_fixture();
    let image = open_inner(&path, None, false).expect("open");
    let identity = image.identity_json();
    for key in [
        "image",
        "consistency",
        "label",
        "version",
        "block_size_bytes",
        "block_count",
        "total_size_bytes",
        "total_size_human",
        "used_blocks",
        "free_blocks",
        "used_pct",
        "checkpoint_seq",
        "legacy_single_volume",
    ] {
        assert!(identity.get(key).is_some(), "identity_json lacks {}", key);
    }
    assert_eq!(identity.get("block_size_bytes"), Some(&JsonValue::u(4096)));
    assert_eq!(identity.get("block_count"), Some(&JsonValue::u(TEST_BLOCKS)));
    assert_eq!(
        identity.get("total_size_bytes"),
        Some(&JsonValue::u(TEST_BLOCKS * 4096))
    );
    assert_eq!(image.total_size_human(), "16.0 MiB");
}

// ----------------------------------------------------------------- volumes --

#[test]
fn volume_lookup_resolves_root_and_rejects_unknown_names() {
    let (_dir, path) = image_fixture();
    let image = open_inner(&path, None, false).expect("open");

    let (record, _omap) = image.volume("root").expect("root volume exists");
    assert_eq!(record.name, "root");

    // An empty name is the documented default.
    let (default_record, _) = image.volume("").expect("default volume");
    assert_eq!(default_record.volume_id, record.volume_id);

    let err = expect_err(image.volume("absent"), "no such volume");
    assert_eq!(err.code, "ENG-E-0200");
    assert_eq!(err.context.get("volume"), Some(&JsonValue::s("absent")));
}

#[test]
fn volumes_lists_at_least_the_root_volume() {
    let (_dir, path) = image_fixture();
    let image = open_inner(&path, None, false).expect("open");
    let volumes = image.volumes().expect("list volumes");
    assert!(!volumes.is_empty());
    assert!(volumes.iter().any(|v| v.name == "root"));
}

#[test]
fn unlock_is_a_no_op_for_an_unencrypted_volume() {
    let (_dir, path) = image_fixture();
    let image = open_inner(&path, None, false).expect("open");
    let (record, _) = image.volume("root").expect("root volume");
    assert!(!record.encrypted);
    assert!(image.unlock(&record, None).expect("no passphrase needed").is_none());
}

#[test]
fn unlock_without_a_passphrase_on_an_encrypted_volume_is_eng_e_0802() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("enc.img").to_string_lossy().to_string();
    crate::fuse_fs::mkfs_encrypted(&path, TEST_BLOCKS, b"correct horse").expect("mkfs encrypted");
    let image = open_inner(&path, None, false).expect("open");
    let (record, _) = image.volume("root").expect("root volume");
    assert!(record.encrypted);

    let err = expect_err(image.unlock(&record, None), "passphrase required");
    assert_eq!(err.code, "ENG-E-0802");
    assert_eq!(err.exit_code(), 2);
}

// ------------------------------------------------------------------ commit --

#[test]
fn commit_on_a_locked_handle_keeps_the_image_consistent() {
    let (_dir, path) = image_fixture();
    let before = {
        let image = open_inner(&path, None, false).expect("open");
        image.sb.checkpoint_seq
    };

    {
        let guard = acquire_lock(&path).expect("lock");
        let mut image = open_inner(&path, Some(guard), false).expect("open rw");
        assert!(!image.is_read_only());
        image.commit(None).expect("commit");
        let report = fsck::fsck(&mut image.dev, &image.alloc, &image.sb);
        assert!(
            report.is_clean(),
            "image must stay clean after a commit: {}",
            report.summary()
        );
    }

    assert!(!lock_path(&path).exists(), "the lock is released on drop");
    let image = open_inner(&path, None, false).expect("reopen");
    assert!(
        image.sb.checkpoint_seq >= before,
        "the checkpoint sequence never goes backwards"
    );
}

#[test]
fn close_releases_the_lock() {
    let (_dir, path) = image_fixture();
    let guard = acquire_lock(&path).expect("lock");
    let image = open_inner(&path, Some(guard), false).expect("open rw");
    assert!(lock_path(&path).exists());
    image.close();
    assert!(!lock_path(&path).exists());
}
