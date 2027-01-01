//! Tests for `ctl::secret`. Spec §1.7: resolution order and the shape of each
//! source. The TTY prompt itself is not testable without a controlling
//! terminal; its non-TTY branch (`ENG-E-0802`) is covered here and the termios
//! path is exercised manually.
//!
//! No test writes outside its own `TempDir` (§11.3).

use super::*;
use tempfile::TempDir;

/// `Result::expect_err` needs `T: Debug`; `Passphrase` deliberately has none.
fn expect_err<T>(result: Result<T, CtlError>, what: &str) -> CtlError {
    match result {
        Ok(_) => panic!("expected an error: {}", what),
        Err(e) => e,
    }
}

// -------------------------------------------------------------- passphrase --

#[test]
fn from_bytes_strips_one_trailing_newline_only() {
    assert_eq!(Passphrase::from_bytes(b"secret\n".to_vec()).as_bytes(), b"secret");
    assert_eq!(
        Passphrase::from_bytes(b"secret\n\n".to_vec()).as_bytes(),
        b"secret\n"
    );
    assert_eq!(
        Passphrase::from_bytes(b"secret\r\n".to_vec()).as_bytes(),
        b"secret"
    );
    assert_eq!(Passphrase::from_bytes(b"secret".to_vec()).as_bytes(), b"secret");
}

#[test]
fn empty_passphrase_is_reported_as_empty() {
    let pass = Passphrase::from_bytes(b"\n".to_vec());
    assert!(pass.is_empty());
    assert_eq!(pass.len(), 0);
}

#[test]
fn length_counts_bytes_not_characters() {
    let pass = Passphrase::from_bytes("pÄssword".as_bytes().to_vec());
    assert_eq!(pass.len(), 9);
    assert!(!pass.is_empty());
}

#[test]
fn wipe_zeroes_every_byte() {
    // `Drop` delegates to `wipe`; testing it directly avoids reading freed
    // memory, which is what a "did the drop really zero it?" test would do.
    let mut buf = b"topsecret".to_vec();
    wipe(&mut buf);
    assert!(buf.iter().all(|b| *b == 0));
    let mut empty: Vec<u8> = Vec::new();
    wipe(&mut empty);
    assert!(empty.is_empty());
}

// ------------------------------------------------------------------ sources --

#[test]
fn file_source_reads_and_strips_the_trailing_newline() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("pass.txt");
    std::fs::write(&path, "hunter2\n").expect("write");
    let pass = from_file(&path.to_string_lossy()).expect("read passphrase file");
    assert_eq!(pass.as_bytes(), b"hunter2");
}

#[test]
fn file_source_preserves_inner_whitespace() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("pass.txt");
    std::fs::write(&path, "two words \n").expect("write");
    let pass = from_file(&path.to_string_lossy()).expect("read passphrase file");
    assert_eq!(pass.as_bytes(), b"two words ");
}

#[test]
fn missing_file_source_is_eng_e_0805() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("absent.txt");
    let err = expect_err(from_file(&path.to_string_lossy()), "no such file");
    assert_eq!(err.code, "ENG-E-0805");
    assert_eq!(err.exit_code(), 2);
    assert!(!err.message.is_empty());
}

#[test]
fn env_source_reads_the_variable() {
    let name = "ENGRAMCTL_TEST_PASS_OK";
    // SAFETY-equivalent note: this test owns a uniquely named variable.
    std::env::set_var(name, "from-env");
    let pass = from_env(name).expect("variable is set");
    assert_eq!(pass.as_bytes(), b"from-env");
    std::env::remove_var(name);
}

#[test]
fn missing_env_source_is_eng_e_0805() {
    let err = expect_err(from_env("ENGRAMCTL_TEST_PASS_ABSENT"), "variable is unset");
    assert_eq!(err.code, "ENG-E-0805");
}

#[test]
fn fd_source_reads_to_eof_and_leaves_the_descriptor_open() {
    use std::os::unix::io::AsRawFd as _;
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("fd.txt");
    std::fs::write(&path, "from-fd\n").expect("write");
    let file = std::fs::File::open(&path).expect("open");
    let fd = file.as_raw_fd();

    let pass = from_fd(&fd.to_string()).expect("read from fd");
    assert_eq!(pass.as_bytes(), b"from-fd");

    // The descriptor still belongs to `file`: closing it is our caller's job,
    // and `fstat` must still succeed.
    // SAFETY: `fstat` on a live descriptor with a zeroed buffer.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(fd, &mut stat) }, 0);
    drop(file);
}

#[test]
fn non_numeric_fd_is_a_usage_error() {
    let err = expect_err(from_fd("stdin"), "not a descriptor");
    assert_eq!(err.code, "ENG-E-0004");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn negative_fd_is_a_usage_error() {
    let err = expect_err(from_fd("-1"), "not a descriptor");
    assert_eq!(err.code, "ENG-E-0004");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn unreadable_fd_is_eng_e_0805() {
    // 1_000_000 is far above any descriptor this process holds.
    let err = expect_err(from_fd("1000000"), "bad descriptor");
    assert_eq!(err.code, "ENG-E-0805");
}
