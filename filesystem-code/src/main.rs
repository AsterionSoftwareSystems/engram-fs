use std::env;
use std::process;

fn usage() {
    eprintln!("ENGRAM-fs — virtual filesystem with APFS-like structure");
    eprintln!();
    eprintln!("Usage:");
    eprintln!("  engram-fs mkfs                <image> <block_count> [--checksum-all]  Format a new image");
    eprintln!("  engram-fs mkfs --encrypt      <image> <block_count> <pass>    Format encrypted image");
    eprintln!("  engram-fs populate            <image>                         Add test files");
    eprintln!("  engram-fs mount               <image> <mountpoint> [--volume <name>] [--passphrase <p>] [--no-auto-snapshot]");
    eprintln!("  engram-fs mount-ro            <image> <mountpoint> [--volume <name>] [--passphrase <p>]");
    eprintln!("  engram-fs fsck                <image> [--passphrase <pass>]   Offline verification
  engram-fs rescue              <image> <outdir> [--report-only] [--into-existing]  Salvage files from an image with no valid checkpoint");
    eprintln!("  engram-fs checkpoint list     <image>                         List valid checkpoints");
    eprintln!("  engram-fs checkpoint rollback <image> <seq> --dry-run|--yes  Rollback to checkpoint (destructive)");
    eprintln!("  engram-fs snapshot create     <image> <name> [--volume <vol>] Create a snapshot");
    eprintln!("  engram-fs snapshot list       <image> [--volume <vol>]        List snapshots");
    eprintln!("  engram-fs snapshot delete     <image> <name> --dry-run|--yes  Delete a snapshot (destructive)");
    eprintln!("  engram-fs snapshot space      <image> <name>                  Show exclusive space
  engram-fs snapshot lock       <image> <name>                  Pin a snapshot against deletion
  engram-fs snapshot unlock     <image> <name>                  Release the pin");
    eprintln!("  engram-fs mount-snap          <image> <mp> <name>             Mount snapshot read-only");
    eprintln!("  engram-fs clone               <image> <src> <dest>            Clone file or directory");
    eprintln!("  engram-fs diff                 <image> --from <snap_a> --to <snap_b|live> [--passphrase P]");
    eprintln!("  engram-fs history             <image> [<path>] [--passphrase <p>]   Show snapshot history");
    eprintln!("  engram-fs restore             <image> --snapshot <name> <snap_path> <dest_path> [--passphrase P]");
    eprintln!("  engram-fs move                <image> vol:/path vol:/path      Move file between volumes");
    eprintln!("  engram-fs volume create       <image> <name> [--quota N] [--reserve N]");
    eprintln!("  engram-fs volume delete       <image> <name>                  Delete an empty volume");
    eprintln!("  engram-fs volume list         <image>                         List all volumes");
    eprintln!("  engram-fs volume rename       <image> <old> <new>             Rename a volume");
    eprintln!("  engram-fs volume set-quota    <image> <name> <blocks>         Set volume quota (0=unlimited)");
    eprintln!("  engram-fs volume set-reserve  <image> <name> <blocks>         Set volume reserve");
    eprintln!("  engram-fs compress            <image> <path> [--level N]      Compress a file offline");
    eprintln!("  engram-fs decompress          <image> <path>                  Decompress a file offline");
    eprintln!("  engram-fs scrub               <image> [--passphrase <pass>]   Verify data checksums (sampled)");
    eprintln!("  engram-fs scrub --full        <image> [--passphrase <pass>]   Verify all data checksums");
    eprintln!("  engram-fs scrub --rebuild-checksums <image> --passphrase <p>  Upgrade pre-8k checksums to cover stored bytes");
    eprintln!("  engram-fs scrub --resume      <image> [--passphrase <pass>]   Resume previous scrub");
    eprintln!("  engram-fs rekey               <image> <old_pass> <new_pass>   Change encryption passphrase");
    eprintln!("  engram-fs migrate             <image> --passphrase <p>       Migrate a v1-encrypted volume to the v2 key hierarchy");
    eprintln!("  engram-fs trim                <image> [--dry-run] [--force] [--passphrase <p>]  Reclaim backing file space");
    eprintln!("  engram-fs defrag --analyze    <image> [--volume <name>] [--passphrase <p>]");
    eprintln!("  engram-fs defrag              <image> [--threshold N] [--dry-run] [--volume <name>] [--passphrase <p>]");
    eprintln!("  engram-fs defrag --online     <mountpoint> [--threshold N] [--analyze]  Online defrag on mounted fs");
    eprintln!("  engram-fs label               <image> [<new-label>]            Read or set container label");
    eprintln!("  engram-fs send                <image> <snapshot> [--base <parent_snap>] [--volume <name>] [--passphrase <p>]");
    eprintln!("  engram-fs receive             <image> [--volume <name>] [--passphrase <p>]");
    eprintln!("  engram-fs info                <image>                         Show image summary");
}


/// The image path a mutating command targets, if this invocation mutates.
///
/// Read-only verbs (info, fsck, scrub, list, diff, history, send, defrag
/// --analyze, trim --dry-run) return None: they are safe against a live
/// mount because the FUSE server never writes the blocks they read without
/// checkpointing first, and a torn read only produces a false report.
fn mutating_target(args: &[String]) -> Option<&str> {
    let verb = args.get(1)?.as_str();
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let analyze = args.iter().any(|a| a == "--analyze");

    let image_at = |i: usize| args.get(i).map(|s| s.as_str());

    match verb {
        // mkfs reformats in place. Run against a mounted image it hands the
        // live FUSE server a superblock and bitmap describing a different
        // filesystem — the mount then allocates over its own data.
        // `mkfs [--encrypt] <image> ...`: the image is the first non-flag arg.
        "mkfs" => args.iter().skip(2).find(|a| !a.starts_with("--")).map(|s| s.as_str()),
        // <verb> <image> ...
        "populate" | "restore" | "receive" | "rekey" | "migrate" | "compress" | "decompress"
        | "move" | "clone" => image_at(2),
        "trim" => if dry_run { None } else { image_at(2) },
        "defrag" => if dry_run || analyze || args.get(2).map(|s| s.as_str()) == Some("--online") {
            None
        } else {
            // defrag [--flags] <image>
            args.iter().skip(2).find(|a| !a.starts_with("--")).map(|s| s.as_str())
        },
        "label" => if args.len() > 3 { image_at(2) } else { None }, // set, not read
        "fsck" => if args.iter().any(|a| a == "--repair") { image_at(2) } else { None },
        // <verb> <sub> <image> ...
        "snapshot" | "volume" | "checkpoint" => {
            let sub = args.get(2)?.as_str();
            let mutating = matches!(sub,
                "create" | "delete" | "rollback" | "rename" | "set-quota" | "set-reserve"
                | "lock" | "unlock");
            if mutating { image_at(3) } else { None }
        }
        _ => None,
    }
}

fn main() {
    env_logger::init();

    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        usage();
        process::exit(1);
    }

    // A live read-write mount owns the allocator and the checkpoint ring.
    // An offline command that writes while it is mounted is a second writer:
    // both hand out the same blocks. One gate for every mutating verb —
    // adding a command without adding it here fails safe (unguarded reads).
    if let Some(image) = mutating_target(&args) {
        if let Err(e) = engram_fs::fuse_fs::ensure_not_mounted(image) {
            eprintln!("Error: {}", e);
            process::exit(2);
        }
    }

    match args[1].as_str() {
        "mkfs" => {
            // Parse: mkfs <image> <block_count>
            //    or: mkfs --encrypt <image> <block_count> <passphrase>
            let encrypt = args.len() >= 3 && args[2] == "--encrypt";
            if encrypt {
                if args.len() != 6 {
                    eprintln!("Error: mkfs --encrypt requires <image> <block_count> <passphrase>");
                    usage();
                    process::exit(1);
                }
                let image = &args[3];
                let blocks: u64 = match args[4].parse() {
                    Ok(n) => n,
                    Err(_) => {
                        eprintln!("Error: invalid block count '{}'", args[4]);
                        process::exit(1);
                    }
                };
                let passphrase = args[5].as_bytes();
                if let Err(e) = engram_fs::fuse_fs::mkfs_encrypted(image, blocks, passphrase) {
                    eprintln!("mkfs --encrypt failed: {}", e);
                    process::exit(1);
                }
                eprintln!("Created encrypted {} ({} blocks, {} bytes)",
                    image, blocks, blocks * 4096);
            } else {
                // <image> <block_count> plus optional flags.
                if args.len() < 4 {
                    eprintln!("Error: mkfs requires <image> <block_count>");
                    usage();
                    process::exit(1);
                }
                let image = &args[2];
                let blocks: u64 = match args[3].parse() {
                    Ok(n) => n,
                    Err(_) => {
                        eprintln!("Error: invalid block count '{}'", args[3]);
                        process::exit(1);
                    }
                };
                let all = args.iter().any(|a| a == "--checksum-all");
                let r = if all {
                    engram_fs::fuse_fs::mkfs_checksummed(image, blocks)
                } else {
                    engram_fs::fuse_fs::mkfs(image, blocks)
                };
                if let Err(e) = r {
                    eprintln!("mkfs failed: {}", e);
                    process::exit(1);
                }
                eprintln!("Created {} ({} blocks, {} bytes){}",
                    image, blocks, blocks * 4096,
                    if all { ", every data block checksummed" } else { "" });
            }
        }
        "populate" => {
            if args.len() != 3 {
                eprintln!("Error: populate requires <image>");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            if let Err(e) = engram_fs::fuse_fs::populate_test_data(image) {
                eprintln!("populate failed: {}", e);
                process::exit(1);
            }
        }
        "mount" | "mount-ro" => {
            if args.len() < 4 {
                eprintln!("Error: {} requires <image> <mountpoint> [--volume <name>] [--passphrase <p>]", args[1]);
                usage();
                process::exit(1);
            }
            let image = &args[2];
            let mountpoint = &args[3];
            // Parse optional --volume <name>, --passphrase <pass>, --no-auto-snapshot
            let mut volume_name = "root".to_string();
            let mut passphrase: Option<String> = None;
            let mut auto_snapshot = true;
            let mut max_auto_snapshots: usize = 10;
            let mut i = 4;
            while i < args.len() {
                match args[i].as_str() {
                    "--volume" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --volume requires a name");
                            process::exit(1);
                        }
                        volume_name = args[i + 1].clone();
                        i += 2;
                    }
                    "--passphrase" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --passphrase requires a value");
                            process::exit(1);
                        }
                        passphrase = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "--no-auto-snapshot" => {
                        auto_snapshot = false;
                        i += 1;
                    }
                    "--max-auto-snapshots" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --max-auto-snapshots requires a number");
                            process::exit(1);
                        }
                        max_auto_snapshots = args[i + 1].parse().unwrap_or_else(|_| {
                            eprintln!("Error: --max-auto-snapshots must be a number");
                            process::exit(1);
                        });
                        i += 2;
                    }
                    other => {
                        eprintln!("Error: unknown flag '{}' for {}", other, args[1]);
                        process::exit(1);
                    }
                }
            }
            let pass_bytes = passphrase.as_ref().map(|p| p.as_bytes());
            let result = if args[1] == "mount-ro" {
                engram_fs::fuse_fs::mount_readonly_volume_with_passphrase(
                    image, mountpoint, &volume_name, pass_bytes)
            } else {
                engram_fs::fuse_fs::mount_readwrite_with_prune(
                    image, mountpoint, &volume_name, pass_bytes, auto_snapshot,
                    max_auto_snapshots)
            };
            if let Err(e) = result {
                eprintln!("{} failed: {}", args[1], e);
                process::exit(1);
            }
        }
        "rescue" => {
            // Parse: rescue <image> <outdir> [--report-only] [--into-existing]
            if args.len() < 4 {
                eprintln!("Error: rescue requires <image> <outdir> [--report-only] [--into-existing]");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            let outdir = &args[3];
            let mut opts = engram_fs::rescue::RescueOptions::default();
            for a in &args[4..] {
                match a.as_str() {
                    "--report-only" => opts.report_only = true,
                    "--into-existing" => opts.into_existing = true,
                    other => {
                        eprintln!("Error: unknown rescue flag '{}'", other);
                        process::exit(1);
                    }
                }
            }
            match engram_fs::rescue::rescue(
                std::path::Path::new(image), std::path::Path::new(outdir), &opts)
            {
                Ok(report) => {
                    eprint!("{}", report);
                    // A run that recovered nothing is not a success. Exit 3
                    // distinguishes "the image gave up nothing" from a usage
                    // error, so a recovery script can branch on it.
                    if report.refused.is_some() {
                        process::exit(3);
                    }
                    if opts.report_only {
                        // nothing written; the report above is the whole output
                    } else if report.files_written == 0 {
                        // Printing "Recovered into <dir>" over an empty
                        // directory reads as success. It is not.
                        eprintln!("\nNothing was recovered into {}.", outdir);
                        process::exit(3);
                    } else {
                        eprintln!("\nRecovered into {}/{} — see {}/MANIFEST.tsv for \
                                   per-file provenance.",
                                  outdir, "recovered", outdir);
                    }
                }
                Err(e) => {
                    eprintln!("rescue failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "fsck" => {
            // Parse: fsck <image> [--repair [--yes]] [--passphrase <pass>]
            if args.len() < 3 {
                eprintln!("Error: fsck requires <image> [--repair [--yes]] [--passphrase <pass>]");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            let remaining: Vec<&str> = args[3..].iter().map(|s| s.as_str()).collect();
            let repair = remaining.contains(&"--repair");
            let yes = remaining.contains(&"--yes");
            let passphrase = remaining.windows(2)
                .find(|w| w[0] == "--passphrase")
                .map(|w| w[1].to_string());

            if repair {
                match run_fsck_repair(image, yes, passphrase.as_deref()) {
                    Ok(clean) => process::exit(if clean { 0 } else { 1 }),
                    Err(e) => {
                        eprintln!("fsck repair failed: {}", e);
                        process::exit(2);
                    }
                }
            } else {
                match run_fsck(image, passphrase.as_deref()) {
                    Ok(clean) => process::exit(if clean { 0 } else { 1 }),
                    Err(e) => {
                        eprintln!("fsck failed: {}", e);
                        process::exit(2);
                    }
                }
            }
        }
        "checkpoint" => {
            if args.len() < 4 {
                eprintln!("Error: checkpoint requires a subcommand (list, rollback)");
                usage();
                process::exit(1);
            }
            match args[2].as_str() {
                "list" => {
                    let image = &args[3];
                    match run_checkpoint_list(image) {
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("checkpoint list failed: {}", e);
                            process::exit(1);
                        }
                    }
                }
                "rollback" => {
                    if args.len() < 5 {
                        eprintln!("Error: checkpoint rollback requires <image> <seq> [--dry-run] [--yes]");
                        usage();
                        process::exit(1);
                    }
                    let image = &args[3];
                    let seq: u64 = match args[4].parse() {
                        Ok(n) => n,
                        Err(_) => {
                            eprintln!("Error: invalid sequence number '{}'", args[4]);
                            process::exit(1);
                        }
                    };
                    if let Some(bad) = args[5..].iter()
                        .find(|a| a.as_str() != "--dry-run" && a.as_str() != "--yes")
                    {
                        eprintln!("Error: unknown checkpoint rollback flag '{}'", bad);
                        process::exit(1);
                    }
                    let dry_run = args[5..].iter().any(|a| a == "--dry-run");
                    let yes = args[5..].iter().any(|a| a == "--yes");
                    // Rollback discards every checkpoint newer than the target and
                    // frees the blocks only they referenced. There is no undo, so a
                    // bare invocation must not be the one that does it.
                    if !dry_run && !yes {
                        eprintln!("Error: checkpoint rollback is irreversible — everything written \
                                   after seq {} is discarded.", seq);
                        eprintln!("Preview it with --dry-run, then re-run with --yes to apply.");
                        process::exit(1);
                    }
                    match run_checkpoint_rollback(image, seq, dry_run) {
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("checkpoint rollback failed: {}", e);
                            process::exit(1);
                        }
                    }
                }
                sub => {
                    eprintln!("Unknown checkpoint subcommand: {}", sub);
                    usage();
                    process::exit(1);
                }
            }
        }
        "snapshot" => {
            if args.len() < 4 {
                eprintln!("Error: snapshot requires a subcommand (create, list, delete, space)");
                usage();
                process::exit(1);
            }
            match args[2].as_str() {
                "create" => {
                    // snapshot create <image> <name> [--volume <volname>]
                    if args.len() < 5 {
                        eprintln!("Error: snapshot create requires <image> <name> [--volume <volname>]");
                        usage();
                        process::exit(1);
                    }
                    let mut volume_name = "root".to_string();
                    let mut i = 5;
                    while i < args.len() {
                        if args[i] == "--volume" {
                            if i + 1 >= args.len() {
                                eprintln!("Error: --volume requires a name");
                                process::exit(1);
                            }
                            volume_name = args[i + 1].clone();
                            i += 2;
                        } else {
                            eprintln!("Unknown flag: {}", args[i]);
                            process::exit(1);
                        }
                    }
                    match run_snapshot_create(&args[3], &args[4], &volume_name) {
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("snapshot create failed: {}", e);
                            process::exit(1);
                        }
                    }
                }
                "list" => {
                    // snapshot list <image> [--volume <volname>]
                    let mut volume_filter: Option<String> = None;
                    let mut i = 4;
                    while i < args.len() {
                        if args[i] == "--volume" {
                            if i + 1 >= args.len() {
                                eprintln!("Error: --volume requires a name");
                                process::exit(1);
                            }
                            volume_filter = Some(args[i + 1].clone());
                            i += 2;
                        } else {
                            eprintln!("Unknown flag: {}", args[i]);
                            process::exit(1);
                        }
                    }
                    match run_snapshot_list(&args[3], volume_filter.as_deref()) {
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("snapshot list failed: {}", e);
                            process::exit(1);
                        }
                    }
                }
                "delete" => {
                    if args.len() < 5 {
                        eprintln!("Error: snapshot delete requires <image> <name> [--dry-run] [--yes]");
                        usage();
                        process::exit(1);
                    }
                    if let Some(bad) = args[5..].iter()
                        .find(|a| a.as_str() != "--dry-run" && a.as_str() != "--yes")
                    {
                        eprintln!("Error: unknown snapshot delete flag '{}'", bad);
                        process::exit(1);
                    }
                    let dry_run = args[5..].iter().any(|a| a == "--dry-run");
                    let yes = args[5..].iter().any(|a| a == "--yes");
                    // Deleting a snapshot frees the blocks only it referenced.
                    // Nothing else in the image still points at that state.
                    if !dry_run && !yes {
                        eprintln!("Error: snapshot delete is irreversible — the point-in-time \
                                   state of '{}' cannot be recovered.", args[4]);
                        eprintln!("Preview it with --dry-run, then re-run with --yes to apply.");
                        process::exit(1);
                    }
                    match run_snapshot_delete(&args[3], &args[4], dry_run) {
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("snapshot delete failed: {}", e);
                            process::exit(1);
                        }
                    }
                }
                "lock" | "unlock" => {
                    if args.len() != 5 {
                        eprintln!("Error: snapshot {} requires <image> <name>", args[2]);
                        usage();
                        process::exit(1);
                    }
                    let want = args[2] == "lock";
                    match run_snapshot_lock(&args[3], &args[4], want) {
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("snapshot {} failed: {}", args[2], e);
                            process::exit(1);
                        }
                    }
                }
                "space" => {
                    if args.len() != 5 {
                        eprintln!("Error: snapshot space requires <image> <name>");
                        usage();
                        process::exit(1);
                    }
                    match run_snapshot_space(&args[3], &args[4]) {
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("snapshot space failed: {}", e);
                            process::exit(1);
                        }
                    }
                }
                sub => {
                    eprintln!("Unknown snapshot subcommand: {}", sub);
                    usage();
                    process::exit(1);
                }
            }
        }
        "mount-snap" => {
            if args.len() != 5 {
                eprintln!("Error: mount-snap requires <image> <mountpoint> <name>");
                usage();
                process::exit(1);
            }
            let result = engram_fs::fuse_fs::mount_snapshot(&args[2], &args[3], &args[4]);
            if let Err(e) = result {
                eprintln!("mount-snap failed: {}", e);
                process::exit(1);
            }
        }
        "clone" => {
            if args.len() != 5 {
                eprintln!("Error: clone requires <image> <src_path> <dest_path>");
                usage();
                process::exit(1);
            }
            match run_clone(&args[2], &args[3], &args[4]) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("clone failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "diff" => {
            // diff <image> --from <snap_a> --to <snap_b|live> [--passphrase <p>]
            if args.len() < 6 {
                eprintln!("Error: diff requires <image> --from <snap_a> --to <snap_b|live>");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            let mut from_name: Option<String> = None;
            let mut to_name: Option<String> = None;
            let mut passphrase: Option<String> = None;
            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--from" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --from requires a snapshot name");
                            process::exit(1);
                        }
                        from_name = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "--to" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --to requires a snapshot name or 'live'");
                            process::exit(1);
                        }
                        to_name = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "--passphrase" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --passphrase requires a value");
                            process::exit(1);
                        }
                        passphrase = Some(args[i + 1].clone());
                        i += 2;
                    }
                    other => {
                        eprintln!("Error: unknown flag '{}' for diff", other);
                        process::exit(1);
                    }
                }
            }
            let from = match from_name {
                Some(n) => n,
                None => {
                    eprintln!("Error: --from <snap_name> is required");
                    usage();
                    process::exit(1);
                }
            };
            let to = match to_name {
                Some(n) => n,
                None => {
                    eprintln!("Error: --to <snap_name|live> is required");
                    usage();
                    process::exit(1);
                }
            };
            match run_diff(image, &from, &to, passphrase.as_deref()) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("diff failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "history" => {
            // history <image> [<path>] [--passphrase <p>]
            if args.len() < 3 {
                eprintln!("Error: history requires <image> [<path>] [--passphrase <p>]");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            let mut file_path: Option<String> = None;
            let mut passphrase: Option<String> = None;
            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--passphrase" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --passphrase requires a value");
                            process::exit(1);
                        }
                        passphrase = Some(args[i + 1].clone());
                        i += 2;
                    }
                    other if !other.starts_with("--") => {
                        file_path = Some(other.to_string());
                        i += 1;
                    }
                    other => {
                        eprintln!("Error: unknown flag '{}' for history", other);
                        process::exit(1);
                    }
                }
            }
            match run_history(image, file_path.as_deref(), passphrase.as_deref()) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("history failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "restore" => {
            // restore <image> --snapshot <name> <snap_path> <dest_path> [--passphrase <p>]
            if args.len() < 6 {
                eprintln!("Error: restore requires <image> --snapshot <name> <snap_path> <dest_path>");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            let mut snapshot_name: Option<String> = None;
            let mut passphrase: Option<String> = None;
            let mut positional = Vec::new();
            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--snapshot" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --snapshot requires a name");
                            process::exit(1);
                        }
                        snapshot_name = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "--passphrase" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --passphrase requires a value");
                            process::exit(1);
                        }
                        passphrase = Some(args[i + 1].clone());
                        i += 2;
                    }
                    _ => {
                        positional.push(args[i].clone());
                        i += 1;
                    }
                }
            }
            let snap_name = match snapshot_name {
                Some(n) => n,
                None => {
                    eprintln!("Error: --snapshot <name> is required");
                    usage();
                    process::exit(1);
                }
            };
            if positional.len() != 2 {
                eprintln!("Error: restore requires <snap_path> <dest_path>");
                usage();
                process::exit(1);
            }
            match run_restore(image, &snap_name, &positional[0], &positional[1], passphrase.as_deref()) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("restore failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "move" => {
            // move <image> volA:/path volB:/path
            if args.len() != 5 {
                eprintln!("Error: move requires <image> <src_vol:path> <dst_vol:path>");
                usage();
                process::exit(1);
            }
            match run_move(&args[2], &args[3], &args[4]) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("move failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "volume" => {
            if args.len() < 4 {
                eprintln!("Error: volume requires a subcommand (create, delete, list)");
                usage();
                process::exit(1);
            }
            match args[2].as_str() {
                "create" => {
                    if args.len() < 5 {
                        eprintln!("Error: volume create requires <image> <name> [--quota N] [--reserve N]");
                        usage();
                        process::exit(1);
                    }
                    let image = &args[3];
                    let name = &args[4];
                    // Parse optional --quota and --reserve flags.
                    let mut quota: u64 = 0;
                    let mut reserve: u64 = 0;
                    let mut passphrase: Option<String> = None;
                    let mut i = 5;
                    while i + 1 < args.len() {
                        match args[i].as_str() {
                            "--passphrase" => {
                                passphrase = Some(args[i + 1].clone());
                                i += 2;
                            }
                            "--quota" => {
                                quota = args[i + 1].parse().unwrap_or_else(|_| {
                                    eprintln!("Error: invalid quota value '{}'", args[i + 1]);
                                    process::exit(1);
                                });
                                i += 2;
                            }
                            "--reserve" => {
                                reserve = args[i + 1].parse().unwrap_or_else(|_| {
                                    eprintln!("Error: invalid reserve value '{}'", args[i + 1]);
                                    process::exit(1);
                                });
                                i += 2;
                            }
                            other => {
                                eprintln!("Error: unknown flag '{}' for volume create", other);
                                usage();
                                process::exit(1);
                            }
                        }
                    }
                    if let Err(e) = engram_fs::fuse_fs::volume_create(image, name, quota, reserve, passphrase.as_deref().map(|p| p.as_bytes())) {
                        eprintln!("volume create failed: {}", e);
                        process::exit(1);
                    }
                }
                "delete" => {
                    if args.len() < 5 {
                        eprintln!("Error: volume delete requires <image> <name> [--passphrase P]");
                        usage();
                        process::exit(1);
                    }
                    let mut passphrase: Option<String> = None;
                    let mut i = 5;
                    while i + 1 < args.len() {
                        match args[i].as_str() {
                            "--passphrase" => {
                                passphrase = Some(args[i + 1].clone());
                                i += 2;
                            }
                            other => {
                                eprintln!("Error: unknown flag '{}' for volume delete", other);
                                usage();
                                process::exit(1);
                            }
                        }
                    }
                    if let Err(e) = engram_fs::fuse_fs::volume_delete(
                        &args[3], &args[4],
                        passphrase.as_deref().map(|p| p.as_bytes())) {
                        eprintln!("volume delete failed: {}", e);
                        process::exit(1);
                    }
                }
                "list" => {
                    if args.len() != 4 {
                        eprintln!("Error: volume list requires <image>");
                        usage();
                        process::exit(1);
                    }
                    if let Err(e) = engram_fs::fuse_fs::volume_list(&args[3]) {
                        eprintln!("volume list failed: {}", e);
                        process::exit(1);
                    }
                }
                "set-quota" => {
                    if args.len() != 6 {
                        eprintln!("Error: volume set-quota requires <image> <name> <blocks>");
                        usage();
                        process::exit(1);
                    }
                    let blocks: u64 = args[5].parse().unwrap_or_else(|_| {
                        eprintln!("Error: invalid block count '{}'", args[5]);
                        process::exit(1);
                    });
                    match run_volume_set_quota(&args[3], &args[4], blocks) {
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("volume set-quota failed: {}", e);
                            process::exit(1);
                        }
                    }
                }
                "set-reserve" => {
                    if args.len() != 6 {
                        eprintln!("Error: volume set-reserve requires <image> <name> <blocks>");
                        usage();
                        process::exit(1);
                    }
                    let blocks: u64 = args[5].parse().unwrap_or_else(|_| {
                        eprintln!("Error: invalid block count '{}'", args[5]);
                        process::exit(1);
                    });
                    match run_volume_set_reserve(&args[3], &args[4], blocks) {
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("volume set-reserve failed: {}", e);
                            process::exit(1);
                        }
                    }
                }
                "rename" => {
                    if args.len() != 6 {
                        eprintln!("Error: volume rename requires <image> <old_name> <new_name>");
                        usage();
                        process::exit(1);
                    }
                    match run_volume_rename(&args[3], &args[4], &args[5]) {
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("volume rename failed: {}", e);
                            process::exit(1);
                        }
                    }
                }
                sub => {
                    eprintln!("Unknown volume subcommand: {}", sub);
                    usage();
                    process::exit(1);
                }
            }
        }
        "compress" => {
            if args.len() < 4 {
                eprintln!("Error: compress requires <image> <path> [--level N]");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            let path = &args[3];
            // Parse optional --level N
            let mut level: i32 = 3; // DEFAULT_ZSTD_LEVEL
            if args.len() >= 6 && args[4] == "--level" {
                level = match args[5].parse() {
                    Ok(n) => n,
                    Err(_) => {
                        eprintln!("Error: invalid compression level '{}'", args[5]);
                        process::exit(1);
                    }
                };
            }
            match engram_fs::fuse_fs::compress_file(image, path, level) {
                Ok(stats) => {
                    if stats.blocks_after < stats.blocks_before || stats.original_size == 0 {
                        eprintln!("Compressed '{}': {} → {} bytes ({:.1}x), {} → {} blocks",
                            path, stats.original_size, stats.compressed_size,
                            if stats.compressed_size > 0 { stats.original_size as f64 / stats.compressed_size as f64 } else { 1.0 },
                            stats.blocks_before, stats.blocks_after);
                    } else {
                        eprintln!("Not compressed '{}': ratio {:.2} — file is not compressible",
                            path, stats.ratio);
                    }
                }
                Err(e) => {
                    eprintln!("compress failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "decompress" => {
            if args.len() != 4 {
                eprintln!("Error: decompress requires <image> <path>");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            let path = &args[3];
            match engram_fs::fuse_fs::decompress_file(image, path) {
                Ok(()) => {
                    eprintln!("Decompressed '{}'", path);
                }
                Err(e) => {
                    eprintln!("decompress failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "scrub" => {
            // Parse: scrub [--full|--resume] <image> [--passphrase <pass>]
            let mut full = false;
            let mut resume = false;
            let mut image_idx = 2;

            let mut rebuild = false;
            // Check for --full, --resume or --rebuild-checksums as first flag
            if args.len() >= 3 && args[2] == "--full" {
                full = true;
                image_idx = 3;
            } else if args.len() >= 3 && args[2] == "--resume" {
                resume = true;
                image_idx = 3;
            } else if args.len() >= 3 && args[2] == "--rebuild-checksums" {
                rebuild = true;
                image_idx = 3;
            }

            if image_idx >= args.len() {
                eprintln!("Error: scrub requires <image> [--passphrase <pass>]");
                usage();
                process::exit(1);
            }

            let image = args[image_idx].clone();

            // Parse optional --passphrase after image
            let passphrase = if image_idx + 2 < args.len() && args[image_idx + 1] == "--passphrase" {
                Some(args[image_idx + 2].clone())
            } else {
                None
            };

            if rebuild {
                match run_rebuild_checksums(&image, passphrase.as_deref()) {
                    Ok(()) => process::exit(0),
                    Err(e) => {
                        eprintln!("rebuild-checksums failed: {}", e);
                        process::exit(2);
                    }
                }
            }
            match run_scrub(&image, full, resume, passphrase.as_deref()) {
                Ok(clean) => process::exit(if clean { 0 } else { 1 }),
                Err(e) => {
                    eprintln!("scrub failed: {}", e);
                    process::exit(2);
                }
            }
        }
        "info" => {
            if args.len() != 3 {
                eprintln!("Error: info requires <image>");
                usage();
                process::exit(1);
            }
            match run_info(&args[2]) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("info failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "rekey" => {
            if args.len() != 5 {
                eprintln!("Error: rekey requires <image> <old_passphrase> <new_passphrase>");
                usage();
                process::exit(1);
            }
            match run_rekey(&args[2], &args[3], &args[4]) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("rekey failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "migrate" => {
            if args.len() != 5 || args[3] != "--passphrase" {
                eprintln!("Error: migrate requires <image> --passphrase <p>");
                usage();
                process::exit(1);
            }
            match run_migrate(&args[2], &args[4]) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("migrate failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "defrag" => {
            if args.len() < 3 {
                eprintln!("Error: defrag requires <image> or --online <mountpoint>");
                usage();
                process::exit(1);
            }
            let mut analyze_only = false;
            let mut dry_run = false;
            let mut online = false;
            let mut threshold = engram_fs::defrag::DEFAULT_THRESHOLD;
            let mut volume_name = "root".to_string();
            let mut passphrase: Option<String> = None;
            // The positional argument is the first thing that is not a flag,
            // wherever it sits. The usage line puts --online before the
            // mountpoint, and taking args[2] as the target meant the
            // documented invocation parsed "--online" as the image and then
            // rejected the real mountpoint as an unknown flag.
            for a in &args[2..] {
                if a == "--online" { online = true; }
            }
            let image = args[2..]
                .iter()
                .zip(args[1..].iter())
                .find(|(a, prev)| {
                    !a.starts_with("--")
                        && !matches!(prev.as_str(), "--threshold" | "--volume" | "--passphrase")
                })
                .map(|(a, _)| a.clone())
                .unwrap_or_else(|| {
                    eprintln!("Error: defrag requires <image> or --online <mountpoint>");
                    process::exit(1);
                });
            let image = &image;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--analyze" => { analyze_only = true; i += 1; }
                    "--dry-run" => { dry_run = true; i += 1; }
                    "--online" => { online = true; i += 1; }
                    "--threshold" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --threshold requires a value");
                            process::exit(1);
                        }
                        threshold = args[i + 1].parse().unwrap_or_else(|_| {
                            eprintln!("Error: invalid threshold: {}", args[i + 1]);
                            process::exit(1);
                        });
                        i += 2;
                    }
                    "--volume" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --volume requires a name");
                            process::exit(1);
                        }
                        volume_name = args[i + 1].clone();
                        i += 2;
                    }
                    "--passphrase" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --passphrase requires a value");
                            process::exit(1);
                        }
                        passphrase = Some(args[i + 1].clone());
                        i += 2;
                    }
                    other if other.starts_with("--") => {
                        eprintln!("Unknown flag: {}", other);
                        usage();
                        process::exit(1);
                    }
                    // The positional target, already resolved above.
                    _ => { i += 1; }
                }
            }
            if online {
                match run_defrag_online(image, threshold, analyze_only) {
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("online defrag failed: {}", e);
                        process::exit(1);
                    }
                }
            } else {
                match run_defrag(image, analyze_only, dry_run, threshold, &volume_name, passphrase.as_deref()) {
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("defrag failed: {}", e);
                        process::exit(1);
                    }
                }
            }
        }
        "trim" => {
            if args.len() < 3 {
                eprintln!("Error: trim requires <image>");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            let mut dry_run = false;
            let mut force = false;
            let mut passphrase: Option<String> = None;
            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--dry-run" => { dry_run = true; i += 1; }
                    "--force" => { force = true; i += 1; }
                    "--passphrase" => {
                        if i + 1 >= args.len() {
                            eprintln!("Error: --passphrase requires a value");
                            process::exit(1);
                        }
                        passphrase = Some(args[i + 1].clone());
                        i += 2;
                    }
                    other => {
                        eprintln!("Unknown flag: {}", other);
                        usage();
                        process::exit(1);
                    }
                }
            }
            match run_trim(image, dry_run, force, passphrase.as_deref()) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("trim failed: {}", e);
                    process::exit(1);
                }
            }
        }
        "label" => {
            if args.len() < 3 {
                eprintln!("Error: label requires <image> [<new-label>]");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            if args.len() == 3 {
                match run_label_read(image) {
                    Ok(_) => {}
                    Err(e) => { eprintln!("label failed: {}", e); process::exit(1); }
                }
            } else {
                let label = args[3..].join(" ");
                match run_label_set(image, &label) {
                    Ok(_) => {}
                    Err(e) => { eprintln!("label failed: {}", e); process::exit(1); }
                }
            }
        }
        "send" => {
            if args.len() < 4 {
                eprintln!("Error: send requires <image> <snapshot> [--base <parent_snap>] [--volume <name>] [--passphrase <p>]");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            let snap_name = &args[3];
            let mut base_snap: Option<String> = None;
            let mut volume_name = "root".to_string();
            let mut passphrase: Option<String> = None;
            let mut i = 4;
            while i < args.len() {
                match args[i].as_str() {
                    "--base" => { base_snap = Some(args[i + 1].clone()); i += 2; }
                    "--volume" => { volume_name = args[i + 1].clone(); i += 2; }
                    "--passphrase" => { passphrase = Some(args[i + 1].clone()); i += 2; }
                    _ => { eprintln!("Unknown flag: {}", args[i]); process::exit(1); }
                }
            }
            match run_send(image, snap_name, base_snap.as_deref(), &volume_name, passphrase.as_deref()) {
                Ok(_) => {}
                Err(e) => { eprintln!("send failed: {}", e); process::exit(1); }
            }
        }
        "receive" => {
            if args.len() < 3 {
                eprintln!("Error: receive requires <image> [--volume <name>] [--passphrase <p>]");
                usage();
                process::exit(1);
            }
            let image = &args[2];
            let mut volume_name = "root".to_string();
            let mut passphrase: Option<String> = None;
            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--volume" => { volume_name = args[i + 1].clone(); i += 2; }
                    "--passphrase" => { passphrase = Some(args[i + 1].clone()); i += 2; }
                    _ => { eprintln!("Unknown flag: {}", args[i]); process::exit(1); }
                }
            }
            match run_receive(image, &volume_name, passphrase.as_deref()) {
                Ok(_) => {}
                Err(e) => { eprintln!("receive failed: {}", e); process::exit(1); }
            }
        }
        _ => {
            eprintln!("Unknown command: {}", args[1]);
            usage();
            process::exit(1);
        }
    }
}

// ── Diagnostic tool helpers ─────────────────────────────────────────

fn open_image(image: &str) -> Result<(
    engram_fs::block::BlockDevice,
    engram_fs::allocator::Allocator,
    engram_fs::superblock::Superblock,
), String> {
    open_image_with_passphrase(image, None)
}

fn open_image_with_passphrase(image: &str, passphrase: Option<&str>) -> Result<(
    engram_fs::block::BlockDevice,
    engram_fs::allocator::Allocator,
    engram_fs::superblock::Superblock,
), String> {
    use std::path::Path;
    use engram_fs::block::BlockDevice;
    use engram_fs::checkpoint::checkpoint_recover;
    use engram_fs::allocator::Allocator;

    let path = Path::new(image);
    let mut dev = BlockDevice::open(path)
        .map_err(|e| format!("open image: {}", e))?;
    let sb = checkpoint_recover(&mut dev)
        .map_err(|e| format!("recover checkpoint: {}", e))?;

    // Load allocator BEFORE installing VEK. Container metadata (bitmap,
    // CIB, refcount tree) is always written as plaintext, so it must
    // be read without encryption active.
    let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start)
        .map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);

    // If a passphrase was provided, try it against every volume-wide
    // encrypted volume until one opens, catalog order. It used to be tried
    // against the volume named "root" and nothing else: a container whose
    // encrypted volume had any other name demanded a passphrase, accepted
    // it, and never applied it — the walk then reported the volume's intact
    // trees as fletcher64 corruption.
    //
    // One passphrase still unlocks ONE volume (the device installs it in
    // slot 1); the per-volume walk skips the others by receipt and names
    // them unverified.
    if let Some(pass) = passphrase {
        let mut last_err: Option<String> = None;
        let names: Vec<String> = {
            let container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
            if sb.volume_catalog_root != 0 {
                let catalog = engram_fs::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
                catalog.list(&dev, &container_omap)
                    .map_err(|e| format!("list volumes: {}", e))?
                    .into_iter()
                    .filter(|r| r.encrypted)
                    .map(|r| r.name)
                    .collect()
            } else {
                vec!["root".to_string()]
            }
        };
        for name in names {
            let (record, _) = engram_fs::fuse_fs::load_volume(&dev, &sb, &name, false)?;
            if !record.encrypted {
                continue;
            }
            match engram_fs::fuse_fs::unlock_volume(&dev, &record, pass.as_bytes()) {
                Ok(_) => { last_err = None; break; }
                Err(e) => { last_err = Some(e); }
            }
        }
        if let Some(e) = last_err {
            return Err(e);
        }
    }

    Ok((dev, alloc, sb))
}

/// Every volume-wide-encrypted volume in the image, as (name, mode) pairs.
///
/// Opens its own read-only view of the image so the answer never depends on
/// whether a VEK is already installed on the caller's device — the catalog it
/// reads is plaintext only while no key is active.
///
/// This used to return the FIRST such volume's mode and stop. That was exact
/// when no command could create a second encrypted volume; once that guard is
/// lifted, "the first" silently un-gates every volume after it — fsck would
/// demand a credential and name a volume, while the image held two.
fn volume_wide_encrypted_volumes(image: &str) -> Result<Vec<(String, u8)>, String> {
    use std::path::Path;
    use engram_fs::block::BlockDevice;
    use engram_fs::checkpoint::checkpoint_recover;
    use engram_fs::volume::VolumeCatalog;

    let mut dev = BlockDevice::open(Path::new(image))
        .map_err(|e| format!("open image: {}", e))?;
    let sb = checkpoint_recover(&mut dev)
        .map_err(|e| format!("recover checkpoint: {}", e))?;

    // Pre-catalog images have no volume records, so no per-volume encryption.
    if sb.volume_catalog_root == 0 {
        return Ok(Vec::new());
    }

    let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    let container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let volumes = catalog.list(&dev, &container_omap)
        .map_err(|e| format!("list volumes: {}", e))?;
    // Mirror `unlock_volume`'s own test rather than `== 1`: it installs a device
    // key for every encrypted volume whose mode is not per-file, and
    // `mkfs --encrypt` left the mode byte at 0 on legacy images. Keying off
    // `== 1` would miss those images. Per-file modes (2 and 4) are excluded:
    // their VEK belongs to the Volume layer, not the device — but mode 3
    // (volume-wide v2) needs the passphrase gate exactly like mode 1.
    Ok(volumes.iter()
        .filter(|v| v.encrypted && v.encryption_mode != 2 && v.encryption_mode != 4)
        .map(|v| (v.name.clone(), v.encryption_mode))
        .collect())
}

/// Refuse offline verification of a volume-wide-encrypted image.
///
/// Under mode 1 the VEK is one global switch on the BlockDevice, but above
/// `encrypt_start` the image holds two classes of block: container metadata
/// (volume catalog, container omap, refcount and checksum trees, bitmap),
/// written plaintext with the key taken, and volume metadata plus data,
/// written as ciphertext. fsck and scrub walk both in a single pass, so
/// whichever way the switch is set roughly half their reads decode to noise
/// and they report corruption that does not exist. That report is not merely
/// useless: acting on it with `--repair --yes` frees live blocks it misread as
/// orphans. Reading each class with the right key state is a change inside
/// fsck/scrub, not something the CLI can arrange, so the CLI refuses instead
/// of printing a verdict nobody should trust.

/// The inner guard: even once the refusal lifts, a verdict reached without the
/// volume key is a verdict about half the image.
///
/// This used to refuse outright, and the reason it gave was true at the time:
/// container metadata was plaintext, volume metadata was ciphertext, and the
/// device key was all-or-nothing, so half of every walk read noise and
/// `fsck --repair` would have freed live blocks it misread as orphans.
///
/// The class is per-block now — its owner declares it — so both halves are
/// readable in one pass. What is still true is that the VOLUME half needs the
/// passphrase: without it fsck can walk the container and nothing else, and a
/// verdict from half a walk is the same trap under a friendlier name.
fn require_passphrase_for_encrypted(
    image: &str, verb: &str, passphrase: Option<&str>,
) -> Result<(), String> {
    if passphrase.is_some() {
        return Ok(());
    }
    let encrypted = volume_wide_encrypted_volumes(image)?;
    if !encrypted.is_empty() {
        let which = encrypted.iter()
            .map(|(name, mode)| format!("'{}' (encryption_mode={})", name, mode))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "{} needs the passphrase for '{}': volume-wide encryption on {}, so \
             the volume's own trees are ciphertext and a verdict without them \
             would be a verdict about half the image. \
             Re-run with --passphrase <p>.",
            verb, image, which));
    }
    Ok(())
}

fn run_fsck(image: &str, passphrase: Option<&str>) -> Result<bool, String> {
    require_passphrase_for_encrypted(image, "fsck", passphrase)?;
    let (mut dev, alloc, sb) = open_image_with_passphrase(image, passphrase)?;
    let report = engram_fs::fsck::fsck(&mut dev, &alloc, &sb);
    eprintln!("Image:               {} ({} blocks, {} bytes)",
        image, sb.block_count, sb.block_count * 4096);
    eprintln!("{}", report);
    Ok(report.is_clean())
}

fn run_fsck_repair(image: &str, yes: bool, passphrase: Option<&str>) -> Result<bool, String> {
    require_passphrase_for_encrypted(image, "fsck --repair", passphrase)?;
    let (mut dev, mut alloc, mut sb) = open_image_with_passphrase(image, passphrase)?;
    eprintln!("Image:               {} ({} blocks, {} bytes)",
        image, sb.block_count, sb.block_count * 4096);

    if !yes {
        // Dry-run mode: show what would be repaired.
        let plan = engram_fs::fsck::fsck_repair_plan(&mut dev, &alloc, &sb);
        eprintln!("\n--- Initial fsck ---");
        eprintln!("{}", plan.initial_report);
        eprintln!("--- Repair plan (dry-run) ---");
        eprintln!("Orphan blocks to free:     {}", plan.orphans_freed);
        eprintln!("Refcounts to correct:      {}", plan.refcounts_fixed);
        eprintln!("Bitmap blocks to re-allocate: {} (reachable but marked free)", plan.bitmap_fixes);
        eprintln!("Directories to rebuild:     {} (from the entries that still read)", plan.dirs_rebuilt);
        eprintln!("Inodes to link to lost+found: {}", plan.inodes_relinked);
        if plan.orphans_freed == 0 && plan.refcounts_fixed == 0 && plan.bitmap_fixes == 0
            && plan.dirs_rebuilt == 0 && plan.inodes_relinked == 0 {
            eprintln!("\nNo repairs needed.");
        } else {
            eprintln!("\nRe-run with --repair --yes to apply fixes.");
        }
        Ok(plan.initial_report.is_clean())
    } else {
        // Apply repairs.
        let repair_report = engram_fs::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb)?;
        eprintln!("\n--- Initial fsck ---");
        eprintln!("{}", repair_report.initial_report);
        eprintln!("--- Repair applied ---");
        eprintln!("{}", repair_report);
        Ok(repair_report.post_repair_clean)
    }
}

/// Upgrade an image's recorded data checksums to cover stored bytes.
///
/// Verify-then-translate, never bless: each entry's old plaintext CRC is
/// checked against the decrypted block first, so a block that rotted between
/// then and now is REPORTED rather than having its rot recorded as the new
/// truth. Requires the passphrase for exactly that reason — a keyless rebuild
/// could only copy whatever the disk holds.
fn run_rebuild_checksums(image: &str, passphrase: Option<&str>) -> Result<(), String> {
    use engram_fs::block::zero_block;

    // Only "any" is asked here: the rebuild upgrades the container-wide
    // checksum tree, which needs a credential whenever ANY volume is
    // volume-wide encrypted.
    if volume_wide_encrypted_volumes(image)?.is_empty() {
        return Err(format!(
            "'{}' is not volume-wide encrypted; its checksums already cover \
             stored bytes and need no rebuild", image));
    }
    let pass = passphrase.ok_or_else(|| format!(
        "--rebuild-checksums verifies each block against its old checksum \
         before rewriting it, which needs the plaintext: supply --passphrase"))?;
    let (mut dev, mut alloc, mut sb) = open_image_with_passphrase(image, Some(pass))?;
    if sb.sub_version >= 11 {
        eprintln!("Checksums on '{}' already cover stored bytes; nothing to do.", image);
        return Ok(());
    }

    // Collect first: the rewrite below mutates the tree being walked.
    let tree = engram_fs::btree::BTree::with_root(sb.checksum_tree_root).plain();
    let mut entries: Vec<(u64, u32)> = Vec::new();
    if sb.checksum_tree_root != 0 && sb.checksum_tree_root != engram_fs::block::BLOCK_ADDR_INVALID {
        let mut nodes = Vec::new();
        tree.walk_all(&dev, &mut nodes, |k, v| {
            if k.len() >= 8 && v.len() >= 4 {
                entries.push((
                    u64::from_le_bytes(k[..8].try_into().unwrap()),
                    u32::from_le_bytes(v[..4].try_into().unwrap()),
                ));
            }
            Ok(())
        }).map_err(|e| format!("checksum tree walk: {}", e))?;
    }

    let mut rewritten = 0u64;
    let mut corrupt = 0u64;
    let mut already = 0u64;
    for (addr, old_crc) in entries {
        let mut stored = zero_block();
        dev.read_block_raw(addr, &mut stored)
            .map_err(|e| format!("read block {}: {}", addr, e))?;
        let stored_crc = engram_fs::checksum::crc32c(&stored);
        if stored_crc == old_crc {
            // Already ciphertext-covering (or an unencrypted-range block).
            already += 1;
            continue;
        }
        let mut plain = stored;
        // The volume key is installed; the plain reader decrypts.
        dev.read_block(addr, &mut plain)
            .map_err(|e| format!("read block {}: {}", addr, e))?;
        if engram_fs::checksum::crc32c(&plain) == old_crc {
            alloc.record_checksum(addr, stored_crc);
            rewritten += 1;
        } else {
            corrupt += 1;
            eprintln!("  block {}: matches neither its old checksum nor the \
                       stored bytes — real corruption, entry left in place", addr);
        }
    }

    alloc.flush(&mut dev).map_err(|e| format!("flush: {}", e))?;
    // The sub-version is what turns the legacy plaintext-CRC fallback off
    // (19f1945). A block this rebuild could not verify may be intact: it is
    // checked here only with the device's default key, so a per-file-FEK
    // block, or one of a volume on its own key slot, matches neither CRC.
    // Raising the sub-version then would make such a block read as EIO
    // where it read fine before (t-2153, Jim's review of PR #10). So the
    // verified entries are committed, and the sub-version stays where it is
    // while any entry is unverified; the fallback keeps serving those.
    if corrupt == 0 {
        sb.sub_version = engram_fs::superblock::CURRENT_SUB_VERSION;
    }
    engram_fs::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
        .map_err(|e| format!("commit: {}", e))?;

    if corrupt > 0 {
        eprintln!("Rebuilt {} checksum(s) ({} already current); {} block(s) could not be \
                   verified. The image stays at sub-version {}, so reads keep accepting \
                   their old checksums; the keyless scrub is not yet exact.",
                   rewritten, already, corrupt, sb.sub_version);
        return Err(format!("{} block(s) failed verification during rebuild; \
                            sub-version left at {}", corrupt, sb.sub_version));
    }
    eprintln!("Rebuilt {} checksum(s) ({} already current) — image is now 8k; \
               keyless scrub works from here on.", rewritten, already);
    Ok(())
}

fn run_scrub(image: &str, full: bool, resume: bool, passphrase: Option<&str>) -> Result<bool, String> {
    use engram_fs::fsck::{ScrubState, scrub_resumable};

    // Volume-wide encrypted, no credential: scrub still works, against the
    // recorded checksums alone. They cover the bytes ON DISK — ciphertext —
    // so rot is detectable with no key; what a keyless pass cannot do is name
    // which file owns a corrupt block, because attribution takes the volume's
    // own trees. Images whose checksums predate the ciphertext convention
    // (sub_version < 11) are reported stale instead of falsely corrupt.
    if passphrase.is_none() {
        // Only "any" is asked here: the keyless pass compares recorded
        // checksums against stored bytes, which works regardless of how many
        // volumes are encrypted — the names are unattributable either way.
        if !volume_wide_encrypted_volumes(image)?.is_empty() {
            let (mut dev, _alloc, sb) = open_image_with_passphrase(image, None)?;
            if sb.sub_version < 11 {
                eprintln!(
                    "Scrub cannot verify '{}' without the passphrase: its data \
                     checksums were recorded by an older build and cover \
                     plaintext. Run `engram-fs scrub {} --rebuild-checksums \
                     --passphrase <p>` once; afterwards keyless scrub works.",
                    image, image);
                return Err("checksums are stale (pre-8k image)".into());
            }
            eprintln!("Scrubbing {} (keyless: recorded checksums vs stored bytes)", image);
            let report = engram_fs::fsck::scrub_recorded_checksums(&dev, &sb);
            eprintln!("{}", report);
            let _ = &mut dev;
            return Ok(report.checksum_errors == 0);
        }
    }
    let (mut dev, _alloc, mut sb) = open_image_with_passphrase(image, passphrase)?;
    if sb.sub_version < 11 && dev.is_encrypted() {
        eprintln!("note: data checksums on this image predate the ciphertext \
                   convention; CRC comparisons are skipped. Run --rebuild-checksums.");
        // No tree, no comparisons: the walk still verifies structure and
        // read errors, and nothing intact gets reported as rot.
        sb.checksum_tree_root = 0;
    }
    let mode = if full { "full" } else if resume { "resume" } else { "sampled" };
    eprintln!("Scrubbing {} ({} mode, sampling_factor={})",
        image, mode, sb.sampling_factor);

    let sidecar = ScrubState::sidecar_for(image);

    let state = if resume {
        match ScrubState::load(&sidecar)? {
            Some(st) if !st.complete => {
                eprintln!("Resuming scrub from inode {} ({} blocks already verified)",
                    st.last_inode_id, st.blocks_verified);
                Some(st)
            }
            Some(_) => {
                eprintln!("Previous scrub already complete, starting fresh");
                None
            }
            None => {
                eprintln!("No saved scrub state found, starting fresh");
                None
            }
        }
    } else {
        // Fresh scrub: delete any existing sidecar.
        let _ = std::fs::remove_file(&sidecar);
        None
    };

    let report = scrub_resumable(&mut dev, &sb, full, state, Some(&sidecar));
    eprintln!("{}", report);
    Ok(report.is_clean())
}

fn fmt_addr(addr: u64) -> String {
    if addr == u64::MAX { "(none)".to_string() } else { addr.to_string() }
}

fn run_info(image: &str) -> Result<(), String> {
    use engram_fs::snapshot::SnapshotCatalog;

    let (mut dev, alloc, sb) = open_image(image)?;

    let total_bytes = sb.block_count * sb.block_size as u64;
    let used = sb.block_count - alloc.free_count();
    let free = alloc.free_count();
    let shared = alloc.cache_entries();

    eprintln!("ENGRAM-fs image: {}", image);
    if !sb.container_label.is_empty() {
        eprintln!("  label:               {}", sb.container_label);
    }
    eprintln!();
    eprintln!("  Superblock");
    eprintln!("    version:             {}", sb.version_display());
    eprintln!("    block_size:          {} bytes", sb.block_size);
    eprintln!("    block_count:         {}", sb.block_count);
    eprintln!("    total_size:          {} bytes ({:.1} MB)", total_bytes, total_bytes as f64 / 1_048_576.0);
    eprintln!("    checkpoint_seq:      {}", sb.checkpoint_seq);
    eprintln!("    sampling_factor:     {}", sb.sampling_factor);
    eprintln!();
    eprintln!("  Allocator");
    eprintln!("    bitmap_start:        {}", sb.bitmap_start);
    eprintln!("    bitmap_blocks:       {}", sb.bitmap_block_count);
    eprintln!("    used_blocks:         {} ({:.1}%)", used, if sb.block_count > 0 { used as f64 / sb.block_count as f64 * 100.0 } else { 0.0 });
    eprintln!("    free_blocks:         {}", free);
    eprintln!("    shared_blocks:       {} (refcount cache entries)", shared);
    eprintln!("    refcount_tree_root:  {}", fmt_addr(sb.refcount_tree_root));
    if sb.checksum_tree_root != 0 && sb.checksum_tree_root != engram_fs::block::BLOCK_ADDR_INVALID {
        let tree = engram_fs::btree::BTree::with_root(sb.checksum_tree_root).plain();
        let mut n = 0u64;
        let _ = tree.for_each(&dev, |_k, _v| { n += 1; true });
        eprintln!("    checksum_tree_root:  {} ({} data block checksums)", fmt_addr(sb.checksum_tree_root), n);
    } else {
        eprintln!("    checksum_tree_root:  {}", fmt_addr(sb.checksum_tree_root));
    }
    eprintln!();
    if sb.volume_catalog_root != 0 {
        use engram_fs::volume::VolumeCatalog;
        use engram_fs::fuse_fs::load_container_omap;
        eprintln!("  Volume Catalog");
        eprintln!("    catalog_root:        {}", sb.volume_catalog_root);
        let container_omap = load_container_omap(&sb);
        let cat = VolumeCatalog::with_root(sb.volume_catalog_root);
        match cat.list(&mut dev, &container_omap) {
            Ok(vols) => {
                eprintln!("    volumes:             {}", vols.len());
                for v in &vols {
                    let enc_str = if v.encrypted {
                        format!("  encrypted  keybag={}", v.keybag_block)
                    } else {
                        String::new()
                    };
                    eprintln!("      [{}] \"{}\"  omap_root={}  inode_root={}  next_oid={}  used={}  quota={}  reserve={}{}",
                        v.volume_id, v.name, fmt_addr(v.omap_root),
                        fmt_addr(v.inode_tree_root), v.next_oid,
                        v.used_blocks, v.quota_blocks, v.reserve_blocks, enc_str);
                }
            }
            Err(e) => eprintln!("    (error listing: {})", e),
        }
    } else {
        eprintln!("  Volume (legacy single-volume)");
        eprintln!("    volume_root:         {}", fmt_addr(sb.volume_root));
        eprintln!("    next_inode_id:       {}", sb.next_inode_id);
        eprintln!("    used_blocks:         {}", sb.used_blocks);
    }
    eprintln!();
    eprintln!("  Object Map (legacy/mounted)");
    eprintln!("    omap_root:           {}", fmt_addr(sb.omap_root));
    eprintln!("    next_oid:            {}", sb.next_oid);
    eprintln!();
    eprintln!("  Snapshots");
    if sb.snapshot_catalog_root != 0 {
        eprintln!("    catalog_root:        {}", sb.snapshot_catalog_root);
        let catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
        let c_omap = engram_fs::fuse_fs::load_container_omap(&sb);
        match catalog.list(&dev, &c_omap) {
            Ok(snaps) => {
                eprintln!("    count:               {}", snaps.len());
                for s in &snaps {
                    eprintln!("      - {} (omap_root={}, used_blocks={})", s.name, s.omap_root, s.used_blocks);
                }
            }
            Err(e) => eprintln!("    (error listing: {})", e),
        }
    } else {
        eprintln!("    catalog_root:        (none)");
        eprintln!("    count:               0");
    }

    Ok(())
}

fn run_label_read(image: &str) -> Result<(), String> {
    let (_dev, _alloc, sb) = open_image(image)?;
    let label = if sb.container_label.is_empty() { "(none)" } else { &sb.container_label };
    eprintln!("Container label: {}", label);
    eprintln!("Version: {}", sb.version_display());
    Ok(())
}

fn run_label_set(image: &str, label: &str) -> Result<(), String> {
    if label.len() > 255 {
        return Err("label too long (max 255 bytes)".into());
    }
    let (mut dev, mut alloc, mut sb) = open_image(image)?;
    sb.container_label = label.to_string();
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    engram_fs::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
        .map_err(|e| format!("checkpoint: {}", e))?;
    dev.sync().map_err(|e| format!("sync: {}", e))?;
    eprintln!("Container label set to: {}", label);
    Ok(())
}

fn run_checkpoint_list(image: &str) -> Result<(), String> {
    use std::path::Path;
    use engram_fs::block::BlockDevice;
    use engram_fs::checkpoint::checkpoint_list;

    let mut dev = BlockDevice::open(Path::new(image))
        .map_err(|e| format!("open image: {}", e))?;
    let checkpoints = checkpoint_list(&mut dev)
        .map_err(|e| format!("list checkpoints: {}", e))?;

    if checkpoints.is_empty() {
        eprintln!("No valid checkpoints found.");
        return Ok(());
    }

    // A slot in the ring is not a rollback target by itself. Only the ones
    // whose blocks the allocator still owns can be restored; the rest are
    // addresses that now belong to other files. Say which is which here, or
    // the list reads as 64 offers when at most two are real.
    let newest = engram_fs::checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("read current checkpoint: {}", e))?;
    let alloc = engram_fs::allocator::Allocator::load(
        &mut dev, newest.checkpoint_seq, newest.bitmap_start, newest.refcount_tree_root,
        newest.block_count, newest.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;

    eprintln!("Valid checkpoints ({}):", checkpoints.len());
    eprintln!("  {:>6}  {:>12}  {}", "SLOT", "SEQ", "ROLLBACK TARGET");
    for (slot, seq) in &checkpoints {
        let state = match engram_fs::checkpoint::checkpoint_rollback(&mut dev, *seq) {
            Ok(target) => {
                let (missing, unwalked) =
                    engram_fs::fsck::checkpoint_missing_blocks(&dev, &target, &alloc);
                if !unwalked.is_empty() {
                    // The set of referenced blocks is known-short: "nothing
                    // missing" cannot be claimed, and "yes" would be a lie.
                    format!("unknown — {} structure(s) unreadable", unwalked.len())
                } else if missing.is_empty() {
                    "yes".to_string()
                } else {
                    format!("no — {} block(s) reused", missing.len())
                }
            }
            Err(e) => format!("no — {}", e),
        };
        eprintln!("  {:>6}  {:>12}  {}", slot, seq, state);
    }
    Ok(())
}

/// Roll the image back to `target_seq`, or with `dry_run` report what that
/// would cost without writing anything.
///
/// The dry-run path runs the real plan — slot validation, allocator load,
/// orphan recovery — and stops before `alloc.flush`/`checkpoint_commit`.
/// Everything before those two is memory-only: `recover_orphans` walks the
/// device but mutates only the in-memory allocator, and BlockDevice writes
/// nothing until `sync()`, which the dry-run path never reaches.
fn run_checkpoint_rollback(image: &str, target_seq: u64, dry_run: bool) -> Result<(), String> {
    use std::path::Path;
    use engram_fs::block::BlockDevice;
    use engram_fs::allocator::Allocator;
    use engram_fs::checkpoint::{checkpoint_rollback, checkpoint_commit, checkpoint_list, recover_orphans};

    let mut dev = BlockDevice::open(Path::new(image))
        .map_err(|e| format!("open image: {}", e))?;
    // Remember the CURRENT max sequence before rolling back: the rollback
    // commit must outbid every forward checkpoint, or recovery would still
    // pick the newest one — while the bitmap has already been rewritten for
    // the rolled-back state (use-after-free for the forward state's blocks).
    let current_max = engram_fs::checkpoint::checkpoint_recover(&mut dev)
        .map(|s| s.checkpoint_seq)
        .map_err(|e| format!("read current checkpoint: {}", e))?;
    let mut sb = checkpoint_rollback(&mut dev, target_seq)
        .map_err(|e| format!("rollback: {}", e))?;
    sb.checkpoint_seq = sb.checkpoint_seq.max(current_max);

    // After rollback the bitmap still reflects the pre-rollback state.
    // Run orphan recovery to reclaim blocks that are allocated in the bitmap
    // but unreachable from the restored tree structure.
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);

    // Is this target actually recoverable? The allocator retains one
    // generation, so the newest checkpoint and its predecessor still own every
    // block they point at. Older slots in the ring are stale addresses: the
    // storage behind them belongs to other files now. Rolling back to one of
    // those does not restore the old filesystem, it fabricates one over live
    // data — and the orphan sweep below would then free everything the
    // fabricated tree fails to reach. Refuse before writing anything.
    let (missing, unwalked) = engram_fs::fsck::checkpoint_missing_blocks(&dev, &sb, &alloc);
    if !unwalked.is_empty() {
        // A generation whose trees will not read has an unknown reference
        // set: nothing it points at can be proved still allocated, so the
        // gate cannot distinguish "recoverable" from "fabricates a
        // filesystem over live data". Refuse, as for the missing case.
        return Err(format!(
            "checkpoint seq {} cannot be proved recoverable: {} structure(s) it \
             references could not be walked ({}). Rolling back against a reference \
             set known to be short would risk building a filesystem over other \
             files' data. Repair the image first, or roll back to a newer slot.",
            target_seq, unwalked.len(), unwalked.join("; ")));
    }
    if !missing.is_empty() {
        let sample: Vec<String> = missing.iter().take(5).map(|b| b.to_string()).collect();
        return Err(format!(
            "checkpoint seq {} is no longer recoverable.\n\
             {} of the blocks it references have been freed and reused (e.g. {}).\n\
             Only the newest checkpoint and the one before it are retained; everything\n\
             older is a stale address. Rolling back here would build a filesystem over\n\
             other files' data, not restore the old one.\n\
             Run 'engram-fs checkpoint list' to see which targets are recoverable.",
            target_seq, missing.len(), sample.join(", ")));
    }

    let report = recover_orphans(&mut dev, &mut alloc, &sb)
        .map_err(|e| format!("orphan recovery: {}", e))?;
    if !report.unwalked.is_empty() {
        // A rollback is the disaster-recovery tool of last resort; it must not
        // die because a structure would not read (on an encrypted image, every
        // volume tree is unreadable here — no passphrase exists on this path).
        // It proceeds having freed nothing, and says what it could not see.
        eprintln!("warning: orphan recovery freed nothing — {} structure(s) \
                   could not be walked:", report.unwalked.len());
        for u in &report.unwalked {
            eprintln!("  - {}", u);
        }
        eprintln!("  The blocks behind them stay allocated. Run fsck when the \
                   volume can be unlocked.");
    }

    if dry_run {
        let superseded: Vec<u64> = checkpoint_list(&mut dev)
            .map_err(|e| format!("list checkpoints: {}", e))?
            .into_iter()
            .map(|(_slot, seq)| seq)
            .filter(|&seq| seq > target_seq)
            .collect();

        eprintln!("Rollback plan for {} (dry-run — nothing written):", image);
        eprintln!("  current checkpoint seq:   {}", current_max);
        eprintln!("  rollback target seq:      {}", target_seq);
        eprintln!("  checkpoints discarded:    {}{}",
                  superseded.len(),
                  if superseded.is_empty() {
                      String::new()
                  } else {
                      format!(" (seq {})", superseded.iter()
                          .map(|s| s.to_string()).collect::<Vec<_>>().join(", "))
                  });
        eprintln!("  blocks reclaimed:         {} ({} bytes)",
                  report.blocks_reclaimed, report.bytes_freed);
        eprintln!("  free blocks after:        {} of {}",
                  alloc.free_count(), sb.block_count);
        eprintln!("  would commit as seq:      {}", sb.checkpoint_seq + 1);
        eprintln!();
        eprintln!("Every file written after seq {} is lost. Re-run with --yes to apply.",
                  target_seq);
        return Ok(());
    }

    if report.blocks_reclaimed > 0 {
        eprintln!("Orphan recovery: reclaimed {} blocks ({} bytes)",
                  report.blocks_reclaimed, report.bytes_freed);
    }

    alloc.flush(&mut dev)
        .map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();

    // Commit the rolled-back (and cleaned-up) state as a new checkpoint
    checkpoint_commit(&mut dev, &mut sb, &mut alloc)
        .map_err(|e| format!("commit rollback: {}", e))?;

    eprintln!("Rolled back to checkpoint seq {}.", target_seq);
    eprintln!("Committed as new checkpoint seq {}.", sb.checkpoint_seq);
    Ok(())
}

fn run_snapshot_create(image: &str, name: &str, volume_name: &str) -> Result<(), String> {
    use engram_fs::snapshot::{SnapshotCatalog, snapshot_create};
    use engram_fs::checkpoint::checkpoint_commit;
    use engram_fs::fuse_fs::load_volume;

    let (mut dev, mut alloc, mut sb) = open_image(image)?;

    let (vol_record, omap) = load_volume(&dev, &sb, volume_name, false)?;

    let mut catalog = if sb.snapshot_catalog_root != 0 {
        SnapshotCatalog::with_root(sb.snapshot_catalog_root)
    } else {
        SnapshotCatalog::new()
    };
    let mut container_omap = engram_fs::fuse_fs::load_container_omap(&sb);

    let rec = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, name, vol_record.volume_id)
        .map_err(|e| format!("{}", e))?;

    container_omap.flush(&dev, &mut alloc).map_err(|e| format!("flush container omap: {}", e))?;
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.snapshot_catalog_root = catalog.root();
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).map_err(|e| format!("commit: {}", e))?;

    eprintln!("Created snapshot '{}' on volume '{}' (omap_root={}, used_blocks={})",
              rec.name, volume_name, rec.omap_root, rec.used_blocks);
    Ok(())
}

fn run_snapshot_list(image: &str, volume_filter: Option<&str>) -> Result<(), String> {
    use engram_fs::snapshot::SnapshotCatalog;
    use engram_fs::fuse_fs::load_volume;

    let (dev, _alloc, sb) = open_image(image)?;

    if sb.snapshot_catalog_root == 0 {
        eprintln!("No snapshots.");
        return Ok(());
    }

    // Resolve volume_id filter if --volume was given.
    let filter_vol_id = if let Some(vname) = volume_filter {
        let (vrec, _) = load_volume(&dev, &sb, vname, false)?;
        Some(vrec.volume_id)
    } else {
        None
    };

    let catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
    let container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let snapshots = catalog.list(&dev, &container_omap).map_err(|e| format!("{}", e))?;

    let filtered: Vec<_> = snapshots.iter()
        .filter(|s| filter_vol_id.map_or(true, |vid| s.volume_id == vid))
        .collect();

    if filtered.is_empty() {
        eprintln!("No snapshots.");
    } else {
        eprintln!("{} snapshot(s):", filtered.len());
        eprintln!("  {:<20}  {:>10}  {:>12}  {:>12}", "NAME", "VOLUME_ID", "USED_BLOCKS", "OMAP_ROOT");
        for s in &filtered {
            eprintln!("  {:<20}  {:>10}  {:>12}  {:>12}", s.name, s.volume_id, s.used_blocks, s.omap_root);
        }
    }
    Ok(())
}

/// Delete a snapshot, or with `dry_run` report what it holds without touching
/// the image. The dry-run path only reads: it resolves the record and asks for
/// the snapshot's exclusive space, which is exactly what deletion would free.
/// Pin a snapshot against deletion, or release the pin.
fn run_snapshot_lock(image: &str, name: &str, locked: bool) -> Result<(), String> {
    use engram_fs::snapshot::{SnapshotCatalog, snapshot_set_lock};
    use engram_fs::checkpoint::checkpoint_commit;

    let (mut dev, mut alloc, mut sb) = open_image(image)?;
    if sb.snapshot_catalog_root == 0 {
        return Err("this image has no snapshots".into());
    }
    let mut container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let mut catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);

    snapshot_set_lock(&dev, &mut alloc, &mut catalog, &mut container_omap, name, locked)
        .map_err(|e| format!("{}", e))?;

    container_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.snapshot_catalog_root = catalog.root();
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).map_err(|e| format!("commit: {}", e))?;

    if locked {
        eprintln!("Snapshot '{}' is locked against deletion.", name);
        eprintln!("This stops accidental and automatic deletion. It is not a security \
                   boundary: clearing it needs the same write access that deleting it needs.");
    } else {
        eprintln!("Snapshot '{}' is unlocked.", name);
    }
    Ok(())
}

fn run_snapshot_delete(image: &str, name: &str, dry_run: bool) -> Result<(), String> {
    use engram_fs::snapshot::{SnapshotCatalog, snapshot_delete, snapshot_exclusive_space};
    use engram_fs::checkpoint::checkpoint_commit;

    let (mut dev, mut alloc, mut sb) = open_image(image)?;

    if sb.snapshot_catalog_root == 0 {
        return Err("no snapshots exist".into());
    }

    let mut catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
    let mut container_omap = engram_fs::fuse_fs::load_container_omap(&sb);

    if dry_run {
        let rec = catalog.lookup(&dev, &container_omap, name)
            .map_err(|e| format!("{}", e))?;
        let (blocks, bytes) =
            snapshot_exclusive_space(&dev, &alloc, &catalog, &container_omap, name)
                .map_err(|e| format!("{}", e))?;
        eprintln!("Delete plan for snapshot '{}' (dry-run — nothing written):", name);
        eprintln!("  volume id:                {}", rec.volume_id);
        eprintln!("  snapshot used_blocks:     {}", rec.used_blocks);
        eprintln!("  blocks freed:             {} ({} bytes)", blocks, bytes);
        eprintln!("  snapshots after delete:   {}",
                  catalog.list(&dev, &container_omap).map(|v| v.len().saturating_sub(1))
                      .unwrap_or(0));
        eprintln!();
        eprintln!("Blocks still shared with the live volume or another snapshot are kept; \
                   only the {} exclusive block(s) above are released.", blocks);
        eprintln!("Re-run with --yes to apply.");
        return Ok(());
    }

    let report = snapshot_delete(&dev, &mut alloc, &mut catalog, &mut container_omap, name)
        .map_err(|e| format!("{}", e))?;

    container_omap.flush(&dev, &mut alloc).map_err(|e| format!("flush container omap: {}", e))?;
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.snapshot_catalog_root = catalog.root();
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).map_err(|e| format!("commit: {}", e))?;

    eprintln!("Deleted snapshot '{}'. Freed {} blocks.", name, report.total_blocks_freed);
    Ok(())
}

fn run_snapshot_space(image: &str, name: &str) -> Result<(), String> {
    use engram_fs::snapshot::{SnapshotCatalog, snapshot_exclusive_space};

    let (dev, alloc, sb) = open_image(image)?;

    if sb.snapshot_catalog_root == 0 {
        return Err("no snapshots exist".into());
    }

    let catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
    let container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let (blocks, bytes) = snapshot_exclusive_space(&dev, &alloc, &catalog, &container_omap, name)
        .map_err(|e| format!("{}", e))?;

    eprintln!("Snapshot '{}': exclusive space = {} blocks ({} bytes)", name, blocks, bytes);
    Ok(())
}

fn run_diff(
    image: &str,
    from_name: &str,
    to_name: &str,
    passphrase: Option<&str>,
) -> Result<(), String> {
    use engram_fs::snapshot::{SnapshotCatalog, SnapshotRecord, snapshot_diff};

    let (dev, _alloc, sb) = open_image_with_passphrase(image, passphrase)?;

    if sb.snapshot_catalog_root == 0 {
        return Err("no snapshots exist in this image".into());
    }

    let catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
    let container_omap = engram_fs::fuse_fs::load_container_omap(&sb);

    // Look up --from snapshot (always a real snapshot name)
    let snap_a = catalog.lookup(&dev, &container_omap, from_name)
        .map_err(|e| format!("{}", e))?;

    // --to can be "live" (current state) or a snapshot name
    let snap_b = if to_name == "live" {
        // Build a pseudo-record from the current superblock state
        let (record, _omap) = engram_fs::fuse_fs::load_volume(&dev, &sb, "root", false)?;
        SnapshotRecord {
            name: "live".to_string(),
            created: 0,
            omap_root: sb.omap_root,
            volume_root: record.inode_tree_root,
            next_oid: sb.next_oid,
            next_inode_id: record.next_inode_id,
            used_blocks: record.used_blocks,
            volume_id: record.volume_id,
            locked: 0,
        }
    } else {
        catalog.lookup(&dev, &container_omap, to_name)
            .map_err(|e| format!("{}", e))?
    };

    let entries = snapshot_diff(&dev, &snap_a, &snap_b)
        .map_err(|e| format!("{}", e))?;

    if entries.is_empty() {
        eprintln!("No changes between '{}' and '{}'.", from_name, to_name);
    } else {
        eprintln!("{} change(s) between '{}' and '{}':", entries.len(), from_name, to_name);
        for entry in &entries {
            let size_info = match entry.change {
                engram_fs::snapshot::ChangeType::Added => {
                    format!("  ({} bytes)", entry.new_size.unwrap_or(0))
                }
                engram_fs::snapshot::ChangeType::Deleted => {
                    format!("  ({} bytes)", entry.old_size.unwrap_or(0))
                }
                engram_fs::snapshot::ChangeType::Modified => {
                    format!("  ({} → {} bytes)",
                        entry.old_size.unwrap_or(0),
                        entry.new_size.unwrap_or(0))
                }
            };
            let type_str = match entry.inode_type {
                engram_fs::inode::InodeType::File => "File",
                engram_fs::inode::InodeType::Directory => "Dir",
                engram_fs::inode::InodeType::Symlink => "Sym",
            };
            eprintln!("  {}  {} {}{}", entry.change, type_str, entry.name, size_info);
        }
    }

    Ok(())
}

fn run_history(
    image: &str,
    path: Option<&str>,
    passphrase: Option<&str>,
) -> Result<(), String> {
    use engram_fs::snapshot::{SnapshotCatalog, snapshot_open};

    let (mut dev, _alloc, sb) = open_image_with_passphrase(image, passphrase)?;

    if sb.snapshot_catalog_root == 0 {
        eprintln!("No snapshots exist.");
        return Ok(());
    }

    let catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
    let container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let mut snapshots = catalog.list(&dev, &container_omap).map_err(|e| format!("{}", e))?;

    if snapshots.is_empty() {
        eprintln!("No snapshots.");
        return Ok(());
    }

    // Sort by creation time (oldest first).
    snapshots.sort_by_key(|s| s.created);

    match path {
        None => {
            // No path: list all snapshots with timestamps and block counts.
            eprintln!("{} snapshot(s):", snapshots.len());
            eprintln!("  {:<30}  {:>19}  {:>12}  {:>10}",
                       "NAME", "CREATED", "USED_BLOCKS", "VOLUME_ID");
            for s in &snapshots {
                let ts = format_timestamp_ns(s.created);
                eprintln!("  {:<30}  {:>19}  {:>12}  {:>10}",
                          s.name, ts, s.used_blocks, s.volume_id);
            }
        }
        Some(file_path) => {
            // Path given: check each snapshot for the file, report size.
            eprintln!("History of '{}' across {} snapshot(s):", file_path, snapshots.len());
            eprintln!("  {:<30}  {:>19}  {:>12}",
                       "SNAPSHOT", "CREATED", "SIZE");
            let mut found_any = false;
            for s in &snapshots {
                let (snap_omap, snap_vol) = snapshot_open(s, sb.sampling_factor);
                match snap_vol.resolve_path_with_omap(&mut dev, &snap_omap, file_path) {
                    Ok(inode_id) => {
                        match snap_vol.get_inode_with_omap(&dev, &snap_omap, inode_id) {
                            Ok(inode) => {
                                let ts = format_timestamp_ns(s.created);
                                eprintln!("  {:<30}  {:>19}  {:>12}",
                                          s.name, ts, inode.size);
                                found_any = true;
                            }
                            Err(_) => {
                                // Inode resolve failed — file doesn't exist in this snapshot
                            }
                        }
                    }
                    Err(_) => {
                        // Path not found in this snapshot — skip
                    }
                }
            }
            if !found_any {
                eprintln!("  (path not found in any snapshot)");
            }
        }
    }

    Ok(())
}

/// Format nanosecond timestamp as "YYYY-MM-DD HH:MM:SS".
fn format_timestamp_ns(ns: u64) -> String {
    let secs = ns / 1_000_000_000;
    let secs_per_day = 86400u64;
    let secs_per_hour = 3600u64;
    let secs_per_min = 60u64;

    let days = secs / secs_per_day;
    let time_of_day = secs % secs_per_day;
    let hh = time_of_day / secs_per_hour;
    let mm = (time_of_day % secs_per_hour) / secs_per_min;
    let ss = time_of_day % secs_per_min;

    let (y, m, d) = engram_fs::fuse_fs::civil_from_days(days as i64);
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", y, m, d, hh, mm, ss)
}

fn run_clone(image: &str, src_path: &str, dest_path: &str) -> Result<(), String> {
    use engram_fs::clone::{clone_file_with_omap, clone_directory_with_omap};
    use engram_fs::inode::{InodeType, ROOT_INODE};
    use engram_fs::volume::Volume;

    let (mut dev, mut alloc, mut sb) = open_image(image)?;

    // Load volume and omap from catalog or legacy superblock.
    let (record, omap) = engram_fs::fuse_fs::load_volume(&dev, &sb, "root", true)
        .map_err(|e| format!("load volume: {}", e))?;
    let mut omap = omap;
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);

    // Resolve source path.
    let source_id = vol.resolve_path_with_omap(&mut dev, &omap, src_path)
        .map_err(|e| format!("resolve source '{}': {}", src_path, e))?;

    // Parse dest_path into (parent_path, name).
    let dest_path_trimmed = dest_path.trim_end_matches('/');
    let (parent_path, dest_name) = match dest_path_trimmed.rfind('/') {
        Some(pos) if pos > 0 => (&dest_path_trimmed[..pos], &dest_path_trimmed[pos + 1..]),
        Some(_) => ("/", &dest_path_trimmed[1..]),  // e.g. "/clone_name"
        None => ("/", dest_path_trimmed),            // e.g. "clone_name" → under root
    };

    let parent_id = if parent_path == "/" {
        ROOT_INODE
    } else {
        vol.resolve_path_with_omap(&mut dev, &omap, parent_path)
            .map_err(|e| format!("resolve dest parent '{}': {}", parent_path, e))?
    };

    // Detect source type and clone.
    let source_inode = vol.get_inode_with_omap(&mut dev, &omap, source_id)
        .map_err(|e| format!("get source inode: {}", e))?;

    match source_inode.inode_type {
        InodeType::File | InodeType::Symlink => {
            let cloned = clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, source_id)
                .map_err(|e| format!("{}", e))?;
            vol.add_dir_entry_with_omap(
                &mut dev, &mut alloc, &mut omap, parent_id, dest_name, cloned.id, source_inode.inode_type,
            ).map_err(|e| format!("add dir entry: {}", e))?;
            eprintln!("Cloned '{}' → '{}'  (ino {} → {})", src_path, dest_path, source_id, cloned.id);
        }
        InodeType::Directory => {
            let cloned = clone_directory_with_omap(
                &mut dev, &mut alloc, &mut vol, &mut omap, source_id, parent_id, dest_name,
            ).map_err(|e| format!("{}", e))?;
            eprintln!("Cloned directory '{}' → '{}'  (ino {} → {})", src_path, dest_path, source_id, cloned.id);
        }
    }

    // Persist through the shared path: the volume catalog is the authority on
    // a multi-volume image, and updating only the legacy superblock fields
    // left it pointing at blocks the omap flush had already freed.
    engram_fs::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap)?;

    Ok(())
}

fn run_restore(
    image: &str,
    snapshot_name: &str,
    snap_path: &str,
    dest_path: &str,
    passphrase: Option<&str>,
) -> Result<(), String> {
    use engram_fs::clone::{restore_file_from_snapshot, restore_dir_from_snapshot};
    use engram_fs::inode::{InodeType, ROOT_INODE};
    use engram_fs::snapshot::{SnapshotCatalog, snapshot_open};
    use engram_fs::volume::Volume;

    let (mut dev, mut alloc, mut sb) = open_image_with_passphrase(image, passphrase)?;

    // The snapshot decides which volume this restores into: a snapshot of
    // volume A restored into volume B would share blocks across volumes,
    // which the restore itself refuses. Hardcoding "root" here made every
    // restore of a non-root volume's snapshot die on that refusal with no
    // way around it.
    if sb.snapshot_catalog_root == 0 {
        return Err("no snapshots exist in this image".into());
    }
    let catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
    let container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let snap_record = catalog.lookup(&dev, &container_omap, snapshot_name)
        .map_err(|e| format!("{}", e))?;
    let snap_vol_id = if snap_record.volume_id == 0 { 1 } else { snap_record.volume_id };

    let volume_name = if sb.volume_catalog_root != 0 {
        let vc = engram_fs::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.list(&dev, &container_omap)
            .map_err(|e| format!("volume catalog: {}", e))?
            .into_iter()
            .find(|r| r.volume_id == snap_vol_id)
            .map(|r| r.name)
            .ok_or_else(|| format!(
                "snapshot '{}' belongs to volume {} which no longer exists",
                snapshot_name, snap_vol_id))?
    } else {
        "root".to_string()
    };

    let (record, omap) = engram_fs::fuse_fs::load_volume(&dev, &sb, &volume_name, true)
        .map_err(|e| format!("load volume: {}", e))?;
    let mut omap = omap;
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);

    // Parse dest_path into (parent_path, name).
    let dest_path_trimmed = dest_path.trim_end_matches('/');
    let (parent_path, dest_name) = match dest_path_trimmed.rfind('/') {
        Some(pos) if pos > 0 => (&dest_path_trimmed[..pos], &dest_path_trimmed[pos + 1..]),
        Some(_) => ("/", &dest_path_trimmed[1..]),
        None => ("/", dest_path_trimmed),
    };

    let parent_id = if parent_path == "/" {
        ROOT_INODE
    } else {
        vol.resolve_path_with_omap(&mut dev, &omap, parent_path)
            .map_err(|e| format!("resolve dest parent '{}': {}", parent_path, e))?
    };

    // Detect source type in snapshot to choose file or dir restore.
    let (snap_omap, snap_vol) = snapshot_open(&snap_record, sb.sampling_factor);
    let snap_inode_id = snap_vol.resolve_path_with_omap(&mut dev, &snap_omap, snap_path)
        .map_err(|e| format!("resolve snapshot path '{}': {}", snap_path, e))?;
    let source_inode = snap_vol.get_inode_with_omap(&mut dev, &snap_omap, snap_inode_id)
        .map_err(|e| format!("get snapshot inode: {}", e))?;

    match source_inode.inode_type {
        InodeType::File | InodeType::Symlink => {
            let restored = restore_file_from_snapshot(
                &mut dev, &mut alloc, &mut vol, &mut omap,
                &snap_record, snap_path, parent_id, dest_name,
            ).map_err(|e| format!("{}", e))?;
            eprintln!("Restored '{}' from snapshot '{}' → '{}' (ino {})",
                snap_path, snapshot_name, dest_path, restored.id);
        }
        InodeType::Directory => {
            let restored = restore_dir_from_snapshot(
                &mut dev, &mut alloc, &mut vol, &mut omap,
                &snap_record, snap_path, parent_id, dest_name,
            ).map_err(|e| format!("{}", e))?;
            eprintln!("Restored directory '{}' from snapshot '{}' → '{}' (ino {})",
                snap_path, snapshot_name, dest_path, restored.id);
        }
    }

    // Persist through the shared path: the volume catalog is the authority on
    // a multi-volume image, and updating only the legacy superblock fields
    // left it pointing at blocks the omap flush had already freed.
    engram_fs::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap)?;

    Ok(())
}

/// Parse "volname:/path" into ("volname", "/path"). Returns Err if malformed.
fn parse_vol_path(spec: &str) -> Result<(&str, &str), String> {
    let colon = spec.find(':')
        .ok_or_else(|| format!("expected volname:/path, got '{}'", spec))?;
    let vol = &spec[..colon];
    let path = &spec[colon + 1..];
    if vol.is_empty() {
        return Err("volume name is empty".into());
    }
    if path.is_empty() || !path.starts_with('/') {
        return Err(format!("path must be absolute (start with /), got '{}'", path));
    }
    Ok((vol, path))
}

fn run_move(image: &str, src_spec: &str, dst_spec: &str) -> Result<(), String> {
    use engram_fs::inode::ROOT_INODE;
    use engram_fs::volume::{Volume, VolumeCatalog, move_file_cross_volume};
    use engram_fs::checkpoint::checkpoint_commit;
    use engram_fs::fuse_fs::load_volume;

    let (src_vol_name, src_path) = parse_vol_path(src_spec)?;
    let (dst_vol_name, dst_path) = parse_vol_path(dst_spec)?;

    let (mut dev, mut alloc, mut sb) = open_image(image)?;

    if sb.volume_catalog_root == 0 {
        return Err("image has no volume catalog — cross-volume move requires multi-volume mode".into());
    }

    // Load source volume.
    let (src_record, src_omap) = load_volume(&dev, &sb, src_vol_name, true)?;
    let mut src_omap = src_omap;
    let mut src_vol = Volume::open_versioned(src_record, sb.sampling_factor);

    // Load destination volume.
    let (dst_record, dst_omap) = load_volume(&dev, &sb, dst_vol_name, true)?;
    let mut dst_omap = dst_omap;
    let mut dst_vol = Volume::open_versioned(dst_record, sb.sampling_factor);

    // Parse source path into (parent, name).
    let src_trimmed = src_path.trim_end_matches('/');
    let (src_parent_path, src_name) = match src_trimmed.rfind('/') {
        Some(0) => ("/", &src_trimmed[1..]),
        Some(pos) => (&src_trimmed[..pos], &src_trimmed[pos + 1..]),
        None => ("/", src_trimmed),
    };
    let src_parent = if src_parent_path == "/" {
        ROOT_INODE
    } else {
        src_vol.resolve_path_with_omap(&dev, &src_omap, src_parent_path)
            .map_err(|e| format!("resolve source parent '{}': {}", src_parent_path, e))?
    };

    // Parse dest path into (parent, name).
    let dst_trimmed = dst_path.trim_end_matches('/');
    let (dst_parent_path, dst_name) = match dst_trimmed.rfind('/') {
        Some(0) => ("/", &dst_trimmed[1..]),
        Some(pos) => (&dst_trimmed[..pos], &dst_trimmed[pos + 1..]),
        None => ("/", dst_trimmed),
    };
    let dst_parent = if dst_parent_path == "/" {
        ROOT_INODE
    } else {
        dst_vol.resolve_path_with_omap(&dev, &dst_omap, dst_parent_path)
            .map_err(|e| format!("resolve dest parent '{}': {}", dst_parent_path, e))?
    };

    // Execute the move.
    let new_id = move_file_cross_volume(
        &dev, &mut alloc,
        &mut src_vol, &mut src_omap,
        &mut dst_vol, &mut dst_omap,
        src_parent, src_name,
        dst_parent, dst_name,
    ).map_err(|e| format!("{}", e))?;

    // Flush both omaps.
    src_omap.flush(&dev, &mut alloc).map_err(|e| format!("flush src omap: {}", e))?;
    dst_omap.flush(&dev, &mut alloc).map_err(|e| format!("flush dst omap: {}", e))?;

    // Update volume records with new omap state + used_blocks.
    src_vol.record.omap_root = src_omap.root();
    src_vol.record.next_oid = src_omap.next_oid();
    dst_vol.record.omap_root = dst_omap.root();
    dst_vol.record.next_oid = dst_omap.next_oid();

    // Update volume catalog.
    let mut container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    catalog.update(&dev, &mut alloc, &mut container_omap, &src_vol.record)
        .map_err(|e| format!("update src volume in catalog: {}", e))?;
    catalog.update(&dev, &mut alloc, &mut container_omap, &dst_vol.record)
        .map_err(|e| format!("update dst volume in catalog: {}", e))?;
    container_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    // Checkpoint.
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();

    // The legacy single-volume fields still describe volume 1, and fsck walks
    // them alongside the catalog. Left stale, they point at the pre-move roots
    // whose blocks this operation just freed — reported as use-after-free, and
    // a legacy-path reader would follow them into freed storage.
    for v in [&src_vol, &dst_vol] {
        if v.record.volume_id == 1 {
            sb.volume_root = v.record.inode_tree_root;
            sb.omap_root = v.record.omap_root;
            sb.next_oid = v.record.next_oid;
            sb.next_inode_id = v.record.next_inode_id;
            sb.used_blocks = v.record.used_blocks;
        }
    }

    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).map_err(|e| format!("commit: {}", e))?;

    eprintln!("Moved {}:{} → {}:{} (new inode {})",
        src_vol_name, src_path, dst_vol_name, dst_path, new_id);
    Ok(())
}

fn run_volume_rename(image: &str, old_name: &str, new_name: &str) -> Result<(), String> {
    use engram_fs::volume::VolumeCatalog;
    use engram_fs::checkpoint::checkpoint_commit;

    let (mut dev, mut alloc, mut sb) = open_image(image)?;

    if sb.volume_catalog_root == 0 {
        return Err("image has no volume catalog".into());
    }

    let mut container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    catalog.rename(&dev, &mut alloc, &mut container_omap, old_name, new_name)
        .map_err(|e| format!("{}", e))?;
    container_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).map_err(|e| format!("commit: {}", e))?;

    eprintln!("Renamed volume '{}' → '{}'", old_name, new_name);
    Ok(())
}

fn run_volume_set_quota(image: &str, name: &str, blocks: u64) -> Result<(), String> {
    use engram_fs::volume::VolumeCatalog;
    use engram_fs::checkpoint::checkpoint_commit;

    let (mut dev, mut alloc, mut sb) = open_image(image)?;

    if sb.volume_catalog_root == 0 {
        return Err("image has no volume catalog".into());
    }

    let mut container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    catalog.set_quota(&dev, &mut alloc, &mut container_omap, name, blocks)
        .map_err(|e| format!("{}", e))?;
    container_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).map_err(|e| format!("commit: {}", e))?;

    if blocks == 0 {
        eprintln!("Volume '{}': quota removed (unlimited)", name);
    } else {
        eprintln!("Volume '{}': quota set to {} blocks", name, blocks);
    }
    Ok(())
}

fn run_volume_set_reserve(image: &str, name: &str, blocks: u64) -> Result<(), String> {
    use engram_fs::volume::VolumeCatalog;
    use engram_fs::checkpoint::checkpoint_commit;

    let (mut dev, mut alloc, mut sb) = open_image(image)?;

    if sb.volume_catalog_root == 0 {
        return Err("image has no volume catalog".into());
    }

    let mut container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    catalog.set_reserve(&dev, &mut alloc, &mut container_omap, name, blocks, sb.block_count)
        .map_err(|e| format!("{}", e))?;
    container_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).map_err(|e| format!("commit: {}", e))?;

    if blocks == 0 {
        eprintln!("Volume '{}': reserve removed", name);
    } else {
        eprintln!("Volume '{}': reserve set to {} blocks", name, blocks);
    }
    Ok(())
}

fn run_rekey(image: &str, old_passphrase: &str, new_passphrase: &str) -> Result<(), String> {
    use engram_fs::crypto::Keybag;
    use engram_fs::block::zero_block;
    use engram_fs::checkpoint::checkpoint_commit;

    let (mut dev, mut alloc, mut sb) = open_image(image)?;

    // Find the encrypted volume (check root first, then scan catalog).
    let (record, _) = engram_fs::fuse_fs::load_volume(&dev, &sb, "root", false)?;
    if !record.encrypted || record.keybag_block == 0 {
        return Err("volume is not encrypted — nothing to rekey".into());
    }

    // v2 volumes rekey through the slot hierarchy: both keybag copies and
    // the CKB watermark move, or the revoked passphrase keeps opening the
    // volume through the stale mirror (FINDING 3).
    if record.encryption_mode >= 3 {
        return run_rekey_v2(&mut dev, &mut alloc, &mut sb, &record,
            old_passphrase, new_passphrase);
    }

    // Read current keybag.
    let mut kb_block = zero_block();
    dev.read_block_plain(record.keybag_block, &mut kb_block)
        .map_err(|e| format!("read keybag: {}", e))?;

    let keybag = Keybag::from_block(&kb_block)
        .map_err(|e| format!("parse keybag: {}", e))?;

    // Rekey: decrypt with old passphrase, re-encrypt with new.
    let new_keybag = keybag.rekey(old_passphrase.as_bytes(), new_passphrase.as_bytes())
        .map_err(|e| format!("{}", e))?;

    // Write new keybag to the same block.
    let new_kb_data = new_keybag.to_block();
    dev.write_block_plain(record.keybag_block, &new_kb_data)
        .map_err(|e| format!("write keybag: {}", e))?;

    // Checkpoint to persist.
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).map_err(|e| format!("commit: {}", e))?;

    eprintln!("Passphrase changed successfully. Data is unchanged (same VEK).");
    eprintln!("Note: rekey does not rotate the volume key. Anyone who already holds the key, or an \
               older copy of the image and its old passphrase, keeps access.");
    Ok(())
}

/// The v2 half of `run_rekey`.
///
/// The slot that opens with the old passphrase is refilled under the new one
/// (keeping its kind, label and creation time — a re-filled slot is a new
/// wrap, not a new credential), the generation bumped VKB is written to BOTH
/// keybag blocks, and the CKB entry's `vkb_generation` watermark advances
/// with it (FINDING 3). Writing only the primary would leave the stale
/// mirror in place, and the revoked passphrase would keep opening the volume
/// through it. The VEK itself never changes, so no data block moves.
///
/// Crash semantics, stated honestly. The writes are TWO-PHASE, with a
/// `dev.sync()` barrier between them: VKB pair → sync → CKB pair → sync →
/// commit. The CKB writes only ENTER the dirty cache after both VKB copies
/// are durable, and one flush walks its HashMap in any order — without the
/// phase barrier a crash could persist "CKB at gen N+1, VKB still at gen N",
/// and the watermark check in `unlock_v2` would then refuse BOTH passphrases
/// on a coherent pre-rekey image (nothing was actually revoked, yet the
/// volume would stay closed). The possible crash states are now exactly:
///
/// (a) before the VKB barrier: any SUBSET of the VKB pair durable, the CKB
///     still at the old watermark. Highest-generation-wins in
///     `read_volume_keybag` picks a coherent keybag out of whatever
///     survived, and the watermark never exceeds it — one of the two
///     passphrases opens the volume.
/// (b) after the VKB barrier: both VKB copies are durable, so the OLD
///     passphrase surviving a later crash is impossible — but the NEW
///     passphrase can be in effect although rekey reported failure. That
///     direction is accepted: no credential is ever resurrected, and the
///     operator's remedy is to try the new passphrase or rekey again.
/// (c) after the CKB barrier but before the slot write: a durable CKB newer
///     than the checkpoint that names it — fsck's torn-rekey warning
///     applies, and any commit re-vouches it.
fn run_rekey_v2(
    dev: &mut engram_fs::block::BlockDevice,
    alloc: &mut engram_fs::allocator::Allocator,
    sb: &mut engram_fs::superblock::Superblock,
    record: &engram_fs::volume::VolumeRecord,
    old_passphrase: &str,
    new_passphrase: &str,
) -> Result<(), String> {
    use engram_fs::checkpoint::checkpoint_commit;
    use engram_fs::crypto::vek_id;

    // A corrupt record must not turn into a write to block 0 (the
    // superblock): the rekey overwrites BOTH keybag blocks unconditionally,
    // so a missing mirror locator refuses before anything is written.
    if record.vkb_mirror == 0
        || record.vkb_mirror == engram_fs::block::BLOCK_ADDR_INVALID
    {
        return Err(format!(
            "volume record has no valid keybag mirror (vkb_mirror = {}) — \
             refusing to rekey: both copies must move together",
            record.vkb_mirror));
    }

    let mut vkb = engram_fs::fuse_fs::read_volume_keybag(
        dev, record.keybag_block, record.vkb_mirror)?;

    if record.volume_uuid != [0; 16] && vkb.volume_uuid != record.volume_uuid {
        return Err(format!(
            "parse keybag: keybag at {} belongs to a different volume",
            record.keybag_block));
    }

    // Proof before any write: the old passphrase must open a slot.
    let (slot_idx, vek) = vkb.unlock(old_passphrase.as_bytes())
        .map_err(|e| format!("unlock keybag: {}", e))?;

    vkb.set_generation(vkb.generation() + 1);
    let uuid = vkb.volume_uuid;
    {
        let old_slot = &vkb.slots()[slot_idx];
        let kind = old_slot.kind;
        let created = old_slot.created;
        let label = old_slot.label;
        let label_len = label.iter().position(|&b| b == 0).unwrap_or(label.len());
        vkb.slots_mut()[slot_idx]
            .fill(&uuid, &vek, new_passphrase.as_bytes(),
                kind, &label[..label_len], created)
            .map_err(|e| format!("refill keybag slot: {}", e))?;
    }
    let vkb_data = vkb.to_block();
    dev.write_block_plain(record.keybag_block, &vkb_data)
        .map_err(|e| format!("write keybag: {}", e))?;
    dev.write_block_plain(record.vkb_mirror, &vkb_data)
        .map_err(|e| format!("write keybag mirror: {}", e))?;
    // Phase-1 barrier: both VKB copies durable BEFORE the CKB write enters
    // the cache, or a crash can strand a watermark above every durable VKB
    // generation and lock the volume out of both passphrases (see above).
    dev.sync().map_err(|e| format!("sync keybags: {}", e))?;

    // Advance the CKB watermark so a rolled-back older VKB is recognisable.
    // The VEK is unchanged, hence the same vek_id — set anyway, the entry
    // rewrite costs nothing and keeps the receipt honest by construction.
    let mut ckb = engram_fs::fuse_fs::read_container_keybag(dev, sb)?;
    let mut entry = match ckb.find(&record.volume_uuid) {
        Some((_, e)) => e.clone(),
        None => {
            let mut e = engram_fs::crypto::CkbEntry::empty();
            e.volume_uuid = record.volume_uuid;
            e.vkb_block = record.keybag_block;
            e.vkb_mirror = record.vkb_mirror;
            e
        }
    };
    entry.vkb_generation = vkb.generation();
    entry.vek_id = vek_id(&record.volume_uuid, &vek);
    ckb.upsert(entry);
    ckb.set_generation(ckb.generation() + 1);
    let ckb_data = ckb.to_block();
    dev.write_block_plain(sb.ckb_block, &ckb_data)
        .map_err(|e| format!("write container keybag: {}", e))?;
    dev.write_block_plain(sb.ckb_mirror, &ckb_data)
        .map_err(|e| format!("write container keybag mirror: {}", e))?;
    // Phase-2 barrier: the CKB pair durable before the checkpoint that
    // points at it (the slot write). A crash here is case (c) above.
    dev.sync().map_err(|e| format!("sync keybags: {}", e))?;
    sb.ckb_generation = ckb.generation();
    sb.ckb_crc32c = engram_fs::checksum::crc32c(&ckb_data);

    // Checkpoint to persist (the commit also recomputes ckb_crc32c from the
    // durable bytes — same value, recomputed against what landed).
    alloc.flush(dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(dev, sb, alloc).map_err(|e| format!("commit: {}", e))?;

    eprintln!("Passphrase changed successfully. Data is unchanged (same VEK).");
    eprintln!("Note: rekey does not rotate the volume key. Anyone who already holds the key, or an \
               older copy of the image and its old passphrase, keeps access.");
    Ok(())
}

/// Migrate a v1-encrypted volume (`encryption_mode` 0 or 1) to the v2
/// per-volume key hierarchy, keeping the SAME VEK: no data block is
/// re-encrypted or moved.
///
/// Crash safety (FINDING 1) is the whole shape of this function. The v1
/// keybag block is NEVER overwritten and never freed before the commit:
///
/// 1. The passphrase is proven against the v1 keybag (the VEK is recovered)
///    BEFORE anything is written.
/// 2. Four FRESH blocks are allocated for the v2 hierarchy (VKB primary +
///    mirror, CKB primary + mirror) and written.
/// 3. Only then does one commit flip the volume record (mode 3, new keybag
///    block, volume UUID) and the superblock's `ckb_*` locator. This commit
///    is the ONLY point of no return.
/// 4. After the commit, the old v1 keybag block is unref'd and a second
///    commit persists the free. Losing the second commit to a crash leaves
///    an allocated-but-unreferenced block that the next fsck reclaims.
///
/// Every crash state is therefore either a valid v1 image (old keybag block
/// and old record intact) or a valid v2 image — never something in between.
fn run_migrate(image: &str, passphrase: &str) -> Result<(), String> {
    use engram_fs::block::zero_block;
    use engram_fs::checkpoint::checkpoint_commit;
    use engram_fs::crypto::{vek_id, CkbEntry, ContainerKeybag, Keybag, VolumeKeybag,
                            SLOT_KIND_PASSPHRASE};
    use engram_fs::volume::VolumeCatalog;
    use rand::RngCore;

    let (mut dev, mut alloc, mut sb) = open_image(image)?;

    if sb.ckb_block != 0 {
        return Err("image already has a container keybag — it is already on \
                    the v2 key hierarchy".into());
    }

    let (record, _) = engram_fs::fuse_fs::load_volume(&dev, &sb, "root", false)?;
    // The same predicate the other v1 keybag paths use — `encrypted` with a
    // keybag block — narrowed to the v1 volume-wide family: mode 2 (per-file)
    // has no volume-wide target to migrate to, and modes >= 3 are v2 already.
    if !record.encrypted || record.keybag_block == 0 {
        return Err("volume is not encrypted — nothing to migrate".into());
    }
    if record.encryption_mode >= 3 {
        return Err("volume already uses the v2 key hierarchy".into());
    }
    if record.encryption_mode == 2 {
        return Err("volume uses per-file v1 encryption — migrate covers \
                    volume-wide v1 (modes 0/1) only".into());
    }

    // Proof BEFORE any write: the passphrase must recover the VEK from the
    // v1 keybag, or nothing below may happen.
    let mut kb_block = zero_block();
    dev.read_block_plain(record.keybag_block, &mut kb_block)
        .map_err(|e| format!("read keybag: {}", e))?;
    let keybag = Keybag::from_block(&kb_block)
        .map_err(|e| format!("parse keybag: {}", e))?;
    let vek = keybag.unlock(passphrase.as_bytes())
        .map_err(|e| format!("unlock keybag: {}", e))?;

    // Build the v2 volume keybag around that SAME VEK, under a fresh random
    // volume UUID (the salt input that binds the slot to this volume).
    let mut volume_uuid = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut volume_uuid);
    let mut vkb = VolumeKeybag::new(volume_uuid);
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    vkb.slots_mut()[0]
        .fill(&volume_uuid, &vek, passphrase.as_bytes(), SLOT_KIND_PASSPHRASE, b"", created)
        .map_err(|e| format!("create keybag: {}", e))?;
    vkb.vek_id = vek_id(&volume_uuid, &vek);
    vkb.set_generation(1);

    // Four FRESH blocks. record.keybag_block is never reused — overwriting
    // the v1 keybag before the commit is what made the first cut of this
    // unrecoverable (FINDING 1).
    let vkb_block = alloc.alloc().map_err(|e| format!("alloc keybag block: {}", e))?;
    let vkb_mirror = alloc.alloc().map_err(|e| format!("alloc keybag mirror: {}", e))?;
    let ckb_block = alloc.alloc().map_err(|e| format!("alloc container keybag: {}", e))?;
    let ckb_mirror = alloc.alloc().map_err(|e| format!("alloc container keybag mirror: {}", e))?;

    let vkb_data = vkb.to_block();
    dev.write_block_plain(vkb_block, &vkb_data)
        .map_err(|e| format!("write keybag: {}", e))?;
    dev.write_block_plain(vkb_mirror, &vkb_data)
        .map_err(|e| format!("write keybag mirror: {}", e))?;

    let mut ckb = ContainerKeybag::new();
    ckb.set_generation(1);
    ckb.upsert(CkbEntry {
        volume_uuid,
        vkb_block,
        vkb_mirror,
        vkb_generation: vkb.generation(),
        vek_id: vkb.vek_id,
        flags: 0,
    });
    let ckb_data = ckb.to_block();
    dev.write_block_plain(ckb_block, &ckb_data)
        .map_err(|e| format!("write container keybag: {}", e))?;
    dev.write_block_plain(ckb_mirror, &ckb_data)
        .map_err(|e| format!("write container keybag mirror: {}", e))?;
    // The keybags must be durable before the checkpoint that points at them.
    dev.sync().map_err(|e| format!("sync keybags: {}", e))?;

    // ── POINT OF NO RETURN ───────────────────────────────────────────
    // The record flip + the superblock locator, in one commit. Before it:
    // a valid v1 image. After it: a valid v2 image.
    let mut updated = record.clone();
    updated.encryption_mode = 3;
    updated.volume_uuid = volume_uuid;
    updated.keybag_block = vkb_block;
    updated.vkb_mirror = vkb_mirror;

    let mut container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    catalog.update(&dev, &mut alloc, &mut container_omap, &updated)
        .map_err(|e| format!("update volume record: {}", e))?;
    container_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    sb.ckb_block = ckb_block;
    sb.ckb_mirror = ckb_mirror;
    sb.ckb_generation = ckb.generation();
    sb.ckb_crc32c = engram_fs::checksum::crc32c(&ckb_data);
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).map_err(|e| format!("commit: {}", e))?;

    // AFTER the commit: release the v1 keybag block. A crash losing this
    // second commit leaves an allocated-but-unreferenced block — the next
    // fsck reports and reclaims it; the volume is already fully v2. The same
    // is true of an ERROR here: the point of no return is behind us, the
    // image is fully v2 and re-migrate would be refused, so a janitorial
    // failure is reported as success-with-a-warning, not "migrate failed".
    let release_old_keybag = (|| -> Result<(), String> {
        // Zeroed before it is freed, in the same commit (t-2153, #18). A
        // freed block keeps its bytes until it is reused, and a v1 keybag
        // still unwraps the VEK with the old passphrase, even after a rekey
        // has revoked it in the v2 keybag.
        dev.write_block_plain(record.keybag_block, &engram_fs::block::zero_block())
            .map_err(|e| format!("zero v1 keybag block: {}", e))?;
        alloc.unref_block(record.keybag_block)
            .map_err(|e| format!("release v1 keybag block: {}", e))?;
        alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        checkpoint_commit(&mut dev, &mut sb, &mut alloc)
            .map_err(|e| format!("commit: {}", e))?;
        Ok(())
    })();
    if let Err(e) = release_old_keybag {
        eprintln!("migrate: the volume IS migrated — the v2 commit already \
                   landed. Only releasing the old v1 keybag block failed \
                   ({}); fsck will reclaim it.", e);
    }

    eprintln!("Migrated volume '{}' to the v2 key hierarchy (mode 3). \
               Data is unchanged (same VEK); the passphrase still opens it.",
        record.name);
    Ok(())
}

fn run_defrag(
    image: &str,
    analyze_only: bool,
    dry_run: bool,
    threshold: usize,
    volume_name: &str,
    passphrase: Option<&str>,
) -> Result<(), String> {
    if analyze_only {
        let (dev, _alloc, sb) = open_image_with_passphrase(image, passphrase)?;
        let report = engram_fs::fuse_fs::defrag_analyze(&dev, &sb, volume_name, threshold)?;
        eprintln!("{}", report);
    } else {
        let (mut dev, mut alloc, mut sb) = open_image_with_passphrase(image, passphrase)?;
        // defrag_run persists everything itself (omap, catalog, commit) —
        // committing here with a dropped omap used to free blocks the
        // on-disk inodes still referenced.
        let report = engram_fs::fuse_fs::defrag_run(&mut dev, &mut alloc, &mut sb, volume_name, threshold, dry_run)?;
        eprintln!("{}", report);
    }
    Ok(())
}

fn run_defrag_online(mountpoint: &str, threshold: usize, analyze_only: bool) -> Result<(), String> {
    use std::ffi::CString;

    let root_path = if mountpoint.ends_with('/') {
        CString::new(format!("{}.", mountpoint)).unwrap()
    } else {
        CString::new(format!("{}/.", mountpoint)).unwrap()
    };

    let cmd = if analyze_only {
        "analyze".to_string()
    } else if threshold != 2 {
        format!("run --threshold {}", threshold)
    } else {
        "run".to_string()
    };

    // Trigger defrag via virtual xattr on root inode.
    let trigger_name = CString::new("engram.defrag_trigger").unwrap();
    let ret = unsafe {
        libc::setxattr(
            root_path.as_ptr(),
            trigger_name.as_ptr(),
            cmd.as_ptr() as *const libc::c_void,
            cmd.len(),
            0,
        )
    };
    if ret != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("setxattr defrag_trigger: {}", err));
    }

    // Read status.
    let status_name = CString::new("engram.defrag_status").unwrap();
    let mut buf = vec![0u8; 4096];
    let len = unsafe {
        libc::getxattr(
            root_path.as_ptr(),
            status_name.as_ptr(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
        )
    };
    if len < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("getxattr defrag_status: {}", err));
    }
    let status = std::str::from_utf8(&buf[..len as usize]).unwrap_or("(invalid utf8)");
    eprintln!("Online defrag: {}", status);
    Ok(())
}

fn run_send(
    image: &str,
    snap_name: &str,
    base_snap: Option<&str>,
    volume_name: &str,
    passphrase: Option<&str>,
) -> Result<(), String> {
    use engram_fs::snapshot::{SnapshotCatalog, snapshot_open, snapshot_diff};
    use engram_fs::fuse_fs::load_volume;
    use engram_fs::sendrecv;

    let (dev, alloc, sb) = open_image_with_passphrase(image, passphrase)?;

    // Load the volume (for per-file encryption VEK if needed).
    let (record, _vol_omap) = load_volume(&dev, &sb, volume_name, false)?;

    // If per-file encrypted, unlock so reads can decrypt.
    if record.encrypted {
        if let Some(pass) = passphrase {
            let _ = engram_fs::fuse_fs::unlock_volume(&dev, &record, pass.as_bytes())?;
        }
    }

    // Load snapshot catalog.
    if sb.snapshot_catalog_root == 0 {
        return Err("no snapshots in this image".into());
    }
    let container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
    let catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);

    // Look up the target snapshot.
    let snap_rec = catalog.lookup(&dev, &container_omap, snap_name)
        .map_err(|e| format!("snapshot lookup '{}': {}", snap_name, e))?;
    let (snap_omap, snap_vol) = snapshot_open(&snap_rec, sb.sampling_factor);

    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    if let Some(parent_name) = base_snap {
        // Incremental send: diff between parent and child snapshots.
        let parent_rec = catalog.lookup(&dev, &container_omap, parent_name)
            .map_err(|e| format!("parent snapshot lookup '{}': {}", parent_name, e))?;

        let diff = snapshot_diff(&dev, &parent_rec, &snap_rec)
            .map_err(|e| format!("snapshot diff: {}", e))?;

        let bytes = sendrecv::send_incremental(
            &dev, &alloc, &snap_vol, &snap_omap,
            parent_name, snap_name, record.volume_id,
            &diff, &mut out,
        ).map_err(|e| format!("{}", e))?;

        eprintln!("Sent incremental stream: {} bytes ({} changes)",
            bytes, diff.len());
    } else {
        // Full send.
        let bytes = sendrecv::send_full(
            &dev, &alloc, &snap_vol, &snap_omap,
            snap_name, record.volume_id, &mut out,
        ).map_err(|e| format!("{}", e))?;

        eprintln!("Sent full stream: {} bytes", bytes);
    }

    Ok(())
}

fn run_receive(
    image: &str,
    volume_name: &str,
    passphrase: Option<&str>,
) -> Result<(), String> {
    use engram_fs::fuse_fs::load_volume;
    use engram_fs::sendrecv;

    let (mut dev, mut alloc, mut sb) = open_image_with_passphrase(image, passphrase)?;

    // Load volume.
    let (record, mut omap) = load_volume(&dev, &sb, volume_name, false)?;
    let mut vol = engram_fs::volume::Volume::open(record.clone(), sb.sampling_factor);

    // If per-file encrypted, unlock so writes can re-encrypt.
    let mut per_file_vek = None;
    if record.encrypted {
        if let Some(pass) = passphrase {
            per_file_vek = engram_fs::fuse_fs::unlock_volume(&dev, &record, pass.as_bytes())?;
        }
    }
    if let Some(vek) = per_file_vek {
        vol.set_per_file_vek(vek);
    }

    let stdin = std::io::stdin();
    let mut input = stdin.lock();

    // Peek at header to determine stream type.
    let mut buf = Vec::new();
    std::io::copy(&mut input, &mut buf)
        .map_err(|e| format!("read stdin: {}", e))?;
    let cursor = std::io::Cursor::new(&buf);

    // Try to detect stream type from header.
    let mut peek = std::io::Cursor::new(&buf);
    let header = sendrecv::StreamHeader::from_reader(&mut peek)
        .map_err(|e| format!("parse stream header: {}", e))?;

    let report = match header.stream_type {
        sendrecv::StreamType::Full => {
            sendrecv::receive_full(&dev, &mut alloc, &mut vol, &mut omap, cursor)
                .map_err(|e| format!("{}", e))?
        }
        sendrecv::StreamType::Incremental => {
            // An incremental stream may only delete what its own base snapshot
            // held; without that base it gets no delete authority at all.
            let base = if sb.snapshot_catalog_root != 0 {
                let container_omap = engram_fs::fuse_fs::load_container_omap(&sb);
                let catalog = engram_fs::snapshot::SnapshotCatalog::with_root(
                    sb.snapshot_catalog_root);
                catalog.lookup(&dev, &container_omap, &header.parent_name)
                    .ok()
                    .map(|rec| engram_fs::snapshot::snapshot_open(&rec, sb.sampling_factor))
            } else {
                None
            };
            if base.is_none() {
                eprintln!("warning: base snapshot '{}' is not in this image — \
                           delete records in the stream will be refused",
                          header.parent_name);
            }
            sendrecv::receive_incremental(&dev, &mut alloc, &mut vol, &mut omap, cursor,
                base.as_ref().map(|(o, v)| (v, o)))
                .map_err(|e| format!("{}", e))?
        }
    };

    // Persist through the shared path: it updates the volume catalog AND the
    // legacy superblock fields. Updating only the catalog left sb.volume_root
    // and sb.omap_root pointing at the pre-receive volume, so the command
    // reported success on an image fsck could no longer even open.
    engram_fs::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap)?;

    eprintln!("Receive complete: {} inodes created, {} deleted, {} modified, {} bytes written",
        report.inodes_created, report.inodes_deleted, report.inodes_modified, report.bytes_written);
    if report.deletes_refused > 0 {
        eprintln!("warning: refused {} delete record(s) — the stream asked to \
                   remove entries its own base snapshot never contained",
                  report.deletes_refused);
    }

    Ok(())
}

fn run_trim(image: &str, dry_run: bool, force: bool, passphrase: Option<&str>) -> Result<(), String> {
    let (mut dev, alloc, sb) = open_image_with_passphrase(image, passphrase)?;

    let report = engram_fs::fuse_fs::trim_image(&mut dev, &alloc, &sb, dry_run, force)?;

    if dry_run {
        eprintln!("Dry run: would trim {} blocks ({} bytes) in {} runs",
            report.blocks_trimmed, report.bytes_reclaimed, report.runs_punched);
    } else {
        eprintln!("Trimmed {} blocks ({} bytes) in {} runs",
            report.blocks_trimmed, report.bytes_reclaimed, report.runs_punched);
        if !dev.trim_supported() {
            eprintln!("Note: backing filesystem does not support PUNCH_HOLE — no space reclaimed");
        }
    }
    Ok(())
}
