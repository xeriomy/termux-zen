# Handoff - terminal core to Rust

Where the port stands (2026-12-09, second session):

- **Done and proven**: the scroll/linefeed path moved to Rust (ADR-011). Fast runs now carry
  CR/LF/VT/FF as well as printable ASCII, and `nativeRunCells` reproduces `doLinefeed`,
  pending-wrap handling and the whole-screen ring scroll inline, writing the same Java fields
  (`mLines` row contents and wrap flags, `mScreenFirstRow`, `mActiveTranscriptRows`,
  `mScrollCounter`, cursor and `mAboutToAutoWrap`). Scroll regions, horizontal margins,
  bitmap rows, unallocated blank rows and wide rows still delegate to Java
  (`emitCodePoint`/`processCodePoint`/`emitAsciiRunSlow`), after which the mirrored state is
  re-read. `applySegments` consumes a segment's leading line breaks in Java so CRLF-only
  segments never pay a JNI entry. All 146 JVM tests pass with the Rust path enabled and with
  `-Dtermux.terminal.core=java`.
- **Measured** (EmuBench, release build, aarch64 device, interleaved medians over 5-7 runs):
  plain text Java 10.5 MB/s, first slice 9.4 MB/s (0.90x), this slice 12.3 MB/s (1.17x vs
  Java); escape-heavy mixed Java ~5.4 MB/s, first slice ~5.3 MB/s, this slice ~5.4 MB/s
  (equal within device noise; Java's own runs ranged 2.7-6.9 MB/s). A stricter local harness
  with full JIT warmup (`Bench2`, kept outside the repo) shows plain ahead of Java on both
  harnesses, and mixed trailing Java in steady state for both the first slice and this one -
  the mixed gap is Java's escape handling, which this design does not move.
- **Ceiling of the current design**: the JVM suite reads package-private row state directly, so
  TerminalRow/TerminalBuffer stay authoritative Java objects and Rust writes their fields.
  Escape-sequence bytes still run Java's state machine per byte.
- **Build**: `cd rust/terminal-core && cargo build` (debug, for the JVM tests'
  `java.library.path`) and `cargo build --release` (for bench). Rebuild the debug library
  after any Rust change: Gradle does not rebuild it, and the JVM tests will happily run a
  stale `.so`. The APK's jniLibs packaging needs an x86_64 host with the NDK (the NDK here
  is x86_64-only); on-device proof uses the Termux toolchain and Gradle's JVM tests.
- **Kill switch**: `java -Dtermux.terminal.core=java ...` runs the pure Java emulator. For a
  Gradle test run, pass it through the environment so test workers inherit it:
  `JAVA_TOOL_OPTIONS=-Dtermux.terminal.core=java ./gradlew :terminal-emulator:testDebugUnitTest --offline`.
- Read [MAP.md](MAP.md) for the unit state, [DECISIONS.md](DECISIONS.md) for ADR-011 (the
  extended boundary), and load the `rust-anything` skill for the next session.
