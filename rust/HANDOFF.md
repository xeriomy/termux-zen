# Handoff - terminal core to Rust

Where the port stands (2026-12-09, Phase 1 gate):

- **Done (Phase 1, ADR-012)**: the escape-sequence parser core now runs in Rust
  (`rust/terminal-core/src/parser.rs`, `EscapeParser` synced per chunk from Java's
  `mEscapeState`/`mUtf8ToFollow`/DCS pending-ESC, never persisted between chunks). It drives
  segmentation, finds completed in-chunk CSI sequences and applies the reproduced families
  natively when Java is grounded at their ESC - CUU/CUD/CUF/CUB (`A`/`B`/`C`/`D`), CUP/HVP
  (`H`/`f`), CHA (`G`), VPA (`d`), ED (`J`), EL (`K`), semicolon-form SGR (`m`) - and finds
  completed in-chunk OSC/DCS/APC string sequences, applying each unguarded one through one
  Java payload entry per sequence. The ADR-011 fast-run/linefeed/scroll path is unchanged.
  Still delegating to Java: private-marker and other-final CSI, non-plain CSI (intermediates),
  SGR colon sub-parameters (whole sequence), guarded OSC `1337;`/sixel-DCS strings (whole, to
  their terminator), sequences started before or spanning the chunk (chunk rule), the ADR-011
  run-writer cases (scroll regions, horizontal margins, bitmap rows, unallocated blank rows,
  wide rows), and all other escape sequences. Inside the payload entries, bulk append applies
  only to verbatim-collected payloads within the 16384-char default args bound (OSC also
  rejects initial values 52/1337, DCS also rejects a sixel-setup `q`, APC also rejects any
  non-ASCII byte including after a stray ESC); bulk-rejected payloads replay per-codepoint
  through `processByte` in the same single entry. 157/157 JVM tests pass in both modes
  (146 baseline + 11 added in Tasks 2-4).
- **Phase 1 gate: FAILED (ADR-008)** - see Measured. The Rust path is left as committed (not
  disabled, not reverted); its disposition is the ADR-009 checkpoint decision. No Phase 2 work
  has started.
- **Measured** (EmuBench, release build, this aarch64 device, interleaved medians over 7 runs,
  alternating Java/Rust; exact invocation below). Pre-Phase-1 baseline (ADR-011): plain Java
  10.5 MB/s, Rust 12.3 (1.17x); mixed Java ~5.4, Rust ~5.4 (~1.0x, Java ranged 2.7-6.9).

  | Workload (EmuBench repeats) | Java median | Rust median | Ratio |
  |---|---|---|---|
  | mixed, 300 (default, 1,056,971 bytes) | 4.11 MB/s | 2.76 MB/s | 0.67x |
  | mixed, 3000 (10,689,303 bytes) | 6.62 MB/s | 3.09 MB/s | 0.47x |
  | plain, 300 (418,890 bytes) | 8.88 MB/s | 7.68 MB/s | 0.87x |
  | plain, 3000 (4,248,890 bytes) | 10.58 MB/s | 8.51 MB/s | 0.80x |

  Rust engagement verified: with no `libterminal_core.so` on `java.library.path`, the same
  "Rust" command runs at Java speed (mixed 4.92 MB/s, plain 9.29 MB/s single runs). At both
  scales both medians are slower than Java, so the gate fails on both workloads; the earlier
  stricter-harness observation that mixed trails Java in steady state is consistent with the
  3000-repeat rows.
- **Bench invocation used** (run from the repo root; compile once, then alternate the Rust and
  Java commands; `3000` rows repeat the same commands with `EmuBench 3000` /
  `EmuBench 3000 plain`):

  ```bash
  javac -cp terminal-emulator/build/intermediates/javac/release/compileReleaseJavaWithJavac/classes:/data/data/com.termux/files/home/.gradle/caches/9.2.1/transforms/0b7440f480ec0bb459863afd2ad27649/transformed/android.jar -d /data/data/com.termux/files/usr/tmp/opencode/embench rust/research/bench/EmuBench.java
  # Rust mode:
  java -Djava.library.path=rust/terminal-core/target/release -cp /data/data/com.termux/files/usr/tmp/opencode/embench:terminal-emulator/build/intermediates/javac/release/compileReleaseJavaWithJavac/classes:/data/data/com.termux/files/home/.gradle/caches/9.2.1/transforms/0b7440f480ec0bb459863afd2ad27649/transformed/android.jar EmuBench 300
  java -Djava.library.path=rust/terminal-core/target/release -cp /data/data/com.termux/files/usr/tmp/opencode/embench:terminal-emulator/build/intermediates/javac/release/compileReleaseJavaWithJavac/classes:/data/data/com.termux/files/home/.gradle/caches/9.2.1/transforms/0b7440f480ec0bb459863afd2ad27649/transformed/android.jar EmuBench 300 plain
  # Java (kill-switch) mode: same commands with -Dtermux.terminal.core=java added:
  java -Dtermux.terminal.core=java -Djava.library.path=rust/terminal-core/target/release -cp /data/data/com.termux/files/usr/tmp/opencode/embench:terminal-emulator/build/intermediates/javac/release/compileReleaseJavaWithJavac/classes:/data/data/com.termux/files/home/.gradle/caches/9.2.1/transforms/0b7440f480ec0bb459863afd2ad27649/transformed/android.jar EmuBench 300
  ```
  The `android.jar` above is the mockable (`unitTests.returnDefaultValues = true`) jar Gradle
  generates in its transforms cache - the plain SDK stub throws on `SystemClock.uptimeMillis()`
  during `TerminalBuffer` construction. Its hash segment may differ on another machine; find
  the transforms `android.jar` whose `SystemClock.uptimeMillis()` returns 0.
- **Ceiling of the current design**: the JVM suite reads package-private row state directly, so
  TerminalRow/TerminalBuffer stay authoritative Java objects and Rust writes their fields.
  Rust now parses and applies the CSI families above and batches whole string sequences into
  one Java entry each; the classes named under Done still run Java's state machine per byte.
- **Build**: `cd rust/terminal-core && cargo build` (debug, for the JVM tests'
  `java.library.path`) and `cargo build --release` (for bench). Rebuild the debug library
  after any Rust change: Gradle does not rebuild it, and the JVM tests will happily run a
  stale `.so`. The APK's jniLibs packaging needs an x86_64 host with the NDK (the NDK here
  is x86_64-only); on-device proof uses the Termux toolchain and Gradle's JVM tests.
- **Kill switch**: `java -Dtermux.terminal.core=java ...` runs the pure Java emulator. For a
  Gradle test run, pass it through the environment so test workers inherit it:
  `JAVA_TOOL_OPTIONS=-Dtermux.terminal.core=java ./gradlew :terminal-emulator:testDebugUnitTest --offline`.
- Read [MAP.md](MAP.md) for the unit state, [DECISIONS.md](DECISIONS.md) for ADR-012 (the
  Phase 1 boundary and failed gate), and load the `rust-anything` skill for the next session.
