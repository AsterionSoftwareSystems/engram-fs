# ENGRAM-fs

A virtual filesystem inspired by APFS architecture, adapted to run as a software layer on standard storage backends.

**Core concepts:** copy-on-write, snapshots, clones, space sharing, checkpoint-based crash safety.

**Language:** Rust (core), Python (tooling).

**Repository:** `engram-fs/`

---

*The name reflects the project's foundational idea: every write leaves a trace, every state is recoverable, every structure is deterministic — like an engram encoded in storage.*
