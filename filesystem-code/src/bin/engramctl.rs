//! engramctl — ENGRAM-fs operator interface. See docs/ENGRAMCTL-SPEC.md.
fn main() {
    let argv: Vec<String> = std::env::args().collect();
    std::process::exit(engram_fs::ctl::main(argv));
}
