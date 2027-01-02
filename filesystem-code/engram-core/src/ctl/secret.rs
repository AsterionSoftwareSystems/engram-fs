//! Passphrase resolution for `engramctl`.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §1.7 (resolution order), §5.8 (frozen
//! signatures), §8 (`ENG-*-08xx` codes).
//!
//! Rules honoured here:
//!   * A passphrase is never read from `argv` except through the explicitly
//!     discouraged `--passphrase` flag, which always emits `ENG-W-0801`.
//!   * [`Passphrase`] has no `Debug`, no `Display`, no `Clone`, and zeroes its
//!     buffer in `Drop`. It never reaches `data`, a diagnostic `context`, a log
//!     line or an error message.
//!   * The TTY prompt writes to **stderr**, disables `ECHO` through
//!     `tcgetattr`/`tcsetattr` and restores the terminal on every exit path,
//!     including the error and the empty-input paths.

use std::io::{Read as _, Write as _};

use super::args::{Ctx, Flags};
use super::diag::CtlError;

/// A resolved passphrase. The buffer is zeroed when the value is dropped.
pub struct Passphrase {
    buf: Vec<u8>,
}
// No Debug, no Display, no Clone — a passphrase must not be printable.

impl Passphrase {
    /// Build from raw bytes, stripping a single trailing line terminator
    /// (`\n` or `\r\n`) so that a one-line file or here-string works.
    fn from_bytes(mut buf: Vec<u8>) -> Passphrase {
        if buf.last() == Some(&b'\n') {
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
        }
        Passphrase { buf }
    }

    /// The passphrase bytes, for `fuse_fs::unlock_volume` and friends.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// True when the resolved passphrase is the empty string.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

impl Drop for Passphrase {
    fn drop(&mut self) {
        wipe(&mut self.buf);
    }
}

/// Overwrite `buf` with zeroes. The write is volatile so the compiler cannot
/// elide the wipe of a buffer that is never read again.
fn wipe(buf: &mut [u8]) {
    for byte in buf.iter_mut() {
        // SAFETY: `byte` is a valid, uniquely borrowed `u8`.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Resolve a passphrase from the invocation's flags, in the §1.7 order:
/// `--passphrase-file`, `--passphrase-fd`, `--passphrase-env`, `--passphrase`.
///
/// Returns `Ok(None)` when no source flag was given: the caller then knows
/// whether a passphrase is needed at all. Use [`resolve_required`] once the
/// volume is known to be encrypted — it adds the TTY prompt (§1.7 step 5) and
/// the `ENG-E-0802` failure (step 6).
///
/// `prefix` is `""` for the normal flag set and `"old-"` for `key rekey`'s old
/// set. `prompt_label` is unused here and named for symmetry with
/// [`resolve_required`].
pub fn resolve(
    ctx: &Ctx,
    flags: &Flags,
    prefix: &str,
    prompt_label: &str,
) -> Result<Option<Passphrase>, CtlError> {
    let _ = prompt_label;
    if let Some(path) = flags.value(&format!("{}passphrase-file", prefix)) {
        return from_file(path).map(Some);
    }
    if let Some(fd) = flags.value(&format!("{}passphrase-fd", prefix)) {
        return from_fd(fd).map(Some);
    }
    if let Some(var) = flags.value(&format!("{}passphrase-env", prefix)) {
        return from_env(var).map(Some);
    }
    if let Some(value) = flags.value(&format!("{}passphrase", prefix)) {
        ctx.warn(
            "ENG-W-0801",
            "passphrase on the command line is visible in the process table",
            None,
        );
        return Ok(Some(Passphrase::from_bytes(value.as_bytes().to_vec())));
    }
    Ok(None)
}

/// [`resolve`] plus §1.7 steps 5 and 6: prompt on a TTY, otherwise fail with
/// `ENG-E-0802`. Call this when the volume is known to be encrypted.
pub fn resolve_required(
    ctx: &Ctx,
    flags: &Flags,
    prefix: &str,
    prompt_label: &str,
) -> Result<Passphrase, CtlError> {
    if let Some(pass) = resolve(ctx, flags, prefix, prompt_label)? {
        return Ok(pass);
    }
    if stdin_is_tty() {
        return prompt(prompt_label);
    }
    Err(CtlError::new("ENG-E-0802", "passphrase required"))
}

/// Read a passphrase file, stripping one trailing newline (§1.7 step 1).
fn from_file(path: &str) -> Result<Passphrase, CtlError> {
    let bytes = std::fs::read(path).map_err(|e| {
        CtlError::new(
            "ENG-E-0805",
            format!("read passphrase file '{}': {}", path, e),
        )
    })?;
    Ok(Passphrase::from_bytes(bytes))
}

/// Read a passphrase to EOF from an already-open file descriptor (§1.7 step 2).
/// The descriptor is left open — it belongs to the caller's process, not to us.
fn from_fd(fd: &str) -> Result<Passphrase, CtlError> {
    let raw: i32 = fd.trim().parse().map_err(|_| {
        CtlError::usage("ENG-E-0004", format!("--passphrase-fd: '{}' is not a file descriptor", fd))
    })?;
    if raw < 0 {
        return Err(CtlError::usage(
            "ENG-E-0004",
            format!("--passphrase-fd: '{}' is not a file descriptor", fd),
        ));
    }
    use std::os::unix::io::FromRawFd;
    // SAFETY: the descriptor is owned by the caller. `ManuallyDrop` keeps the
    // `File` from closing it when this function returns.
    let file = unsafe { std::fs::File::from_raw_fd(raw) };
    let mut file = std::mem::ManuallyDrop::new(file);
    let mut buf = Vec::new();
    let read = file.read_to_end(&mut buf);
    match read {
        Ok(_) => Ok(Passphrase::from_bytes(buf)),
        Err(e) => {
            // Wipe whatever was read before the failure.
            drop(Passphrase::from_bytes(buf));
            Err(CtlError::new(
                "ENG-E-0805",
                format!("read passphrase from fd {}: {}", raw, e),
            ))
        }
    }
}

/// Read a passphrase from an environment variable (§1.7 step 3).
fn from_env(var: &str) -> Result<Passphrase, CtlError> {
    use std::os::unix::ffi::OsStrExt as _;
    match std::env::var_os(var) {
        Some(value) => Ok(Passphrase::from_bytes(value.as_bytes().to_vec())),
        None => Err(CtlError::new(
            "ENG-E-0805",
            format!("environment variable '{}' is not set", var),
        )),
    }
}

/// True when stdin is a terminal, i.e. when prompting is possible (§1.7 step 5).
pub fn stdin_is_tty() -> bool {
    // SAFETY: `isatty` on a constant descriptor has no preconditions.
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
}

/// Prompt for a passphrase on **stderr** with terminal echo disabled.
///
/// The terminal settings are restored on every exit path. When echo cannot be
/// disabled the prompt still runs and `ENG-W-0802` is printed to stderr — a
/// visible passphrase is better than a silent one, and the operator is told.
pub fn prompt(label: &str) -> Result<Passphrase, CtlError> {
    let mut stderr = std::io::stderr();
    let _ = write!(stderr, "{}: ", label);
    let _ = stderr.flush();

    let restore = disable_echo();
    if restore.is_none() && stdin_is_tty() {
        let warning = super::diag::Diagnostic::new(
            "ENG-W-0802",
            super::diag::Severity::Warning,
            "terminal echo could not be disabled; the passphrase will be visible",
        );
        let _ = write!(stderr, "\n{}", warning.render_text(false));
        let _ = write!(stderr, "{}: ", label);
        let _ = stderr.flush();
    }

    let result = read_line_from_stdin();

    if let Some(saved) = restore {
        restore_termios(&saved);
    }
    let _ = writeln!(stderr);
    let _ = stderr.flush();

    result
}

/// Read one line of bytes from stdin, byte by byte, so that no intermediate
/// `String` copy of the secret survives. The trailing newline is stripped by
/// [`Passphrase::from_bytes`].
fn read_line_from_stdin() -> Result<Passphrase, CtlError> {
    let stdin = std::io::stdin();
    let mut handle = stdin.lock();
    let mut buf: Vec<u8> = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    loop {
        match handle.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                buf.push(byte[0]);
            }
            Err(e) => {
                drop(Passphrase::from_bytes(buf));
                return Err(CtlError::new(
                    "ENG-E-0805",
                    format!("read passphrase from terminal: {}", e),
                ));
            }
        }
    }
    Ok(Passphrase::from_bytes(buf))
}

/// Clear `ECHO` on stdin, returning the previous settings for restoration.
/// `None` when the terminal could not be queried or updated.
fn disable_echo() -> Option<libc::termios> {
    // SAFETY: `termios` is a plain C struct; `tcgetattr` fills it completely
    // before we read it, and we only look at the value on success.
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    let got = unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) };
    if got != 0 {
        return None;
    }
    let mut quiet = saved;
    quiet.c_lflag &= !libc::ECHO;
    let set = unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &quiet) };
    if set != 0 {
        return None;
    }
    Some(saved)
}

/// Restore previously saved terminal settings, best effort.
fn restore_termios(saved: &libc::termios) {
    // SAFETY: `saved` came from a successful `tcgetattr` on the same fd.
    unsafe {
        libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, saved);
    }
}

#[cfg(test)]
#[path = "secret_test.rs"]
mod tests;
