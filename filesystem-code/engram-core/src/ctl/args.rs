//! Grammar registry, argument parser and invocation context for `engramctl`.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §1 (grammar, global flags, colour policy),
//! §2 (the complete command registry), §5.3 (frozen signatures), §6 (exit
//! codes through [`CtlError`]).
//!
//! Rules honoured here:
//!   * [`COMMANDS`] is the single source of truth for the grammar. Every
//!     invocation is validated against it before any object module runs.
//!   * Global flags are stripped into [`Ctx`] wherever they appear; command
//!     flags live in [`Flags`] and only ever follow the object/action pair.
//!   * No abbreviation, no prefix matching, no aliases: one spelling per
//!     concept. An unknown object, action or flag is a usage error (exit 3).
//!   * Nothing here panics: no `unwrap`, no slice indexing on operator data.

use std::cell::RefCell;

use super::diag::{CtlError, Diagnostic, Severity};
use super::json::JsonValue;
use super::table::color_allowed;

// ── Grammar types ──────────────────────────────────────────────────

/// Output rendering selected by `--format`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    Text,
    Json,
}

/// Whether a flag takes a value, and what that value is called in help.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlagArg {
    /// A switch: `--verbose`.
    None,
    /// A value is mandatory: `--format text`.
    Required(&'static str),
    /// A value may follow: `--code ENG-E-0001`.
    Optional(&'static str),
}

/// One flag of the grammar.
#[derive(Clone, Copy, Debug)]
pub struct FlagSpec {
    /// Flag name without the leading `--`.
    pub name: &'static str,
    pub arg: FlagArg,
    pub help: &'static str,
}

/// One positional target of a command. A name ending in `...` is variadic and
/// absorbs every remaining positional (only `session list` uses it).
#[derive(Clone, Copy, Debug)]
pub struct TargetSpec {
    pub name: &'static str,
    pub required: bool,
    pub help: &'static str,
}

impl TargetSpec {
    /// True for a trailing variadic target such as `IMAGE...`.
    fn variadic(&self) -> bool {
        self.name.ends_with("...")
    }
}

/// One command of the registry: `<object> <action>`.
#[derive(Clone, Copy, Debug)]
pub struct CommandSpec {
    pub object: &'static str,
    pub action: &'static str,
    pub summary: &'static str,
    pub targets: &'static [TargetSpec],
    pub flags: &'static [FlagSpec],
    /// The command may write to the image: `--dry-run` is accepted.
    pub mutating: bool,
    /// The command refuses to act without `--yes` (§1.6).
    pub destructive: bool,
}

const fn flag(name: &'static str, arg: FlagArg, help: &'static str) -> FlagSpec {
    FlagSpec { name, arg, help }
}

const fn req(name: &'static str, help: &'static str) -> TargetSpec {
    TargetSpec {
        name,
        required: true,
        help,
    }
}

const fn opt(name: &'static str, help: &'static str) -> TargetSpec {
    TargetSpec {
        name,
        required: false,
        help,
    }
}

#[allow(clippy::too_many_arguments)]
const fn cmd(
    object: &'static str,
    action: &'static str,
    summary: &'static str,
    targets: &'static [TargetSpec],
    flags: &'static [FlagSpec],
    mutating: bool,
    destructive: bool,
) -> CommandSpec {
    CommandSpec {
        object,
        action,
        summary,
        targets,
        flags,
        mutating,
        destructive,
    }
}

// ── Shared flag groups (§2) ────────────────────────────────────────

const VOL: FlagSpec = flag(
    "volume",
    FlagArg::Required("NAME"),
    "volume to operate on (default: root)",
);
const PASS_FILE: FlagSpec = flag(
    "passphrase-file",
    FlagArg::Required("PATH"),
    "read the passphrase from a file",
);
const PASS_FD: FlagSpec = flag(
    "passphrase-fd",
    FlagArg::Required("N"),
    "read the passphrase from an open file descriptor",
);
const PASS_ENV: FlagSpec = flag(
    "passphrase-env",
    FlagArg::Required("VAR"),
    "read the passphrase from an environment variable",
);
const PASS_INLINE: FlagSpec = flag(
    "passphrase",
    FlagArg::Required("VALUE"),
    "passphrase on the command line (discouraged, ENG-W-0801)",
);
const OLD_PASS_FILE: FlagSpec = flag(
    "old-passphrase-file",
    FlagArg::Required("PATH"),
    "read the current passphrase from a file",
);
const OLD_PASS_FD: FlagSpec = flag(
    "old-passphrase-fd",
    FlagArg::Required("N"),
    "read the current passphrase from an open file descriptor",
);
const OLD_PASS_ENV: FlagSpec = flag(
    "old-passphrase-env",
    FlagArg::Required("VAR"),
    "read the current passphrase from an environment variable",
);
const OLD_PASS_INLINE: FlagSpec = flag(
    "old-passphrase",
    FlagArg::Required("VALUE"),
    "current passphrase on the command line (discouraged)",
);

const T_IMAGE: TargetSpec = req("IMAGE", "path to the container image");
const T_MOUNT: TargetSpec = req("MOUNT", "path to a live mountpoint");

/// Flags accepted on every command (§1.3).
pub const GLOBAL_FLAGS: &[FlagSpec] = &[
    flag(
        "compact",
        FlagArg::None,
        "emit JSON on a single line (requires --format json)",
    ),
    flag("dry-run", FlagArg::None, "plan only; mutate nothing"),
    flag("format", FlagArg::Required("text|json"), "output rendering"),
    flag("help", FlagArg::None, "print this help and exit"),
    flag(
        "json-schema",
        FlagArg::None,
        "print the JSON schema for this command and exit",
    ),
    flag("no-color", FlagArg::None, "disable ANSI colour"),
    flag("quiet", FlagArg::None, "suppress stderr narration"),
    flag("verbose", FlagArg::None, "extra stderr narration"),
    flag("version", FlagArg::None, "print version information and exit"),
    flag("yes", FlagArg::None, "confirm a destructive command"),
];

/// One-line description of every object, for `engramctl help`.
const OBJECTS: &[(&str, &str)] = &[
    ("checkpoint", "transaction boundary control"),
    ("container", "the image as a whole"),
    ("diag", "support data and the diagnostic registry"),
    ("file", "objects inside a volume"),
    ("health", "verification and repair"),
    ("key", "encryption administration"),
    ("replication", "send and receive snapshot streams"),
    ("session", "live mounted filesystem"),
    ("snapshot", "point-in-time volume state"),
    ("space", "capacity and layout"),
    ("volume", "volumes inside the container"),
];

// ── The command registry (§2) ──────────────────────────────────────

/// The complete grammar of §2, sorted by `(object, action)`.
pub const COMMANDS: &[CommandSpec] = &[
    // ── checkpoint (§2.2) ──
    cmd(
        "checkpoint",
        "list",
        "list the checkpoint ring",
        &[T_IMAGE],
        &[],
        false,
        false,
    ),
    cmd(
        "checkpoint",
        "rollback",
        "roll the image back to a checkpoint sequence",
        &[T_IMAGE, req("SEQ", "checkpoint sequence number")],
        &[],
        true,
        true,
    ),
    cmd(
        "checkpoint",
        "show",
        "show the checkpoint the image would recover to",
        &[T_IMAGE],
        &[],
        false,
        false,
    ),
    // ── container (§2.1) ──
    cmd(
        "container",
        "create",
        "create a new container image",
        &[T_IMAGE],
        &[
            flag("blocks", FlagArg::Required("N"), "container size in blocks"),
            flag(
                "encrypt",
                FlagArg::Required("none|volume|per-file"),
                "encryption mode (default: none)",
            ),
            flag("force", FlagArg::None, "replace an existing path"),
            flag("label", FlagArg::Required("TEXT"), "container label"),
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            flag(
                "size",
                FlagArg::Required("SIZE"),
                "container size in bytes, e.g. 1G or 512MiB",
            ),
        ],
        true,
        true,
    ),
    cmd(
        "container",
        "label",
        "show or set the container label",
        &[T_IMAGE, opt("TEXT", "new label, max 255 bytes")],
        &[],
        true,
        false,
    ),
    cmd(
        "container",
        "show",
        "show container identity and geometry",
        &[T_IMAGE],
        &[PASS_ENV, PASS_FD, PASS_FILE, PASS_INLINE],
        false,
        false,
    ),
    cmd(
        "container",
        "verify-layout",
        "check superblock geometry without a tree walk",
        &[T_IMAGE],
        &[],
        false,
        false,
    ),
    // ── diag (§2.11) ──
    cmd(
        "diag",
        "bundle",
        "write a support bundle to a directory",
        &[T_IMAGE],
        &[
            flag("include-scrub", FlagArg::None, "add a sampled scrub"),
            flag(
                "output",
                FlagArg::Required("DIR"),
                "destination directory (required)",
            ),
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
        ],
        true,
        false,
    ),
    cmd(
        "diag",
        "codes",
        "print the diagnostic code registry",
        &[],
        &[flag(
            "code",
            FlagArg::Required("ENG-X-NNNN"),
            "print one registry entry",
        )],
        false,
        false,
    ),
    cmd(
        "diag",
        "collect",
        "collect support data into one envelope",
        &[T_IMAGE],
        &[
            flag("include-scrub", FlagArg::None, "add a sampled scrub"),
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
        ],
        false,
        false,
    ),
    cmd(
        "diag",
        "version",
        "print version information",
        &[],
        &[],
        false,
        false,
    ),
    // ── file (§2.7) ──
    cmd(
        "file",
        "clone",
        "reflink-clone a file or directory inside one volume",
        &[
            T_IMAGE,
            req("SRC", "absolute source path inside the volume"),
            req("DEST", "absolute destination path inside the volume"),
        ],
        &[VOL],
        true,
        false,
    ),
    cmd(
        "file",
        "compress",
        "compress a file with zstd",
        &[T_IMAGE, req("PATH", "absolute path inside the volume")],
        &[
            flag(
                "level",
                FlagArg::Required("N"),
                "zstd level, -7..=22 (default: 3)",
            ),
            VOL,
        ],
        true,
        false,
    ),
    cmd(
        "file",
        "decompress",
        "decompress a compressed file",
        &[T_IMAGE, req("PATH", "absolute path inside the volume")],
        &[VOL],
        true,
        true,
    ),
    cmd(
        "file",
        "info",
        "show inode, extent and flag detail for one path",
        &[T_IMAGE, req("PATH", "absolute path inside the volume")],
        &[PASS_ENV, PASS_FD, PASS_FILE, PASS_INLINE, VOL],
        false,
        false,
    ),
    cmd(
        "file",
        "list",
        "list a directory inside a volume",
        &[T_IMAGE, req("PATH", "absolute directory path")],
        &[PASS_ENV, PASS_FD, PASS_FILE, PASS_INLINE, VOL],
        false,
        false,
    ),
    cmd(
        "file",
        "move",
        "move a file or symlink across volumes",
        &[
            T_IMAGE,
            req("SRC_SPEC", "source as volume:/path"),
            req("DEST_SPEC", "destination as volume:/path"),
        ],
        &[],
        true,
        false,
    ),
    // ── health (§2.5) ──
    cmd(
        "health",
        "check",
        "run a full offline filesystem check",
        &[T_IMAGE],
        &[
            flag(
                "findings",
                FlagArg::Required("N"),
                "cap reported findings (default: 50, 0 = all)",
            ),
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
        ],
        false,
        false,
    ),
    cmd(
        "health",
        "repair",
        "repair orphans, refcounts and bitmap errors",
        &[T_IMAGE],
        &[PASS_ENV, PASS_FD, PASS_FILE, PASS_INLINE],
        true,
        true,
    ),
    cmd(
        "health",
        "scrub",
        "verify data checksums",
        &[T_IMAGE],
        &[
            flag("full", FlagArg::None, "verify every block, not a sample"),
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            flag("reset", FlagArg::None, "delete the scrub sidecar first"),
            flag("resume", FlagArg::None, "resume from the scrub sidecar"),
        ],
        false,
        false,
    ),
    cmd(
        "health",
        "status",
        "report the persisted integrity level",
        &[T_IMAGE],
        &[],
        false,
        false,
    ),
    // ── key (§2.9) ──
    cmd(
        "key",
        "export-header",
        "back up the volume keybag to a file",
        &[T_IMAGE],
        &[
            flag("output", FlagArg::Required("PATH"), "file to write the keybag block to"),
            flag("force", FlagArg::None, "replace an existing path"),
            VOL,
        ],
        false,
        false,
    ),
    cmd(
        "key",
        "import-header",
        "restore the volume keybag pair from a backup",
        &[T_IMAGE],
        &[
            flag("input", FlagArg::Required("PATH"), "keybag backup written by export-header"),
            flag("force", FlagArg::None,
                 "accept a backup older than the container watermark (revoked \
                  credentials may open the volume again)"),
            VOL,
        ],
        true,
        true,
    ),
    cmd(
        "key",
        "recovery",
        "generate a recovery key into a free slot; printed once, never stored",
        &[T_IMAGE],
        &[
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            flag("label", FlagArg::Required("TEXT"), "slot label, max 48 bytes"),
            VOL,
        ],
        true,
        false,
    ),
    cmd(
        "key",
        "rekey",
        "change the passphrase protecting the volume key",
        &[T_IMAGE],
        &[
            OLD_PASS_ENV,
            OLD_PASS_FD,
            OLD_PASS_FILE,
            OLD_PASS_INLINE,
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            VOL,
        ],
        true,
        true,
    ),
    cmd(
        "key",
        "slot-add",
        "add a credential to a free key slot (same VEK)",
        &[T_IMAGE],
        &[
            OLD_PASS_ENV,
            OLD_PASS_FD,
            OLD_PASS_FILE,
            OLD_PASS_INLINE,
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            flag("label", FlagArg::Required("TEXT"), "slot label, max 48 bytes"),
            VOL,
        ],
        true,
        false,
    ),
    cmd(
        "key",
        "slot-remove",
        "revoke a key slot; its credential stops opening the volume",
        &[T_IMAGE],
        &[
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            flag("slot", FlagArg::Required("N"), "slot index to revoke (from `key slots`)"),
            VOL,
        ],
        true,
        true,
    ),
    cmd(
        "key",
        "slots",
        "list a volume's key slots (no secrets shown)",
        &[T_IMAGE],
        &[VOL],
        false,
        false,
    ),
    cmd(
        "key",
        "status",
        "report encryption mode and keybag parameters",
        &[T_IMAGE],
        &[],
        false,
        false,
    ),
    cmd(
        "key",
        "verify",
        "check a passphrase without changing anything",
        &[T_IMAGE],
        &[PASS_ENV, PASS_FD, PASS_FILE, PASS_INLINE, VOL],
        false,
        false,
    ),
    // ── replication (§2.8) ──
    cmd(
        "replication",
        "inspect",
        "report a send stream's header without an image",
        &[],
        &[flag(
            "input",
            FlagArg::Required("PATH"),
            "stream file (default: stdin)",
        )],
        false,
        false,
    ),
    cmd(
        "replication",
        "receive",
        "apply a send stream to a volume",
        &[T_IMAGE],
        &[
            flag(
                "input",
                FlagArg::Required("PATH"),
                "stream file (default: stdin)",
            ),
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            VOL,
        ],
        true,
        true,
    ),
    cmd(
        "replication",
        "send",
        "serialise a snapshot into a portable stream",
        &[T_IMAGE, req("SNAPSHOT", "snapshot to send")],
        &[
            flag(
                "base",
                FlagArg::Required("SNAPSHOT"),
                "parent snapshot for an incremental stream",
            ),
            flag(
                "output",
                FlagArg::Required("PATH"),
                "stream file (default: stdout)",
            ),
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            VOL,
        ],
        false,
        false,
    ),
    // ── session (§2.10) ──
    cmd(
        "session",
        "check",
        "trigger an online filesystem check on a mount",
        &[T_MOUNT],
        &[
            flag(
                "poll-interval",
                FlagArg::Required("MS"),
                "poll period while waiting (default: 500)",
            ),
            flag("scrub", FlagArg::None, "also scrub data checksums"),
            flag(
                "timeout",
                FlagArg::Required("S"),
                "give up after N seconds (default: 0 = forever)",
            ),
            flag("wait", FlagArg::None, "poll until the run finishes"),
        ],
        true,
        false,
    ),
    cmd(
        "session",
        "defrag",
        "trigger an online defragmentation on a mount",
        &[T_MOUNT],
        &[
            flag("analyze", FlagArg::None, "report fragmentation only"),
            flag(
                "poll-interval",
                FlagArg::Required("MS"),
                "poll period while waiting (default: 500)",
            ),
            flag(
                "threshold",
                FlagArg::Required("N"),
                "extent threshold (default: 4)",
            ),
            flag(
                "timeout",
                FlagArg::Required("S"),
                "give up after N seconds (default: 0 = forever)",
            ),
            flag("wait", FlagArg::None, "poll until the run finishes"),
        ],
        true,
        false,
    ),
    cmd(
        "session",
        "list",
        "report the lock state of images",
        &[opt("IMAGE...", "images to inspect (default: *.lock here)")],
        &[],
        false,
        false,
    ),
    cmd(
        "session",
        "mount",
        "mount a volume and run the FUSE event loop",
        &[T_IMAGE, T_MOUNT],
        &[
            flag(
                "max-auto-snapshots",
                FlagArg::Required("N"),
                "auto-snapshot retention (default: 10)",
            ),
            flag("no-auto-snapshot", FlagArg::None, "do not auto-snapshot"),
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            flag("read-only", FlagArg::None, "mount read-only"),
            flag(
                "snapshot",
                FlagArg::Required("NAME"),
                "mount a snapshot (implies --read-only)",
            ),
            VOL,
        ],
        true,
        false,
    ),
    cmd(
        "session",
        "shared-blocks",
        "count blocks of a path shared with clones or snapshots",
        &[T_MOUNT, req("PATH", "path inside the mount")],
        &[],
        false,
        false,
    ),
    cmd(
        "session",
        "status",
        "report online fsck and defrag status of a mount",
        &[T_MOUNT],
        &[],
        false,
        false,
    ),
    cmd(
        "session",
        "unmount",
        "unmount a live mountpoint",
        &[T_MOUNT],
        &[],
        true,
        true,
    ),
    // ── snapshot (§2.4) ──
    cmd(
        "snapshot",
        "create",
        "create a snapshot of a volume",
        &[T_IMAGE, req("NAME", "snapshot name")],
        &[VOL],
        true,
        false,
    ),
    cmd(
        "snapshot",
        "delete",
        "delete a snapshot and free its exclusive blocks",
        &[T_IMAGE, req("NAME", "snapshot name")],
        &[],
        true,
        true,
    ),
    cmd(
        "snapshot",
        "diff",
        "list changes between two snapshots",
        &[T_IMAGE],
        &[
            flag(
                "from",
                FlagArg::Required("NAME"),
                "older snapshot (required)",
            ),
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            flag(
                "to",
                FlagArg::Required("NAME|live"),
                "newer snapshot or `live` (required)",
            ),
        ],
        false,
        false,
    ),
    cmd(
        "snapshot",
        "history",
        "show snapshots that contain a path",
        &[T_IMAGE, opt("PATH", "absolute path inside the volume")],
        &[PASS_ENV, PASS_FD, PASS_FILE, PASS_INLINE],
        false,
        false,
    ),
    cmd(
        "snapshot",
        "list",
        "list snapshots",
        &[T_IMAGE],
        &[VOL],
        false,
        false,
    ),
    cmd(
        "snapshot",
        "restore",
        "restore a path from a snapshot into the live volume",
        &[
            T_IMAGE,
            req("SNAP_PATH", "absolute path inside the snapshot"),
            req("DEST_PATH", "absolute destination path in the volume"),
        ],
        &[
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            flag(
                "snapshot",
                FlagArg::Required("NAME"),
                "source snapshot (required)",
            ),
        ],
        true,
        false,
    ),
    cmd(
        "snapshot",
        "show",
        "show one snapshot record",
        &[T_IMAGE, req("NAME", "snapshot name")],
        &[],
        false,
        false,
    ),
    cmd(
        "snapshot",
        "space",
        "report the exclusive space of a snapshot",
        &[T_IMAGE, req("NAME", "snapshot name")],
        &[],
        false,
        false,
    ),
    // ── space (§2.6) ──
    cmd(
        "space",
        "defrag",
        "analyse or defragment a volume",
        &[T_IMAGE],
        &[
            flag("analyze", FlagArg::None, "report fragmentation only"),
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
            flag(
                "threshold",
                FlagArg::Required("N"),
                "extent threshold (default: 4)",
            ),
            VOL,
        ],
        true,
        // Destructive only without --analyze (§1.6); the parser applies that
        // exception, and `space::dispatch` re-checks `ctx.yes` for safety.
        true,
    ),
    cmd(
        "space",
        "trim",
        "punch holes for free blocks on the backing filesystem",
        &[T_IMAGE],
        &[PASS_ENV, PASS_FD, PASS_FILE, PASS_INLINE,
          flag("force", FlagArg::None,
               "trim even when the image has use-after-free blocks (destroys them)")],
        true,
        true,
    ),
    cmd(
        "space",
        "usage",
        "report capacity by container, volume or snapshot",
        &[T_IMAGE],
        &[flag(
            "by",
            FlagArg::Required("container|volume|snapshot"),
            "grouping (default: container)",
        )],
        false,
        false,
    ),
    // ── volume (§2.3) ──
    cmd(
        "volume",
        "create",
        "create a volume",
        &[T_IMAGE, req("NAME", "new volume name")],
        &[
            flag(
                "quota",
                FlagArg::Required("BLOCKS|SIZE"),
                "quota, 0 = unlimited",
            ),
            flag(
                "reserve",
                FlagArg::Required("BLOCKS|SIZE"),
                "reserve, 0 = none",
            ),
            flag("encrypt", FlagArg::None,
                 "give the new volume its own key (needs a passphrase)"),
            PASS_ENV,
            PASS_FD,
            PASS_FILE,
            PASS_INLINE,
        ],
        true,
        false,
    ),
    cmd(
        "volume",
        "delete",
        "delete an empty volume",
        &[T_IMAGE, req("NAME", "volume name")],
        &[PASS_ENV, PASS_FD, PASS_FILE, PASS_INLINE],
        true,
        true,
    ),
    cmd(
        "volume",
        "list",
        "list volumes",
        &[T_IMAGE],
        &[],
        false,
        false,
    ),
    cmd(
        "volume",
        "rename",
        "rename a volume",
        &[
            T_IMAGE,
            req("OLD", "current volume name"),
            req("NEW", "new volume name"),
        ],
        &[],
        true,
        false,
    ),
    cmd(
        "volume",
        "set",
        "set the quota or reserve of a volume",
        &[T_IMAGE, req("NAME", "volume name")],
        &[
            flag(
                "quota",
                FlagArg::Required("BLOCKS|SIZE"),
                "quota, 0 = unlimited",
            ),
            flag(
                "reserve",
                FlagArg::Required("BLOCKS|SIZE"),
                "reserve, 0 = none",
            ),
        ],
        true,
        false,
    ),
    cmd(
        "volume",
        "show",
        "show one volume record",
        &[T_IMAGE, req("NAME", "volume name")],
        &[],
        false,
        false,
    ),
];

/// The command spec for `object action`, or `None` when the pair is unknown.
pub fn find_command(object: &str, action: &str) -> Option<&'static CommandSpec> {
    COMMANDS
        .iter()
        .find(|c| c.object == object && c.action == action)
}

/// True when `object` names a known object.
pub fn is_object(object: &str) -> bool {
    COMMANDS.iter().any(|c| c.object == object)
}

/// Every object name, in registry order.
pub fn object_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = Vec::new();
    for c in COMMANDS {
        if !names.contains(&c.object) {
            names.push(c.object);
        }
    }
    names
}

/// Every action of `object`, in registry order.
pub fn action_names(object: &str) -> Vec<&'static str> {
    COMMANDS
        .iter()
        .filter(|c| c.object == object)
        .map(|c| c.action)
        .collect()
}

// ── Flags ──────────────────────────────────────────────────────────

/// Command flags of one invocation. Global flags never appear here — they are
/// stripped into [`Ctx`].
#[derive(Debug)]
pub struct Flags {
    entries: Vec<(String, Option<String>)>,
}

impl Flags {
    /// Build from parsed pairs. Public so object-module tests can construct an
    /// invocation without going through [`parse`].
    pub fn from_pairs(entries: Vec<(String, Option<String>)>) -> Flags {
        Flags { entries }
    }

    /// No flags at all.
    pub fn none() -> Flags {
        Flags {
            entries: Vec::new(),
        }
    }

    /// True when the flag was given, with or without a value.
    pub fn present(&self, name: &str) -> bool {
        self.entries.iter().any(|e| e.0 == name)
    }

    /// The flag's value, or `None` when the flag is absent or valueless.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.0 == name)
            .and_then(|e| e.1.as_deref())
    }

    /// The flag's value, or `ENG-E-0005` when it is missing.
    pub fn value_required(&self, name: &str) -> Result<&str, CtlError> {
        self.value(name).ok_or_else(|| {
            CtlError::usage("ENG-E-0005", format!("--{} is required", name))
                .ctx("flag", JsonValue::s(name))
        })
    }

    /// Parse the flag's value as `u64`.
    pub fn u64(&self, name: &str) -> Result<Option<u64>, CtlError> {
        match self.value(name) {
            None => Ok(None),
            Some(raw) => raw
                .trim()
                .parse::<u64>()
                .map(Some)
                .map_err(|_| bad_value(name, raw, "an unsigned integer")),
        }
    }

    /// Parse the flag's value as `usize`.
    pub fn usize(&self, name: &str) -> Result<Option<usize>, CtlError> {
        match self.value(name) {
            None => Ok(None),
            Some(raw) => raw
                .trim()
                .parse::<usize>()
                .map(Some)
                .map_err(|_| bad_value(name, raw, "an unsigned integer")),
        }
    }

    /// Parse the flag's value as `i32` (zstd levels are negative).
    pub fn i32(&self, name: &str) -> Result<Option<i32>, CtlError> {
        match self.value(name) {
            None => Ok(None),
            Some(raw) => raw
                .trim()
                .parse::<i32>()
                .map(Some)
                .map_err(|_| bad_value(name, raw, "an integer")),
        }
    }

    /// A bare integer is a block count; a suffixed value (`1G`, `512MiB`) is a
    /// byte count converted to blocks, rounded down (§2.1, §2.3).
    pub fn blocks(&self, name: &str) -> Result<Option<u64>, CtlError> {
        match self.value(name) {
            None => Ok(None),
            Some(raw) => {
                let (value, suffixed) = parse_size(name, raw)?;
                if suffixed {
                    Ok(Some(value / crate::block::BLOCK_SIZE as u64))
                } else {
                    Ok(Some(value))
                }
            }
        }
    }

    /// A bare integer or a suffixed value, always returned as bytes.
    pub fn bytes(&self, name: &str) -> Result<Option<u64>, CtlError> {
        match self.value(name) {
            None => Ok(None),
            Some(raw) => parse_size(name, raw).map(|(value, _)| Some(value)),
        }
    }

    /// The flag's value, restricted to `allowed`.
    pub fn choice(&self, name: &str, allowed: &[&str]) -> Result<Option<&str>, CtlError> {
        match self.value(name) {
            None => Ok(None),
            Some(raw) => {
                if allowed.contains(&raw) {
                    Ok(Some(raw))
                } else {
                    Err(bad_value(name, raw, &format!("one of {}", allowed.join(", "))))
                }
            }
        }
    }
}

/// `ENG-E-0004` for a flag value that does not parse (§1.3, §8).
fn bad_value(name: &str, raw: &str, expected: &str) -> CtlError {
    CtlError::usage(
        "ENG-E-0004",
        format!("--{}: '{}' is not {}", name, raw, expected),
    )
    .ctx("flag", JsonValue::s(name))
}

/// Parse `<int>[KMGT]i?B?` case-insensitively. Returns the value and whether a
/// unit suffix was present (a bare integer keeps its own meaning per caller).
fn parse_size(name: &str, raw: &str) -> Result<(u64, bool), CtlError> {
    let trimmed = raw.trim();
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return Err(bad_value(name, raw, "a size"));
    }
    let suffix = trimmed
        .get(digits.len()..)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let base: u64 = digits
        .parse()
        .map_err(|_| bad_value(name, raw, "a size in range"))?;
    let power: u32 = match suffix.as_str() {
        "" => return Ok((base, false)),
        "b" => 0,
        "k" | "kb" | "ki" | "kib" => 1,
        "m" | "mb" | "mi" | "mib" => 2,
        "g" | "gb" | "gi" | "gib" => 3,
        "t" | "tb" | "ti" | "tib" => 4,
        _ => return Err(bad_value(name, raw, "a size with a K/M/G/T suffix")),
    };
    let mut value = base;
    for _ in 0..power {
        value = value
            .checked_mul(1024)
            .ok_or_else(|| bad_value(name, raw, "a size in range"))?;
    }
    Ok((value, true))
}

// ── Invocation ─────────────────────────────────────────────────────

/// One validated command invocation.
#[derive(Debug)]
pub struct Invocation {
    pub object: String,
    pub action: String,
    pub targets: Vec<String>,
    pub flags: Flags,
    pub spec: &'static CommandSpec,
}

impl Invocation {
    /// Build directly from parts; `None` when the pair is not in [`COMMANDS`].
    /// Public so object-module tests need not go through [`parse`].
    pub fn new(
        object: &str,
        action: &str,
        targets: Vec<String>,
        flags: Flags,
    ) -> Option<Invocation> {
        find_command(object, action).map(|spec| Invocation {
            object: object.to_string(),
            action: action.to_string(),
            targets,
            flags,
            spec,
        })
    }

    /// `"<object> <action>"`, exactly as dispatched.
    pub fn command(&self) -> String {
        format!("{} {}", self.object, self.action)
    }

    /// One positional target, or `ENG-E-0005` when it was not given.
    pub fn target(&self, index: usize) -> Result<&str, CtlError> {
        match self.targets.get(index) {
            Some(t) => Ok(t.as_str()),
            None => {
                let name = self
                    .spec
                    .targets
                    .get(index)
                    .map(|t| t.name)
                    .unwrap_or("ARGUMENT");
                Err(CtlError::usage(
                    "ENG-E-0005",
                    format!("missing required argument <{}>", name),
                )
                .hint(usage_line(self.spec)))
            }
        }
    }

    /// One positional target, or `None`.
    pub fn target_opt(&self, index: usize) -> Option<&str> {
        self.targets.get(index).map(|t| t.as_str())
    }
}

// ── Context ────────────────────────────────────────────────────────

/// Everything the renderer and the object modules need beyond the invocation:
/// output selection, safety flags, and the diagnostic sink.
pub struct Ctx {
    pub format: Format,
    pub color: bool,
    pub quiet: bool,
    pub verbose: bool,
    pub compact: bool,
    pub yes: bool,
    pub dry_run: bool,
    /// `"<object> <action>"` — the envelope's `command` field.
    pub command: String,
    diagnostics: RefCell<Vec<Diagnostic>>,
}

impl Ctx {
    /// A context with the given command name and format; colour off, not
    /// quiet, not verbose. Fields are public, so callers (and tests) refine it.
    pub fn new(command: &str, format: Format) -> Ctx {
        Ctx {
            format,
            color: false,
            quiet: false,
            verbose: false,
            compact: false,
            yes: false,
            dry_run: false,
            command: command.to_string(),
            diagnostics: RefCell::new(Vec::new()),
        }
    }

    /// Record a prepared diagnostic.
    pub fn diag(&self, d: Diagnostic) {
        if let Ok(mut sink) = self.diagnostics.try_borrow_mut() {
            sink.push(d);
        }
    }

    /// Record an informational diagnostic.
    pub fn info(&self, code: &'static str, message: impl Into<String>) {
        self.diag(Diagnostic::new(code, Severity::Info, message));
    }

    /// Record a warning. A warning raises the envelope status to `warning`
    /// (exit 1) unless the command already failed.
    pub fn warn(&self, code: &'static str, message: impl Into<String>, hint: Option<String>) {
        let mut d = Diagnostic::new(code, Severity::Warning, message);
        if let Some(hint) = hint {
            d = d.hint(hint);
        }
        self.diag(d);
    }

    /// Record a warning carrying a JSON context object.
    pub fn warn_ctx(
        &self,
        code: &'static str,
        message: impl Into<String>,
        hint: Option<String>,
        context: JsonValue,
    ) {
        let mut d = Diagnostic::new(code, Severity::Warning, message);
        if let Some(hint) = hint {
            d = d.hint(hint);
        }
        if let JsonValue::Object(pairs) = context {
            for (key, value) in pairs {
                d = d.ctx(&key, value);
            }
        }
        self.diag(d);
    }

    /// Drain the sink, ordered errors → warnings → infos, emission order kept
    /// inside a severity (§3.1 rule 6).
    pub fn take_diagnostics(&self) -> Vec<Diagnostic> {
        let mut taken = match self.diagnostics.try_borrow_mut() {
            Ok(mut sink) => std::mem::take(&mut *sink),
            Err(_) => Vec::new(),
        };
        taken.sort_by_key(|d| d.severity);
        taken
    }

    /// True when at least one warning was recorded.
    pub fn has_warnings(&self) -> bool {
        match self.diagnostics.try_borrow() {
            Ok(sink) => sink.iter().any(|d| d.severity == Severity::Warning),
            Err(_) => false,
        }
    }

    /// True when the payload is a JSON envelope.
    pub fn is_json(&self) -> bool {
        self.format == Format::Json
    }

    /// stderr narration; silent under `--quiet` (§0.6).
    pub fn note(&self, msg: &str) {
        if !self.quiet {
            eprintln!("{}", msg);
        }
    }

    /// stderr narration; only under `--verbose`.
    pub fn trace(&self, msg: &str) {
        if self.verbose && !self.quiet {
            eprintln!("{}", msg);
        }
    }
}

// ── Parsing ────────────────────────────────────────────────────────

/// The four shapes an invocation can take (§1.2).
pub enum Parsed {
    /// `--help`, `-h` or the `help` sub-command, with the object/action seen.
    Help(Option<String>, Option<String>),
    Version,
    /// `--json-schema [<object> [<action>]]`.
    Schema(Option<String>, Option<String>),
    Command(Ctx, Invocation),
}

/// Split `--name=value` into its parts.
fn split_flag(body: &str) -> (&str, Option<&str>) {
    match body.find('=') {
        Some(idx) => {
            let name = body.get(..idx).unwrap_or("");
            let value = body.get(idx + 1..).unwrap_or("");
            (name, Some(value))
        }
        None => (body, None),
    }
}

/// The global flag named `name`, if any.
fn global_flag(name: &str) -> Option<&'static FlagSpec> {
    GLOBAL_FLAGS.iter().find(|f| f.name == name)
}

/// Pre-scan result: the mode flags plus the object/action they apply to.
struct Mode {
    help: bool,
    version: bool,
    schema: bool,
    object: Option<String>,
    action: Option<String>,
    format: Format,
    compact: bool,
}

/// Detect `--help` / `-h` / `--version` / `--json-schema` / `help` before the
/// full parse, so those forms never fail on an otherwise invalid invocation.
/// Only `--format` takes a value among the global flags, and command flags can
/// only follow the object/action pair, so the first two bare words are the
/// object and the action.
fn scan_mode(args: &[String]) -> Mode {
    let mut mode = Mode {
        help: false,
        version: false,
        schema: false,
        object: None,
        action: None,
        format: Format::Text,
        compact: false,
    };
    let mut end_of_flags = false;
    let mut idx = 0usize;
    while let Some(token) = args.get(idx) {
        idx += 1;
        if end_of_flags {
            record_positional(&mut mode, token);
            continue;
        }
        if token == "--" {
            end_of_flags = true;
            continue;
        }
        if token == "-h" {
            mode.help = true;
            continue;
        }
        if let Some(body) = token.strip_prefix("--") {
            let (name, inline) = split_flag(body);
            match name {
                "help" => mode.help = true,
                "version" => mode.version = true,
                "json-schema" => mode.schema = true,
                "compact" => mode.compact = true,
                "format" => {
                    let value = match inline {
                        Some(v) => Some(v.to_string()),
                        None => {
                            let next = args.get(idx).cloned();
                            idx += 1;
                            next
                        }
                    };
                    if value.as_deref() == Some("json") {
                        mode.format = Format::Json;
                    }
                }
                _ => {
                    // Skip the value of any other value-taking global flag so
                    // it is not mistaken for the object or the action.
                    if inline.is_none() {
                        if let Some(spec) = global_flag(name) {
                            if matches!(spec.arg, FlagArg::Required(_)) {
                                idx += 1;
                            }
                        }
                    }
                }
            }
            continue;
        }
        record_positional(&mut mode, token);
    }
    mode
}

/// Record a bare word as the object, the action, or `help`.
fn record_positional(mode: &mut Mode, token: &str) {
    if mode.object.is_none() {
        if token == "help" {
            mode.help = true;
        } else {
            mode.object = Some(token.to_string());
        }
    } else if mode.action.is_none() {
        mode.action = Some(token.to_string());
    }
}

/// The output format and `--compact` state of an invocation, for rendering the
/// `--version` and `--json-schema` short-circuits.
pub fn scan_output_format(argv: &[String]) -> (Format, bool) {
    let mode = scan_mode(argv.get(1..).unwrap_or(&[]));
    (mode.format, mode.compact)
}

/// Best-effort `"<object> <action>"` for an invocation that failed to parse,
/// so the error envelope still names the command the operator typed. Empty
/// when no object was given.
pub fn scan_command_name(argv: &[String]) -> String {
    let mode = scan_mode(argv.get(1..).unwrap_or(&[]));
    match (mode.object, mode.action) {
        (Some(object), Some(action)) => format!("{} {}", object, action),
        (Some(object), None) => object,
        _ => String::new(),
    }
}

/// Parse a full argv (including `argv[0]`) into a [`Parsed`].
pub fn parse(argv: &[String]) -> Result<Parsed, CtlError> {
    let args = argv.get(1..).unwrap_or(&[]);
    let mode = scan_mode(args);
    if mode.help {
        return Ok(Parsed::Help(mode.object, mode.action));
    }
    if mode.version {
        return Ok(Parsed::Version);
    }
    if mode.schema {
        return Ok(Parsed::Schema(mode.object, mode.action));
    }
    parse_command(args)
}

/// Parse an ordinary command invocation (no mode flag present).
fn parse_command(args: &[String]) -> Result<Parsed, CtlError> {
    let mut object: Option<String> = None;
    let mut action: Option<String> = None;
    let mut spec: Option<&'static CommandSpec> = None;
    let mut targets: Vec<String> = Vec::new();
    let mut command_flags: Vec<(String, Option<String>)> = Vec::new();
    let mut global: Vec<(String, Option<String>)> = Vec::new();
    let mut end_of_flags = false;
    let mut idx = 0usize;

    while let Some(token) = args.get(idx) {
        idx += 1;
        if !end_of_flags && token == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && token.starts_with('-') && token != "-" {
            let body = match token.strip_prefix("--") {
                Some(body) => body,
                None => {
                    return Err(CtlError::usage(
                        "ENG-E-0004",
                        format!("unknown flag '{}'", token),
                    )
                    .hint("only long flags are supported; `-h` is the sole short flag"))
                }
            };
            let (name, inline) = split_flag(body);
            if name.is_empty() {
                return Err(CtlError::usage(
                    "ENG-E-0004",
                    format!("unknown flag '{}'", token),
                ));
            }
            let (flag_spec, is_global) = match global_flag(name) {
                Some(spec) => (spec, true),
                None => match spec.and_then(|s| s.flags.iter().find(|f| f.name == name)) {
                    Some(spec) => (spec, false),
                    None => return Err(unknown_flag(name, spec)),
                },
            };
            let value = match (flag_spec.arg, inline) {
                (FlagArg::None, Some(_)) => {
                    return Err(CtlError::usage(
                        "ENG-E-0006",
                        format!("--{} takes no value", name),
                    )
                    .ctx("flag", JsonValue::s(name)))
                }
                (FlagArg::None, None) => None,
                (FlagArg::Required(_), Some(value)) => Some(value.to_string()),
                (FlagArg::Required(placeholder), None) => match args.get(idx) {
                    Some(next) => {
                        idx += 1;
                        Some(next.clone())
                    }
                    None => {
                        return Err(CtlError::usage(
                            "ENG-E-0005",
                            format!("--{} needs a value <{}>", name, placeholder),
                        )
                        .ctx("flag", JsonValue::s(name)))
                    }
                },
                (FlagArg::Optional(_), Some(value)) => Some(value.to_string()),
                (FlagArg::Optional(_), None) => match args.get(idx) {
                    Some(next) if !next.starts_with('-') => {
                        idx += 1;
                        Some(next.clone())
                    }
                    _ => None,
                },
            };
            let sink = if is_global {
                &mut global
            } else {
                &mut command_flags
            };
            if sink.iter().any(|e| e.0 == name) {
                return Err(CtlError::usage(
                    "ENG-E-0006",
                    format!("flag --{} specified more than once", name),
                )
                .ctx("flag", JsonValue::s(name)));
            }
            sink.push((name.to_string(), value));
            continue;
        }
        // Positional.
        if object.is_none() {
            object = Some(token.clone());
            continue;
        }
        if action.is_none() {
            let object_name = object.as_deref().unwrap_or("");
            match find_command(object_name, token) {
                Some(found) => {
                    spec = Some(found);
                    action = Some(token.clone());
                }
                None => return Err(unknown_action(object_name, token)),
            }
            continue;
        }
        targets.push(token.clone());
    }

    let object = match object {
        Some(object) => object,
        None => {
            return Err(CtlError::usage("ENG-E-0001", "no command given"));
        }
    };
    let action = match action {
        Some(action) => action,
        None => return Err(missing_action(&object)),
    };
    let spec = match spec {
        Some(spec) => spec,
        None => return Err(unknown_action(&object, &action)),
    };

    check_targets(spec, &targets)?;
    let flags = Flags::from_pairs(command_flags);
    let ctx = build_ctx(spec, &global, &flags)?;
    let invocation = Invocation {
        object,
        action,
        targets,
        flags,
        spec,
    };
    Ok(Parsed::Command(ctx, invocation))
}

/// `ENG-E-0004` for an unknown flag, hinting the command's own flag list.
fn unknown_flag(name: &str, spec: Option<&'static CommandSpec>) -> CtlError {
    let mut names: Vec<String> = GLOBAL_FLAGS.iter().map(|f| format!("--{}", f.name)).collect();
    if let Some(spec) = spec {
        for f in spec.flags {
            names.push(format!("--{}", f.name));
        }
    }
    names.sort();
    names.dedup();
    CtlError::usage("ENG-E-0004", format!("unknown flag '--{}'", name))
        .hint(format!("valid flags: {}", names.join(" ")))
        .ctx("flag", JsonValue::s(name))
}

/// `ENG-E-0003` for an unknown object or an unknown action of a known object.
fn unknown_action(object: &str, action: &str) -> CtlError {
    if is_object(object) {
        CtlError::usage(
            "ENG-E-0003",
            format!("unknown action '{}' for object '{}'", action, object),
        )
        .hint(format!(
            "actions of {}: {}",
            object,
            action_names(object).join(" ")
        ))
        .ctx("object", JsonValue::s(object))
        .ctx("action", JsonValue::s(action))
    } else {
        CtlError::usage("ENG-E-0003", format!("unknown object '{}'", object))
            .hint(format!("objects: {}", object_names().join(" ")))
            .ctx("object", JsonValue::s(object))
    }
}

/// `ENG-E-0003` when an object was given without an action.
fn missing_action(object: &str) -> CtlError {
    if is_object(object) {
        CtlError::usage(
            "ENG-E-0003",
            format!("object '{}' needs an action", object),
        )
        .hint(format!(
            "actions of {}: {}",
            object,
            action_names(object).join(" ")
        ))
        .ctx("object", JsonValue::s(object))
    } else {
        unknown_action(object, "")
    }
}

/// Positional count validation (§1.2, §5.3).
fn check_targets(spec: &'static CommandSpec, targets: &[String]) -> Result<(), CtlError> {
    let required = spec.targets.iter().filter(|t| t.required).count();
    if targets.len() < required {
        let missing = spec
            .targets
            .get(targets.len())
            .map(|t| t.name)
            .unwrap_or("ARGUMENT");
        return Err(CtlError::usage(
            "ENG-E-0005",
            format!("missing required argument <{}>", missing),
        )
        .hint(usage_line(spec)));
    }
    let variadic = spec.targets.last().map(|t| t.variadic()).unwrap_or(false);
    if !variadic && targets.len() > spec.targets.len() {
        return Err(CtlError::usage(
            "ENG-E-0010",
            format!(
                "{} takes at most {} positional argument(s), got {}",
                spec_command(spec),
                spec.targets.len(),
                targets.len()
            ),
        )
        .hint(usage_line(spec)));
    }
    Ok(())
}

/// Build the [`Ctx`] from the global flags, applying the §1.3 conflict rules.
fn build_ctx(
    spec: &'static CommandSpec,
    global: &[(String, Option<String>)],
    flags: &Flags,
) -> Result<Ctx, CtlError> {
    let present = |name: &str| global.iter().any(|e| e.0 == name);
    let value = |name: &str| {
        global
            .iter()
            .find(|e| e.0 == name)
            .and_then(|e| e.1.as_deref())
    };

    let format = match value("format") {
        None => Format::Text,
        Some("text") => Format::Text,
        Some("json") => Format::Json,
        Some(other) => {
            return Err(bad_value("format", other, "one of text, json"));
        }
    };
    let quiet = present("quiet");
    let verbose = present("verbose");
    if quiet && verbose {
        return Err(CtlError::usage(
            "ENG-E-0006",
            "--quiet and --verbose are mutually exclusive",
        ));
    }
    let compact = present("compact");
    if compact && format != Format::Json {
        return Err(CtlError::usage(
            "ENG-E-0006",
            "--compact requires --format json",
        ));
    }
    let dry_run = present("dry-run");
    if dry_run && !spec.mutating {
        return Err(CtlError::usage(
            "ENG-E-0007",
            format!("--dry-run does not apply to '{}'", spec_command(spec)),
        ));
    }
    let yes = present("yes");
    if spec.destructive && !yes && !dry_run && !destructive_exempt(spec, flags) {
        return Err(CtlError::usage(
            "ENG-E-0008",
            format!("'{}' is destructive and requires --yes", spec_command(spec)),
        )
        .hint(format!(
            "rerun with --yes, or with --dry-run to preview: {} --yes",
            usage_line(spec)
        )));
    }

    let mut ctx = Ctx::new(&spec_command(spec), format);
    ctx.color = color_allowed(present("no-color"), format == Format::Json);
    ctx.quiet = quiet;
    ctx.verbose = verbose;
    ctx.compact = compact;
    ctx.yes = yes;
    ctx.dry_run = dry_run;
    Ok(ctx)
}

/// The one documented exception to the destructive rule: `space defrag
/// --analyze` never mutates (§1.6, §2.6).
fn destructive_exempt(spec: &'static CommandSpec, flags: &Flags) -> bool {
    spec.object == "space" && spec.action == "defrag" && flags.present("analyze")
}

/// `"<object> <action>"` for a spec.
fn spec_command(spec: &CommandSpec) -> String {
    format!("{} {}", spec.object, spec.action)
}

/// The usage line of one command, e.g.
/// `engramctl volume set <IMAGE> <NAME> [flags]`.
fn usage_line(spec: &CommandSpec) -> String {
    let mut line = format!("engramctl {} {}", spec.object, spec.action);
    for target in spec.targets {
        if target.required {
            line.push_str(&format!(" <{}>", target.name));
        } else {
            line.push_str(&format!(" [{}]", target.name));
        }
    }
    if !spec.flags.is_empty() {
        line.push_str(" [flags]");
    }
    line
}

// ── Help rendering ─────────────────────────────────────────────────

/// Append `"  name<pad>text"` with no trailing whitespace.
fn help_row(out: &mut String, name: &str, text: &str, width: usize) {
    let mut line = String::from("  ");
    line.push_str(name);
    for _ in 0..width.saturating_sub(name.chars().count()) + 2 {
        line.push(' ');
    }
    line.push_str(text);
    out.push_str(line.trim_end());
    out.push('\n');
}

/// Render the flag block shared by every help page.
fn help_flags(out: &mut String, title: &str, flags: &[FlagSpec]) {
    if flags.is_empty() {
        return;
    }
    let labels: Vec<String> = flags
        .iter()
        .map(|f| match f.arg {
            FlagArg::None => format!("--{}", f.name),
            FlagArg::Required(placeholder) => format!("--{} <{}>", f.name, placeholder),
            FlagArg::Optional(placeholder) => format!("--{} [{}]", f.name, placeholder),
        })
        .collect();
    let width = labels.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    out.push('\n');
    out.push_str(title);
    out.push('\n');
    for (label, spec) in labels.iter().zip(flags.iter()) {
        help_row(out, label, spec.help, width);
    }
}

/// Deterministic help text for the whole tool, one object, or one action
/// (§5.3). Always ends with exactly one `\n`.
pub fn help_text(object: Option<&str>, action: Option<&str>) -> String {
    match (object, action) {
        (Some(object), Some(action)) => match find_command(object, action) {
            Some(spec) => action_help(spec),
            None => object_help(object),
        },
        (Some(object), None) => object_help(object),
        _ => tool_help(),
    }
}

/// Top-level help: objects and global flags.
fn tool_help() -> String {
    let mut out = String::new();
    out.push_str("engramctl <object> <action> [targets] [flags]\n");
    out.push('\n');
    out.push_str("ENGRAM-fs operator interface.\n");
    out.push('\n');
    out.push_str("Objects:\n");
    let width = OBJECTS
        .iter()
        .map(|(name, _)| name.chars().count())
        .max()
        .unwrap_or(0);
    for (name, summary) in OBJECTS {
        help_row(&mut out, name, summary, width);
    }
    help_flags(&mut out, "Global flags:", GLOBAL_FLAGS);
    out.push('\n');
    out.push_str("Run 'engramctl help <object>' for its actions.\n");
    out
}

/// Object help: the actions of one object.
fn object_help(object: &str) -> String {
    let actions: Vec<&'static CommandSpec> =
        COMMANDS.iter().filter(|c| c.object == object).collect();
    if actions.is_empty() {
        let mut out = String::new();
        out.push_str(&format!("Unknown object '{}'.\n", object));
        out.push('\n');
        out.push_str(&tool_help());
        return out;
    }
    let mut out = String::new();
    out.push_str(&format!("engramctl {} <action> [targets] [flags]\n", object));
    out.push('\n');
    out.push_str("Actions:\n");
    let width = actions
        .iter()
        .map(|c| c.action.chars().count())
        .max()
        .unwrap_or(0);
    for spec in &actions {
        help_row(&mut out, spec.action, spec.summary, width);
    }
    out.push('\n');
    out.push_str(&format!(
        "Run 'engramctl help {} <action>' for one action.\n",
        object
    ));
    out
}

/// Action help: usage line, summary, targets, flags, global flags.
fn action_help(spec: &'static CommandSpec) -> String {
    let mut out = String::new();
    out.push_str(&usage_line(spec));
    out.push('\n');
    out.push('\n');
    out.push_str(&format!("  {}\n", spec.summary));
    if !spec.targets.is_empty() {
        out.push('\n');
        out.push_str("Targets:\n");
        let width = spec
            .targets
            .iter()
            .map(|t| t.name.chars().count())
            .max()
            .unwrap_or(0);
        for target in spec.targets {
            help_row(&mut out, target.name, target.help, width);
        }
    }
    help_flags(&mut out, "Flags:", spec.flags);
    help_flags(&mut out, "Global flags:", GLOBAL_FLAGS);
    let mut kind: Vec<&str> = Vec::new();
    if spec.mutating {
        kind.push("mutating (supports --dry-run)");
    } else {
        kind.push("read-only");
    }
    if spec.destructive {
        kind.push("destructive (requires --yes)");
    }
    out.push('\n');
    out.push_str(&format!("Kind: {}\n", kind.join(", ")));
    out
}

#[cfg(test)]
#[path = "args_test.rs"]
mod tests;
