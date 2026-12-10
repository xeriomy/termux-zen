# Handoff - terminal core to Rust

Where the port stands (2026-12-11, Phase 2 gate):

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
  run-writer cases that Phase 2 did not move (horizontal margins, bitmap rows, unallocated
  blank rows; scroll regions and wide rows are handled as described under Phase 2 below), and
  all other escape sequences. Inside the payload entries, bulk append applies
  only to verbatim-collected payloads within the 16384-char default args bound (OSC also
  rejects initial values 52/1337, DCS also rejects a sixel-setup `q`, APC also rejects any
  non-ASCII byte including after a stray ESC); bulk-rejected payloads replay per-codepoint
  through `processByte` in the same single entry. At Phase 1, 158/158 JVM tests passed in both modes
  (146 baseline + 12 added in Tasks 2-4 and the grounded-trust fix). Round 2 (ADR-014) added a ground-state ASCII fast
  path in `EscapeParser::feed` and inline handling of breaks-only segments with nothing
  pending (`inline_breaks`: CR/LF/VT/FF in Rust, writer scroll machinery, remainder
  delegates); candidate ops are taken by ownership instead of cloned. Round 3 (ADR-016)
  made the mirror chunk-scoped: `nativeAppend` bulk-syncs one `RunState` at chunk entry,
  appliers/inline breaks/writer mutate only the mirror, row writes buffer in Rust vecs
  (dirty range written back at sync-out points before any Java call that observes state,
  and at chunk end), delegations invalidate + bulk-resync (re-fetching screen/lines, which
  catches alternate-buffer switches), and grounded candidates skip their re-reads under
  the lockstep conditions in ADR-016. Phase 2 (ADR-020) then moved three more classes:
  (Task 6) ASCII cells on wide/unicode rows are written from Rust via per-cell
  `TerminalRow.setChar` JNI calls (sync-out first, row cache invalidated/refetched after,
  `emitAsciiRunSlow` fallback on failure) — the wide codepoints themselves still arrive via
  Java's pending/`processByte` path; the Task 6 fix round also found/fixed a wrong `setChar`
  JNI descriptor (`(IJI)V` -> `(IIJ)V`) that had left the first setChar path inert. (Task 7)
  scroll-region linefeeds/wrap scrolls are applied inline by rotating row references in the
  Java `mLines` array exactly as `TerminalBuffer.scrollDownOneLine` does (fixed bands),
  with screen-first-row/transcript/scroll counters updated in the mirror. (Task 8) render
  preparation is batched into `nativePrepareRows` (Java `prepareDisplayRows()` allocates
  screen rows and prepared arrays first, a `TerminalBuffer.mEmulator` back-reference supplies
  the native entry's emulator argument, and `TerminalRenderer` reads screen rows from the
  prepared snapshot; transcript rows keep direct field reads). Current counts: 162/162 JVM
  tests pass in both modes and 59 cargo tests pass (see Measured for the Phase 2 gate).
- **Phase 1 gate: FAILED under ADR-008, exception accepted by explicit user decision
  (ADR-019)** - see Measured. ADR-017 supersedes ADR-016's grounded-trust argument with the sticky-bail fix (gate numbers unchanged). The Phase 1 performance
  optimizations (ADR-013: one fused scan walk, batched zero-copy delegation, direct positive
  runs; ADR-014: parser ASCII fast path, inline breaks-only segments; ADR-016: chunk-scoped
  mirror, batched row sync-out, grounded trust) improved both workloads over ADR-012 and put
  plain above Java at both scales, but mixed@3000 still trails Java (0.960x controller-final),
  so the gate fails under ADR-008. The user accepted this measured exception (ADR-019:
  ADR-008 superseded only for this case; rationale plain-text speed + full escape coverage)
  and Phase 1 merges as-is. Phase 2 (Tasks 6-8) was implemented on
  `phase2-buffer`; its fresh ADR-008 gate FAILED (ADR-020, see Measured — the ADR-019
  exception was not carried over) and the user then accepted this measured exception too
  (ADR-022: ADR-008 superseded only for this Phase 2 case; rationale coverage
  completeness + plain speed), so Phase 2 merges as-is. No Phase 3 work has started.
- **Measured** (EmuBench, release build, this aarch64 device, interleaved medians over 7 runs
  per mode per workload per scale, alternating Java/Rust; exact invocation below). This is
  the Phase 2 gate table (ADR-020) and supersedes the Phase 1 table that preceded it here;
  all prior tables and numbers stand in DECISIONS.md (ADR-011 baseline plain 1.17x / mixed
  ~1.0x; ADR-012..015 earlier rounds; ADR-016/018 Phase 1 final sessions — controller-final
  ADR-018: mixed@300 0.73x (bimodal Java), plain@300 1.22x, mixed@3000 0.96x, plain@3000
  1.28x). Release Java classes were refreshed with
  `:terminal-emulator:compileReleaseJavaWithJavac` (so Task 8's
  `TerminalBuffer.prepareDisplayRows`/`TerminalEmulator` changes are included) and EmuBench
  was recompiled against the mockable `android.jar` in the invocation below, which still
  exists at the recorded transforms path.

  | Workload (EmuBench repeats) | Java median | Rust median | Ratio |
  |---|---|---|---|
  | mixed, 300 (default, 1,056,971 bytes) | 2.94 MB/s | 3.02 MB/s | 1.027x |
  | plain, 300 (418,890 bytes) | 7.26 MB/s | 8.50 MB/s | 1.171x |
  | mixed, 3000 (10,689,303 bytes) | 5.72 MB/s | 5.33 MB/s | 0.932x |
  | plain, 3000 (4,248,890 bytes) | 9.67 MB/s | 12.10 MB/s | 1.251x |

  Verdict: **FAILED under ADR-008, judged fresh** (ADR-019's exception covers only the
  measured Phase 1 case and is not carried over) — plain passes at both scales and
  mixed@300 passes (1.027x), but mixed@3000 is 0.932x, so the both-workloads-at-both-scales
  requirement is not met. Absolute medians vary by session; no claim is made that Phase 2
  caused the mixed@3000 difference from ADR-018's 0.96x in either direction. Controller
  verification rerun (ADR-021, separate session): mixed@300 Java 5.83 / Rust 3.92 (0.67x;
  300-scale runs are high-variance), plain@300 10.24 / 9.08 (0.89x), mixed@3000 6.32 / 5.29
  (0.73x), plain@3000 10.89 / 11.99 (1.10x) — verdict unchanged, FAILED. Rust engagement
  was verified: single sanity runs with no `.so` on the library path were Java-like
  (mixed@300 3.52, plain@300 7.83, mixed@3000 5.62, plain@3000 9.72 MB/s — at 3000
  essentially the Java medians above, and well below the Rust plain@3000 median of
  12.10 MB/s). The Rust path is neither disabled nor reverted by this record; work stops
  at the ADR-009 checkpoint before Task 10, and no Phase 3 work has started.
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
  Rust now parses and applies the CSI families above, batches whole string sequences into
  one Java entry each, writes ASCII cells on wide rows via `setChar`, scrolls scroll regions
  inline, and batches screen-row render preparation into `nativePrepareRows`. Still Java:
  resize, horizontal margins, bitmap/unallocated blank rows, the wide codepoints themselves
  (via the scanner's pending/`processByte` path), transcript-row direct reads in the renderer,
  and the guarded/spanning sequence classes named under Done (ADR-016/017), which still run
  Java's state machine per byte.
- **Build**: `cd rust/terminal-core && cargo build` (debug, for the JVM tests'
  `java.library.path`) and `cargo build --release` (for bench). Rebuild the debug library
  after any Rust change: Gradle does not rebuild it, and the JVM tests will happily run a
  stale `.so`. The APK's jniLibs packaging needs an x86_64 host with the NDK (the NDK here
  is x86_64-only); on-device proof uses the Termux toolchain and Gradle's JVM tests.
- **Kill switch**: `java -Dtermux.terminal.core=java ...` runs the pure Java emulator. For a
  Gradle test run, pass it through the environment so test workers inherit it:
  `JAVA_TOOL_OPTIONS=-Dtermux.terminal.core=java ./gradlew :terminal-emulator:testDebugUnitTest --offline`.
- Read [MAP.md](MAP.md) for the unit state, [DECISIONS.md](DECISIONS.md) for ADR-020 (Phase 2
  and its still-failed fresh gate; ADR-019 records the Phase 1 exception, ADR-016 the
  chunk-mirror redesign, ADR-014/013/012 the earlier rounds and numbers), and load the
  `rust-anything` skill for the next session.
