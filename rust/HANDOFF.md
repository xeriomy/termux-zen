# Handoff - terminal core to Rust

Where the port stands (2026-12-07, first session):

- **Done and proven**: the JNI pipeline is live. `rust/terminal-core` (cdylib, jni crate) is built
  by cargo; `TerminalCore.java` loads it; `TerminalEmulator.append` hands each chunk to Rust when
  the emulator is in the ground state. Rust returns one segment plan per chunk and Java applies it
  (`applySegments`). All 146 JVM tests pass with the Rust path enabled.
- **Measured** (EmuBench in `rust/research/bench/`, release build, aarch64 device):
  escape-heavy mixed output 4.5 -> 5.9 MB/s (1.30x); plain text 9.7 -> 8.5 MB/s (~0.9x). The
  remaining hot spot is the cell write path (`emitCodePoint` -> `TerminalRow.setChar`), not parsing.
- **Next slice**: move the cell write into Rust for ground-state runs - Rust writes the Java row
  arrays (mText/mStyle) through pinned JNI arrays, keeping the Java fields authoritative so the
  JVM suite still proves behavior. Then re-run bench; the port ships only when it is not slower
  (ADR-008).
- **Build**: `cd rust/terminal-core && cargo build --release` (device ABI, aarch64 here). The APK's
  jniLibs packaging needs an x86_64 host with the NDK (the NDK here is x86_64-only); on-device
  proof uses the Termux toolchain.
- **Kill switch**: `java -Dtermux.terminal.core=java ...` runs the pure Java emulator.
- Read [MAP.md](MAP.md) for the unit state, [DECISIONS.md](DECISIONS.md) for ADR-010 (the boundary
  design), and load the `rust-anything` skill for the next session.
