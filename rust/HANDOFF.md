# Handoff - terminal core to Rust

Where the port stands (2026-12-07, first session):

- **Done and proven**: the JNI pipeline is live. `rust/terminal-core` (cdylib, jni crate) is built
  by cargo; `TerminalCore.java` loads it; `TerminalEmulator.append` hands each chunk to Rust when
  the emulator is in the ground state. Rust returns one segment plan per chunk and writes printable
  ASCII cells straight into the Java row arrays (`applySegments` + `nativeRunCells`). All 146 JVM
  tests pass with the Rust path enabled.
- **Measured** (EmuBench in `rust/research/bench/`, release build, aarch64 device):
  escape-heavy mixed output 4.5 -> 5.9 MB/s (1.30x); plain text 8.7 -> 7.5 MB/s (~0.87x). The
  remaining hot spot is the buffer/scroll work (`TerminalBuffer` ring, `doLinefeed`,
  `scrollDownOneLine`) plus per-line JNI delegates for wrap, not parsing.
- **Ceiling of the current design**: the JVM suite reads package-private row state directly, so
  TerminalRow/TerminalBuffer stay authoritative Java objects. Real gains beyond ~1.3x need the
  buffer ported too, writing the same Java fields from Rust (a much larger slice).
- **Build**: `cd rust/terminal-core && cargo build --release` (device ABI, aarch64 here). The APK's
  jniLibs packaging needs an x86_64 host with the NDK (the NDK here is x86_64-only); on-device
  proof uses the Termux toolchain and Gradle's JVM tests.
- **Kill switch**: `java -Dtermux.terminal.core=java ...` runs the pure Java emulator.
- Read [MAP.md](MAP.md) for the unit state, [DECISIONS.md](DECISIONS.md) for ADR-010 (the boundary
  design), and load the `rust-anything` skill for the next session.
