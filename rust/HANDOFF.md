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
  through `processByte` in the same single entry. 158/158 JVM tests pass in both modes
  (146 baseline + 12 added in Tasks 2-4 and the grounded-trust fix). Round 2 (ADR-014) added a ground-state ASCII fast
  path in `EscapeParser::feed` and inline handling of breaks-only segments with nothing
  pending (`inline_breaks`: CR/LF/VT/FF in Rust, writer scroll machinery, remainder
  delegates); candidate ops are taken by ownership instead of cloned. Round 3 (ADR-016)
  made the mirror chunk-scoped: `nativeAppend` bulk-syncs one `RunState` at chunk entry,
  appliers/inline breaks/writer mutate only the mirror, row writes buffer in Rust vecs
  (dirty range written back at sync-out points before any Java call that observes state,
  and at chunk end), delegations invalidate + bulk-resync (re-fetching screen/lines, which
  catches alternate-buffer switches), and grounded candidates skip their re-reads under
  the lockstep conditions in ADR-016.
- **Phase 1 gate: FAILED under ADR-008, exception accepted by explicit user decision
  (ADR-019)** - see Measured. ADR-017 supersedes ADR-016's grounded-trust argument with the sticky-bail fix (gate numbers unchanged). The Phase 1 performance
  optimizations (ADR-013: one fused scan walk, batched zero-copy delegation, direct positive
  runs; ADR-014: parser ASCII fast path, inline breaks-only segments; ADR-016: chunk-scoped
  mirror, batched row sync-out, grounded trust) improved both workloads over ADR-012 and put
  plain above Java at both scales, but mixed@3000 still trails Java (0.960x controller-final),
  so the gate fails under ADR-008. The user accepted this measured exception (ADR-019:
  ADR-008 superseded only for this case; rationale plain-text speed + full escape coverage)
  and Phase 1 merges as-is. No Phase 2 work has started.
- **Measured** (EmuBench, release build, this aarch64 device, interleaved medians over 7 runs,
  alternating Java/Rust; exact invocation below). This table supersedes the ADR-014/015
  tables (mixed 1.02x/0.70x, plain 1.13x/1.07x at 300/3000 in ADR-014; controller rerun
  0.95x/0.69x in ADR-015; those numbers stand in DECISIONS.md, as do the ADR-012/013
  numbers). Pre-Phase-1 baseline (ADR-011): plain Java 10.5 MB/s, Rust 12.3 (1.17x);
  mixed Java ~5.4, Rust ~5.4 (~1.0x, Java ranged 2.7-6.9).

  | Workload (EmuBench repeats) | Java median | Rust median | Ratio |
  |---|---|---|---|
  | mixed, 300 (default, 1,056,971 bytes) | 4.22 MB/s | 5.66 MB/s | 1.34x |
  | mixed, 3000 (10,689,303 bytes) | 6.27 MB/s | 6.06 MB/s | 0.97x |
  | plain, 300 (418,890 bytes) | 9.08 MB/s | 10.80 MB/s | 1.19x |
  | plain, 3000 (4,248,890 bytes) | 10.92 MB/s | 13.51 MB/s | 1.24x |

  A second final-code session measured mixed@3000 at 0.963x (Java 6.40 / Rust 6.16) and
  plain@3000 at 1.251x, consistent with the table. Verdict unchanged: still FAILED
  (ADR-008) — now solely on mixed@3000, and narrowly (0.96-0.97x across both sessions,
  up from 0.69-0.70x in ADR-014/015); the other three rows pass in both sessions.

  Controller verification rerun at the fix tip (ADR-018, separate session): mixed@300
  Java 7.15 / Rust 5.25 (0.73x; Java runs bimodal 3.6-8.0 MB/s — the 300 scale is
  short-run/JIT-variance dominated), plain@300 8.88 / 10.80 (1.22x), mixed@3000 6.32 /
  6.07 (0.96x), plain@3000 10.58 / 13.55 (1.28x). Mixed@3000 is therefore 0.96-0.97x in
  three final-code sessions (0.800x in a fourth with an unusually fast Java session);
  plain passes at both scales in every final-code session.

  Plain is above Java at both scales and mixed@300 passes, but mixed@3000 remains just
  below Java in steady state, so the gate fails under ADR-008. (ADR-012's engagement
  check — no `.so` on the path runs at Java speed — stands for the mechanism; Rust
  medians here differ from the interleaved Java medians at every row.)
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
- Read [MAP.md](MAP.md) for the unit state, [DECISIONS.md](DECISIONS.md) for ADR-016 (the
  chunk-mirror redesign and the still-failed gate; ADR-014/013/012 record the earlier
  rounds and numbers), and load the `rust-anything` skill for the next session.
