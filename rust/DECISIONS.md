# Decisions - termux-zen terminal core in Rust

Numbered in order, never renumbered. A changed decision gets a new ADR that supersedes the old one.
The user settled every decision below in the grilling rounds of 2026-12-07.

## ADR-001: Rust replaces the terminal emulation core, not the Android app
Status: accepted (2026-12-07)
Context: termux-zen is a 26k-LOC Java Android app (Termux fork). Activities, Services, Compose UI and
the terminal View all need the Android framework, which has no Rust equivalent. The hot path on every
byte of terminal output is the emulation core in `terminal-emulator` (5,486 LOC, 20 JVM test suites),
which is plain Java logic.
Decision: Keep the Android app in Java/Kotlin. Rewrite the terminal emulation core in Rust behind JNI.
Consequences: The APK keeps its Java UI; the Rust library ships per ABI (`jniLibs`). No Rust GUI work.

## ADR-002: Scope is the portable emulation core only
Status: accepted (2026-12-07)
Context: The `terminal-emulator` package mixes pure emulation (TerminalEmulator, TerminalBuffer,
TerminalRow, TerminalOutput, ByteQueue, WcWidth, TextStyle, TerminalColors) with Android-facing
classes (TerminalSession, KeyHandler, JNI, TerminalBitmap, TerminalSixel, ITermImage, AndroidUtils,
Logger).
Decision: Port the portable emulation core. Keep the Android-facing classes in Java.
Consequences: `TerminalSession` keeps owning the pty and Android calls; the Rust core owns the screen
state and escape-sequence parsing.

## ADR-003: Equivalence bar is byte-for-byte terminal output
Status: accepted (2026-12-07)
Context: A terminal emulator that renders differently is a regression, and the module already has 20
JVM test suites that encode the expected behavior.
Decision: The port must reproduce the original's output and state exactly, proven by the recorded
cases (generated edge cases, the JVM suite's calls, and extra inputs). `diff` must be N/N and `gate`
must pass with no loosened comparison.
Consequences: No "close enough" rendering; a mismatch is a bug in the port, never in the recording.

## ADR-004: End state is bindings - the JNI boundary is permanent
Status: accepted (2026-12-07)
Context: This is an Android app; the Java side keeps its callers and its Android integration.
Decision: Use `--end-state bindings`. The Java API stays the same and the Rust port sits behind it for
good; nothing is deleted at cut-over.
Consequences: The binding surface is public API. The Java classes that remain must keep their current
signatures for the rest of the app.

## ADR-005: Coarse JNI boundary - the emulator state lives in Rust
Status: accepted (2026-12-07)
Context: A terminal processes a byte stream; per-byte JNI crossings would be slower than pure Java.
Decision: `TerminalEmulator` plus the buffer/row state become one Rust object. The Java side keeps a
thin shim with the same public API and makes one JNI call per `process(byte[])` chunk (plus
state queries).
Consequences: The Rust object owns the screen, scrollback, cursor and parser state. No per-byte calls.

## ADR-006: Target arm64-v8a only
Status: accepted (2026-12-07)
Context: The APK ships x86, x86_64, armeabi-v7a and arm64-v8a. This device is aarch64 and it is the
only ABI the user asked for.
Decision: Build and prove the Rust library for arm64-v8a.
Consequences: Other ABIs keep the Java implementation until the user asks for them.

## ADR-007: Verification is JVM tests + recorded cases + on-device replay
Status: accepted (2026-12-07)
Context: The 20 JVM suites run on this host (verified passing through Gradle, offline) and the device
is available for the Android build.
Decision: Use the JVM suites' calls and generated cases as the recorded proof; replay the built
Android library on the device at the end.
Consequences: Host-side `diff`/`gate` decide the port; the on-device replay proves the JNI build.

## ADR-008: Ship only if the port is not slower
Status: accepted (2026-12-07)
Context: The goal is a faster app, not a rewrite for its own sake.
Decision: `bench` must show the Rust port is not slower than the Java original as its callers call it.
If it is slower, keep the Java implementation and report it.
Consequences: A green `gate` alone does not switch the code on.

## ADR-009: Checkpoints after each unit
Status: accepted (2026-12-07)
Context: This port outlasts one session.
Decision: Stop and report to the user after each unit's `gate` (here: the terminal-emulator unit)
before the next unit or the cut-over.
Consequences: The user approves each unit before work continues.

## ADR-010: Boundary is a per-chunk segment plan; the buffer stays Java
Status: accepted (2026-12-07), supersedes ADR-005
Context: The 20 JVM suites read package-private state directly (`TerminalRow.mText`,
`TerminalColors.COLOR_SCHEME.mDefaultColors`), so TerminalRow/TerminalBuffer cannot become
JNI-backed shims without rewriting the proof itself. The profile shows `append -> processCodePoint
-> emitCodePoint -> setChar` as the hot path. Per-byte JNI callbacks measured 5x slower than Java
(0.94 vs 4.92 MB/s), so callbacks are not an option.
Decision: Rust scans each output chunk and hands Java one segment plan (`applySegments(byte[],
int[])`: positive = printable ASCII run to emit, negative = bytes for `processByte`). Java keeps
the buffer, rows and escape state machine. Rust only fast-paths while it can prove Java is in the
ground state (conservative escape tracker in `rust/terminal-core/src/lib.rs`).
Consequences: Byte order and the original state machine are untouched; the kill switch
`-Dtermux.terminal.core=java` restores the pure Java loop. Measured 1.30x on escape-heavy output,
~0.9x on plain text: the remaining hot spot is the cell write (`TerminalRow.setChar`), which is
the next slice.

## ADR-011: Fast runs carry line breaks; Rust does linefeed, wrap and full-screen scroll
Status: accepted (2026-12-09), supersedes ADR-010
Context: ADR-010 left CR/LF, pending wraps and scrolling in Java, at one JNI entry per text
segment plus a Java `processCodePoint` per line break. Plain scrolling text measured 0.87-0.90x
of Java on this device: every line paid a native entry, a Java linefeed/scroll, and the row
clear. The buffer/row objects must stay Java (the JVM suite reads their fields), but nothing
except the escape state machine needs to run in Java for ground-state bytes.
Decision: Extend the fast run to CR/LF/VT/FF in the ground state. `nativeRunCells` reproduces
`doLinefeed`, the `emitCodePoint` pending-wrap step and the whole-screen
`TerminalBuffer.scrollDownOneLine` (ring bump, transcript growth, blanking via Java's own
`TerminalRow.clear`), writing the same Java fields. Anything it cannot reproduce exactly -
scroll regions, horizontal margins, terminal-bitmap rows, not-yet-allocated blank rows, wide
rows - delegates that byte to Java and re-reads the mirrored state. `applySegments` consumes a
segment's leading line breaks in Java, and its remainder loop uses `processCodePoint` so a
partially processed run keeps CR/LF meaning. Margin/scroll fields are read lazily, only when a
run actually scrolls or wraps.
Consequences: Byte order and the escape state machine are untouched; the kill switch still
restores the pure Java loop. EmuBench (release, interleaved medians): plain 0.90x -> 1.17x vs
Java, escape-heavy mixed unchanged at ~1.0x vs Java. 146/146 JVM tests pass in both modes.

## ADR-012: The parser runs in Rust; Phase 1 gate FAILED (ADR-008)
Status: accepted (2026-12-09); gate verdict FAILED, checkpoint per ADR-009 pending
Context: ADR-011 left every escape sequence to Java's per-byte state machine. Phase 1 moves
sequence parsing to Rust (`rust/terminal-core/src/parser.rs`): `EscapeParser` mirrors Java's
escape states (synced per chunk from `mEscapeState`/`mUtf8ToFollow`/DCS pending-ESC, never
persisted between chunks) and drives segmentation and candidate detection in `nativeAppend`.
Completed in-chunk CSI sequences are applied natively when Java is grounded at their ESC:
CUU/CUD/CUF/CUB (`A`/`B`/`C`/`D`), CUP/HVP (`H`/`f`), CHA (`G`), VPA (`d`), ED (`J`), EL (`K`)
and semicolon-form SGR (`m`), writing the fields `doCsi` would. Completed in-chunk OSC/DCS/APC
string sequences are applied through one Java payload entry per sequence (`applyOscPayload` /
`applyDcsPayload` / `applyApcPayload`) when unguarded and Java is grounded at their ESC.
Decision: Record the Phase 1 boundary and this gate's outcome; do not start Phase 2.
Consequences:
- Remaining delegations to Java, by class: any CSI with a private marker (`?`, `>`, `<`, `=`), a
  final byte outside the applied set, intermediate or otherwise non-plain CSI bytes
  (`parse_csi` returns `None`), and SGR with colon sub-parameters (delegated whole); guarded
  string sequences whole - OSC `1337;` (to BEL/ST) and sixel-setup DCS (to ST), detected in
  Rust from collected code points only; sequences started before the chunk or spanning a chunk
  boundary (chunk rule: never candidates, OSC/DCS guarded to their true terminator);
  everything the ADR-011 run writer already delegated (scroll regions, horizontal margins,
  terminal-bitmap rows, unallocated blank rows, wide rows); and all other escape sequences.
- String payload entries bulk-append only payloads Java's ordinary handlers would collect
  verbatim within `TERMINAL_CONTROL_ARGS__DEFAULT_MAX_LENGTH` (16384 collected chars): OSC
  additionally requires the collected initial value not be 52 or 1337 at the first `;`
  (leading-zero spellings included - those classes' side effects depend on per-codepoint
  timing); DCS additionally rejects a sixel-setup `q`; APC requires every payload byte
  ASCII, including the byte after a stray ESC. Bulk-rejected payloads replay per-codepoint
  through `processByte` inside the same single Java entry.
- Byte order and delegated semantics are unchanged; the kill switch still restores the pure
  Java loop. 157/157 JVM tests pass in both modes (146 baseline + 11 added Tasks 2-4);
  `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` (53),
  `cargo build` and `cargo build --release` are all clean.
- Gate (EmuBench, release `.so`, aarch64, interleaved medians over 7 runs; exact commands in
  HANDOFF.md): **FAILED under ADR-008.** Plain: Java 8.88 MB/s, Rust 7.68 MB/s at the default
  workload (0.87x), and Java 10.58, Rust 8.51 at 10x scale (0.80x). Mixed (escape-heavy):
  Java 4.11, Rust 2.76 at the default workload (0.67x), and Java 6.62, Rust 3.09 at 10x scale
  (0.47x). Rust engagement was verified (without `libterminal_core.so` on the library path the
  "Rust" flag runs at Java speed). The Rust path is neither disabled nor reverted by this
  record; per ADR-008/ADR-009 its disposition is the checkpoint decision.

## ADR-013: Phase 1 optimization (fused scan, batched delegation, direct runs); gate still FAILED (ADR-008)
Status: accepted (2026-12-09); supersedes ADR-012's gate verdict (ADR-012's recorded numbers stand)
Context: Controller measurements on the ADR-012 tip (3000-scale, 7 interleaved runs) isolated
three costs: per-segment `apply_segments_copy` (byte-array alloc + `Vec<i8>` copy + int[] +
JNI entry incl. applySegments' per-call bitmap GC, per text run) dominated the mixed
regression (0.47x); the two extra finder walks re-walking the chunk with EscapeParser +
Utf8Mirror were the plain regression (0.80x); and skipping both finders brought plain to
parity while a single whole-chunk applySegments call reached the ADR-011 baseline on mixed.
The design implemented here attacks exactly those three costs without changing any ruling
(chunk rule, guard precedence, failure-kind split, no persisted parser state, kill switch).
Decision: Record the optimization and this gate's outcome; do not start Phase 2.
Consequences:
- One fused walk (`scan_chunk` in `rust/terminal-core/src/lib.rs`) replaces the three walks:
  same parser sync (DCS-pending value 5 never written to Java), same Utf8Mirror/guard/
  `osc_prefix`/SixelTracker feeding and candidate anchoring/guarded-stickiness, including
  string anchoring on the segment walk's guarded fast path. `scan_segments` /
  `find_csi_candidates` / `find_string_candidates` remain as `#[cfg(test)]` projections;
  the 53 existing cargo tests pass unchanged (54 with one added Pending test).
- Delegated ranges are zero-copy and batched: new Java overload
  `applySegments(byte[], int, int[])` (the 2-arg form delegates with offset 0) lets Rust pass
  the original chunk buffer; delegated ranges accumulate in a contiguous pending region,
  flushed in one call before a candidate is evaluated for native application, before a
  direct positive run, and at chunk end. Failure kinds and `started` semantics are unchanged
  (PreCall + !started -> 0 fallback; anything else -> 1, never replay). The payload copy in
  `apply_string_sequence` now transmutes `&[u8]` to `&[i8]` instead of collecting a `Vec<i8>`.
- Positive runs passing a Rust replication of Java's `applySegments` guards (encoded style
  not a terminal bitmap via `encode_style`, `mUseLineDrawingG0`/`G1` false, not insert mode;
  any failed read delegates) are applied directly by the extracted run-writer body
  (`run_cells_inner`; the `nativeRunCells` JNI entry is a thin wrapper with unchanged
  pinning/callback behaviour). Partial takes delegate the remainder as a positive segment,
  exactly Java's remainder loop. Leading CR/LF delegate as a pending positive prefix rather
  than entering the writer: the writer handles leading breaks identically, but Java's own
  pre-loop comment records they are "cheaper here than a native call", and breaks-only
  segments between escapes would otherwise pay a full writer entry per CRLF; delegating the
  prefix reproduces the combined Java pre-loop + writer behaviour exactly (JVM suite green
  in Rust mode). Mid-run breaks still go to the writer. All ADR-001..ADR-012 rulings stand.
- Verified: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`
  (54 passed), `cargo build`, `cargo build --release` clean; JVM suite 157/157 in Rust mode
  and 157/157 under the kill switch (JUnit XML counts).
- Gate (EmuBench, release `.so`, aarch64, interleaved medians over 7 runs; exact commands in
  HANDOFF.md): **still FAILED under ADR-008.** Plain: Java 8.32 MB/s, Rust 8.68 MB/s at the
  default workload (1.04x), and Java 9.86, Rust 9.79 at 10x scale (0.99x). Mixed (escape-heavy):
  Java 3.65, Rust 3.59 at the default workload (0.98x), and Java 6.00, Rust 4.06 at 10x scale
  (0.68x). Mixed improved over ADR-012 at both scales (0.67x/0.47x) and plain is at parity
  within noise, but both workloads at both scales at-or-not-slower is not met, so the gate
  fails. The Rust path is neither disabled nor reverted by this record; per ADR-008/ADR-009
  its disposition remains the checkpoint decision.

## ADR-014: Optimization round 2 (parser ASCII fast path, inline breaks-only segments); gate still FAILED (ADR-008)
Status: accepted (2026-12-09); supersedes ADR-013's gate verdict (ADR-012/013 numbers stand)
Context: ADR-013's controller ablations (3000-scale) indicted two remaining costs: the parser
walk's per-byte dispatch on ground-state ASCII (plain text), and one batched
`applySegments` flush per line in escape-heavy output — a breaks-only CRLF segment appended
to the pending region after each SGR reset was flushed at the next candidate evaluation
(~108 flushes/chunk, ~1 segment each). Ablations also showed native CSI application is
≈neutral, direct runs help, and entering the run writer per breaks segment is worse than
delegating; the delegation-only ceiling (0.814x) meant the gap had to come from cheaper
Rust-side work, not flush elimination alone.
Decision: Record round 2 and this gate's outcome; do not start Phase 2.
Consequences:
- `EscapeParser::feed` fast path (`rust/terminal-core/src/parser.rs`): from the ground state
  (`ESC_NONE`, no UTF-8 pending) every non-ESC byte `< 0x80` returns `Feed::Ground` with no
  state change. Exact against the previous dispatch byte-class by byte-class: printables and
  DEL took `dispatch_default`'s `ESC_NONE` arm, the C0 intercepts (incl. BEL/BS/HT/LF/VT/FF/
  CR/SO/SI) took `unchanged()`, CAN/SUB in ground are no-ops, and ESC is the only ground byte
  that changes state. One added unit test pins all 127 non-ESC ASCII bytes and the ESC
  transition; cargo tests 55 passed (was 54).
- Inline breaks-only segments (`inline_breaks` in `lib.rs`): a breaks-only positive segment
  with an empty pending region (the CRLF between two escapes) is now handled in Rust without
  a writer entry and without a Java flush — CR to the left margin, LF/VT/FF via
  `linefeed_action` with the writer's `scroll_precheck`/`apply_scroll` inline scroll. Cursor
  row/col and `mAboutToAutoWrap` are read fresh (the dispatch mirror may be stale), margins
  and the scroll group are read strictly before use — the dispatch mirror never loads
  `total_rows`, so the writer's lazy ensures alone would always fail `scroll_safe` and every
  scrolling LF would still delegate (caught by engagement counters during this round; the
  strict scroll-group read fixed it). Any failed read or unsafe scroll stops the loop and
  only the unconsumed remainder delegates, so partial takes stay byte-exact. Java fields are
  written back per byte (`flush_cursor` on scrolls, `last_emitted` untouched — Java's CR/LF
  never write it). Leading-break prefixes of longer runs keep ADR-013 delegation; grounded
  re-reads for CSI/string candidates are unchanged. Accepted delta, shared with ADR-011
  mid-run breaks: the per-call `doTerminalBitmapsGC` is skipped for inlined bytes.
- Measured micro-lever, kept: candidate ops are taken by ownership (`Option::take`) instead
  of cloning the SGR parameter list per evaluation. Isolated bench on top of the two changes
  above: mixed@3000 Rust median 4.26 -> 4.38 MB/s (+2.8%; ratio flat on session variance),
  tests green. The alternative lever (skipping the grounded re-read when the walk was
  grounded at the anchor) was not taken: its gain is two field reads per candidate and its
  exactness rests on guard-region ordering arguments for fast-path strings, which was judged
  too shaky for a silent-divergence risk.
- Verified: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`
  (55 passed), `cargo build`, `cargo build --release` clean; JVM suite 157/157 in Rust mode
  and 157/157 under the kill switch (JUnit XML counts, cleanTest).
- Gate (EmuBench, release `.so`, aarch64, interleaved medians over 7 runs; exact commands in
  HANDOFF.md): **still FAILED under ADR-008.** Plain: Java 8.88 MB/s, Rust 9.99 MB/s at the
  default workload (1.13x), and Java 10.72, Rust 11.51 at 10x scale (1.07x). Mixed
  (escape-heavy): Java 3.82, Rust 3.88 at the default workload (1.02x), and Java 6.45,
  Rust 4.50 at 10x scale (0.70x). Rust absolute medians rose at every row versus ADR-013
  (mixed@3000 4.06 -> 4.50 MB/s; plain@3000 9.79 -> 11.51 MB/s, the parser fast path) and
  three of four rows are now at-or-above Java, but mixed at 10x scale remains well below,
  so the gate fails. Per-line JNI operations in the writer entry, native SGR application
  and the inline breaks now dominate what remains. The Rust path is neither disabled nor
  reverted by this record; per ADR-008/ADR-009 its disposition remains the checkpoint
  decision.

## ADR-015: Controller verification rerun confirms ADR-014 (gate still FAILED, mixed@3000)
Status: accepted (2026-12-09); supersedes nothing (ADR-014 numbers stand; this records an independent rerun)
Context: The controller re-ran the full gate at the round-2 tip (9720d210) as final verification:
cargo fmt/clippy clean, cargo test 55 passed, JVM 157/157 in Rust mode and under the kill
switch (JUnit XML counts, cleanTest both modes). EmuBench interleaved medians over 7 runs,
same invocation as HANDOFF.md: mixed@300 Java 4.67 / Rust 4.42 MB/s (0.95x), plain@300 Java
9.29 / Rust 10.24 (1.10x), mixed@3000 Java 6.47 / Rust 4.46 (0.69x), plain@3000 Java 10.86 /
Rust 11.68 (1.08x).
Decision: The ADR-008 verdict is unchanged: **still FAILED**, solely clear-cut on mixed@3000
(0.69x here, 0.70x in ADR-014); mixed@300 is borderline across sessions (1.02x there, 0.95x
here); plain passes at both scales in both sessions. No further optimization was attempted in
this record: the remaining mixed steady-state gap is per-line JNI operation count in the
writer/CSI paths (round traces: ~110 direct runs and ~208 candidate evaluations per 8 KiB
chunk), and closing it would need a deeper redesign (e.g. fewer JNI field/array ops per run,
or Phase 2's buffer ownership) rather than another dispatch tweak. The Rust path is neither
disabled nor reverted by this record; per ADR-008/ADR-009 its disposition remains the
checkpoint decision. No Phase 2 work has started.

## ADR-016: Chunk-scoped mirror with batched sync-out and grounded trust; gate still FAILED (ADR-008)
Status: accepted (2026-12-10); supersedes the relevant boundary parts of ADR-010/011/012
(mirror ownership, per-segment/per-candidate Java field traffic); ADR-013/014/015 numbers stand
Context: ADR-015 left mixed@3000 at 0.69-0.70x with ~110 writer entries, ~208 candidate
evaluations and (before round 2) ~108 flushes per 8 KiB chunk; the residue was per-line JNI
operation count — writer-entry field reads, fresh cursor/margin reads per candidate, four
field writes per SGR, per-byte write-backs in `inline_breaks`, pinned array writes per
segment, and two grounded re-reads per candidate. Temporary counters on the ADR-015 tip
(mixed@3000, per chunk: ~3850 field reads, ~2000 field writes, ~110 writer entries, ~157 row
fetches, ~210 grounded re-read evaluations, ~12 flushes) confirmed reads/writes dominated.
Decision: Record the deeper redesign and this gate's outcome; do not start Phase 2.
Consequences:
- Mirror ownership: `nativeAppend` owns one `RunState` (+ one buffered row cache and one
  screen/lines ref pair) for the whole chunk, bulk-synced at chunk entry (cursor/about,
  margins, emu dims, dec flags as one cached value, buffer dims + scroll counters, SGR
  style, mode guards) and deleted on every return path via a wrapper/inner split.
  `run_cells_inner` takes the chunk context instead of building fresh state per call; the
  `nativeRunCells` entry keeps its exact semantics on a temporary context (bulk load,
  sync-out and cleanup before it returns). Dirty groups (cursor, style, last-emitted,
  scroll, row range) are written back only by `sync_out`, which runs before any Java call
  that can observe terminal state — `applySegments` flushes, string payload entries,
  erase `blockSet`/`clearTranscript`, and writer emit/process/slow delegates — and at
  chunk end. With an exception pending `sync_out` does nothing, matching the old
  exception exits. Writer scrolls sync out only the buffered row before
  `scroll_precheck`/clear (a deliberate narrowing of the full sync-out rule: the precheck
  reads only the blank row's bitmap flag at a mirror-computed ring index and
  `TerminalRow.clear` touches only that row, so scroll scalars stay mirror-only until the
  next full sync-out; the row itself must sync because the scroll discards its cache entry).
- Rows: `write_cells` mutates Rust vecs with no pinning; sync-out writes only the dirty
  column range (two region sets). Fetches copy the row arrays into the vecs (one region
  get each, sized by the buffer column count); a seeded just-cleared row instead
  synthesizes its blank vecs from `TerminalRow.clear`'s verified fill semantics. Wide rows
  keep the existing `Fetch::Wide` delegation.
- Appliers are mirror-only: `apply_cursor` strictly loads its group on first use (failed
  load delegates the candidate whole, exception cleared, nothing mutated in Java) and
  otherwise computes exactly as before against the mirror; SGR updates the style mirror
  only; `inline_breaks` uses mirror cursor/margins with no per-byte Java write-back.
  Erase syncs out, calls `blockSet` as before, then invalidates only the row cache —
  verified in `TerminalBuffer.blockSet`/`setChar`: it writes row text/style/line-wrap
  (allocating rows) and neither moves the emulator cursor nor changes style/margin fields.
  ED3 `clearTranscript` additionally zeroes the main buffer's transcript counter, so it
  also drops the counters group and marks `needs_resync`.
- Invalidation/resync: after a dispatch-level delegation (flush, applied payload, writer
  delegate) the row cache and every scalar group are invalidated (`needs_resync`); the
  next mirror need bulk-resyncs from Java — syncing out any lockstep dirty updates first,
  re-fetching screen/lines (a delegated alternate-screen switch replaces the cached refs;
  the JVM suite caught this), and re-reading escape state/UTF-8. The two lockstep
  exceptions that keep the mirror authoritative are the inline scroll clear (its effects
  are applied to the mirror by `apply_scroll` before the call) and `blockSet` (above);
  both invalidate/replace the row cache. External mutation between chunks (resize) is
  covered by the chunk-entry fetch+bulk sync; mid-chunk external mutation is the same
  unsynchronized race Java's own `append` loop has (`append`/`resize` are not
  synchronized) — no locking is invented.
- Grounded trust: candidates record whether the scan walk was grounded (ESC_NONE, no
  UTF-8 pending) immediately before their anchoring ESC. The two per-candidate grounded
  re-reads are skipped only when that flag holds, the pending region was empty at
  evaluation, and no resync is owed — i.e. every byte since chunk entry/last resync was
  Rust-applied/direct/inline in mirror lockstep, or flushed and resynced (the resync
  itself re-reads Java escape state). With a resync owed, the bulk resync's own
  escape-state reads decide, and a not-grounded Java delegates the candidate whole.
  Why Java-in-sequence-but-walk-grounded cannot occur then: Java leaves the ground state
  only by processing sequence bytes, and the only sequence bytes Java processes are
  delegated ranges, each followed by invalidation+resync before any trust; writer
  delegates carry only ground bytes (printable/CR/LF/slow ASCII) that return Java to
  ESC_NONE. Guarded/fast-path strings, private/intermediate/colon CSI and
  started-before/spanning sequences are never evaluated for native application, so
  fast-path ordering arguments never enter. ESC-restart candidates are anchored at an
  ESC the walk was not grounded before, so they keep the classic re-reads; C1/UTF-8
  handling is parser-exact (pinned by the scanner tests), and the remaining overflow
  divergences are safe-direction (a candidate whose parse Java would not reproduce is
  delegated via `op == None`, never applied). Classes that keep re-reads or delegation
  are exactly those: walk-ungrounded candidates, resync-owed candidates (bulk-verified),
  guarded strings, and all pre-existing writer delegate cases.
- Failure semantics: at-most-once `CopyFail` handling is unchanged, with one decided
  addition — on a started PreCall failure the pending allocation exception is cleared
  and the mirror synced out before returning 1 (the applied prefix must reach Java,
  since returning 1 means the chunk will not be replayed; the PreCall failure applied
  nothing in Java). CallFailed keeps its exception pending and skips the sync-out.
- Temporary instrumentation (removed before committing; `git diff` contains none):
  per-chunk field reads ~3850 -> ~1057 (mixed@3000) and ~2000 -> ~92 writes; writer
  entries unchanged (~110, now near-free); row fetches ~157 -> ~71; grounded re-read
  evaluations ~210 -> 0 (trust path; resync-owed evaluations are bulk-verified instead);
  flush calls ~12.5/chunk unchanged. Plain@3000 reads/writes were already low and are
  essentially unchanged in writes. Verified: cargo fmt/clippy clean, cargo test 56
  passed (55 + one grounded-flag pin), JVM suite 157/157 in Rust mode and under the
  kill switch (JUnit XML counts, cleanTest both modes).
- Gate (EmuBench, release `.so`, aarch64, interleaved medians over 7 runs; exact commands
  in HANDOFF.md): **still FAILED under ADR-008**, narrowly. Mixed: Java 4.22 MB/s, Rust
  5.66 MB/s at the default workload (1.34x), and Java 6.27, Rust 6.06 at 10x scale
  (0.97x). Plain: Java 9.08, Rust 10.80 at the default workload (1.19x), and Java 10.92,
  Rust 13.51 at 10x scale (1.24x). Three of four rows pass and mixed@3000 improved from
  0.69-0.70x (ADR-014/015) to 0.96-0.97x across two final-code sessions, but ADR-008
  requires both workloads at both scales at-or-not-slower, so the gate fails. Per the
  tasking for this round the redesign was not spun further after this measurement. The
  Rust path is neither disabled nor reverted by this record; per ADR-008/ADR-009 its
  disposition remains the checkpoint decision. No Phase 2 work has started.

## ADR-017: Grounded-trust bail on unverified resync verdicts (supersedes ADR-016's grounded-trust argument)
Status: accepted (2026-12-10); supersedes the grounded-trust/overflow argument of ADR-016 only
(ADR-016's mirror, sync-out, invalidation and gate records otherwise stand; gate numbers unchanged)
Context: Review of the ADR-016 commit found a Critical hole in the grounded-trust argument.
Intermediate resyncs (`direct_run_style`, `inline_breaks` entry, writer loop-top) checked only
`resync_mirror(...).is_none()`, discarding its `Some(false)` verdict (Java in-sequence) and
clearing `needs_resync`. The parser does not track Java's 16384-char control-args overflow
(`collectTerminalControlArgs` finishSequences mid-string), so ADR-016's "overflow divergences
are safe-direction: Java finishes earlier, then Java grounded too" was wrong: Java finishes
earlier and then **re-enters** a sequence from payload bytes the walk still treats as string
payload. Concrete reachable construction: a BEL-terminated OSC accumulated over 16384 chars
across chunks (Java args persist), tail `ESC[31` immediately before the BEL, then ground
text, then a CSI candidate. The walk completes the OSC at BEL and trusts the candidate;
Java overflow-finished earlier, entered `ESC_CSI(31)` at the tail, and treats BEL as a mere
bell. The intermediate text run's resync saw `Some(false)`, discarded it, the writer applied
the text natively, and the candidate was trusted and applied while Java sat in the phantom
CSI — later delegated bytes then landed as phantom-CSI continuation in Java. A second layer
surfaced while fixing: delegating the bail remainder through the pending mechanism as
positive segments still diverges, because Java's `applySegments` positive path hands runs to
`nativeRunCells`, which prints them as ground text regardless of Java's escape state.
Decision: Record the hole and the fix; gate verdict and numbers from ADR-016 are unchanged.
Consequences:
- Sticky bail: `resync_mirror` itself sets `RunState.bail_to_delegation` on any `Some(false)`
  verdict before returning, so no call site can discard it silently. From that point in the
  chunk, no candidate is applied natively, no direct run is taken, and no inline breaks are
  handled; dispatch delegates everything remaining through the pending region exactly once
  (started/failure semantics unchanged; the Rust-applied prefix stands). `flush_pending`
  syncs out first (prefix reaches Java), then, when bail is set, flips positive pending
  segments to negative so the bail flush runs entirely through Java's `processByte` loop —
  the pure-Java outcome for the remaining bytes. The flag is per-chunk, survives
  invalidation, and is checked at every mirror consumer (candidate evaluation, direct-run
  guard, inline breaks, writer entry/loop-top, all appliers). The entry-lockstep fast path
  (bulk load at chunk entry, only Rust-applied bytes since, no `Some(false)` verdict) stays
  trusted exactly as ADR-016 described.
- Overflow re-entry analysis (replacing ADR-016's safe-direction claim): the dangerous class
  is any Java finishSequence that the walk does not mirror — principally the 16384-char
  control-args overflow in OSC/DCS/APC collection, after which following payload bytes are
  ground bytes in Java (printable text, or fresh escape sequences) while the walk still
  collects them as string payload until the terminator. The same shape applies to any future
  Java-side early finish the parser does not track. The bail makes the class safe without
  enumerating it: the first resync after the flush that contained the divergence necessarily
  observes Java's escape_state field directly, and a mismatch bans native application for
  the rest of the chunk. Classes that keep per-candidate re-reads (walk-ungrounded
  candidates) are unaffected in kind: their delegation is followed by a flush-triggered
  resync before any later trust.
- Correction to ADR-016's failure wording: ADR-016 said a pending exception makes `sync_out`
  do nothing "matching the old exception exits". That overclaimed: on the exotic inline
  scroll-clear failure path the pre-mirror writer still flushed cursor fields at run exit
  under the pending exception, whereas the mirror (now and in ADR-016) discards the dirty
  mirror there. The accurate statement is the one in the opt-3 report's Concerns; the
  behaviour is unchanged by this ADR (the clear only fails on a row the precheck excludes).
- Regression proof: `OperatingSystemControlTest.testOscControlArgsOverflowReentryBailsToDelegation`
  constructs the reviewer's scenario end-to-end through `append()` in 8192-byte chunks
  (17000-char OSC payload, `ESC[31` tail before BEL, digit text, SGR candidate) and asserts
  the pure-Java screen/cursor. It fails on the pre-fix code (digits printed by the trusted
  writer; line 1 was `aaaaaaaaaaaaaaaaa123`) and passes post-fix in both modes; expected
  values were derived from a true kill-switch run (`--no-daemon`, since a long-lived Gradle
  daemon does not inherit a later `JAVA_TOOL_OPTIONS`). Verified: cargo fmt/clippy clean,
  cargo test 56 passed; JVM suite 158/158 in Rust mode and under the kill switch (JUnit XML
  counts, cleanTest both modes). Bench at 3000 (7 interleaved runs): mixed Java 8.27 /
  Rust 6.62 MB/s (0.80x, Java session median unusually high; Rust absolute above ADR-016's
  6.06), plain Java 12.06 / Rust 13.37 (1.11x) — the bail never triggers on the EmuBench
  workload (no >16384 strings), so ADR-016's gate verdict (FAILED, mixed@3000 0.97x in its
  sessions) stands unchanged.

## ADR-018: Controller final verification of the redesign (gate still FAILED, mixed@3000)
Status: accepted (2026-12-10); supersedes nothing (ADR-016/017 numbers stand)
Context: Independent controller rerun at the fix tip (ea2ed88d): cargo fmt/clippy clean, cargo
test 56 passed; JVM 158/158 in Rust mode and 158/158 under the kill switch (JUnit XML counts,
`--no-daemon` both modes — a long-lived Gradle daemon does not inherit a later
`JAVA_TOOL_OPTIONS`, so daemon runs can silently execute the wrong mode). EmuBench interleaved
medians over 7 runs (HANDOFF invocation): mixed@300 Java 7.15 / Rust 5.25 MB/s (0.73x; Java
runs bimodal this session, 3.6-8.0 MB/s — short-run variance dominates the 300 scale),
plain@300 Java 8.88 / Rust 10.80 (1.22x), mixed@3000 Java 6.32 / Rust 6.07 (0.96x),
plain@3000 Java 10.58 / Rust 13.55 (1.28x).
Decision: verdict unchanged — **still FAILED under ADR-008**: mixed@3000 is 0.96-0.97x in
three final-code sessions (0.800x in a fourth with an unusually fast Java session), never
at-or-above Java; plain passes at both scales in every final-code session (1.07-1.28x);
mixed@300 is session-dependent (0.73x-1.34x). Recommendation recorded for the checkpoint:
revert the Phase 1 line to the ADR-011 state (plain 1.17x / mixed ~1.0x at the ADR-011
measurement) rather than merge a still-slower mixed steady state; the redesign commits stay
on the branch unmerged as evidence. No Phase 2 work has started.

## ADR-019: User accepts the Phase 1 gate exception (ADR-008 superseded for this measured case only)
Status: accepted (2026-12-10); supersedes ADR-008 for this measured case only (ADR-018's
recommendation superseded by explicit user decision; ADR-008 otherwise stands)
Context: The user was presented the ADR-018 checkpoint result and explicitly picked: accept
the measured exception and merge the processor as is, overriding ADR-008 for this phase.
Measured case (controller-final, ADR-018): mixed@3000 Rust/Java 0.960x (Java 6.32 / Rust
6.07 MB/s, consistent with 0.96-0.97x in three final-code sessions), plain@300 1.22x and
plain@3000 1.28x; correctness cargo 56/56 and JVM 158/158 in both modes. Mixed@300 is
session-dependent (0.73x-1.34x across sessions; short-run variance).
Decision: ADR-008's "ship only if not slower" is superseded **only** for this measured
Phase 1 case with these numbers. Rationale: plain-text speed gains (1.22x/1.28x) plus full
escape-sequence coverage in Rust (parser, native CSI families, batched string sequences,
chunk-scoped mirror) are worth a narrow, measured mixed steady-state deficit (0.960x at
3000-scale) that two optimization rounds and a redesign narrowed from 0.47x. This exception
does not loosen ADR-008 for later phases: Phase 2+/further phases are again judged
not-slower on their own measurements, and this case must not be cited as a general
precedent that a slower mixed gate passes.
Consequences: Phase 1 merges to master as-is at this tip. The kill switch
(`-Dtermux.terminal.core=java`) remains the escape hatch for the mixed deficit in the field.
ADR-012..018 records stand unedited.

## ADR-020: Phase 2 (wide rows, scroll regions, render preparation); gate FAILED (ADR-008, fresh)
Status: accepted (2026-12-11); supersedes nothing (ADR-019's exception is not carried over;
ADR-001..019 and their numbers stand unedited)
Context: Phase 2 (Tasks 6-8 on `phase2-buffer`, base `0c2c7dbf` after Phase 1 merged by the
ADR-019 user exception) moved three remaining hot classes from per-byte Java delegation into
Rust, judged fresh under ADR-008 in this gate session. The ADR-019 exception covers only the
measured Phase 1 case; it does not loosen ADR-008 here.
Decision: Record what moved, what stayed delegated, and this gate's outcome; stop before
Task 10 (ADR-009 checkpoint, no Phase 3 started).
Consequences:
- What moved (Task 6): wide/unicode rows — ASCII cells on a `Fetch::Wide` row (a row already
  containing wide/surrogate/combining chars) are now written from Rust via per-cell
  `TerminalRow.setChar(col, codePoint, style)` JNI calls in the same single
  `nativeAppend`/`nativeRunCells` entry, classifying per cell (mid-row / last-column /
  stop), syncing the buffered row out first and invalidating/refetching the row cache after,
  with the pre-existing `emitAsciiRunSlow` whole-sub-run delegation as the failure fallback.
  Found and fixed in the Task 6 fix round: the original `setChar` JNI descriptor was wrong
  (`(IJI)V` instead of the actual `(IIJ)V`), so the first Task 6 commit's setChar path was
  inert fallback-only until the fix made it live; behaviour was correct throughout via the
  fallback, and the full suite passing with the path live is the first real evidence for it.
  The same fix round mirrors `emitCodePoint`'s autowrap footer (`about` flag) exactly at all
  three width-1 advance sites.
- What moved (Task 7): scroll regions — a linefeed or pending-wrap scroll inside a vertical
  scroll region (`0 <= top < bottom <= rows`, no horizontal margins, buffer/emu dims matching,
  `buf_rows <= total_rows`) is now applied inline in Rust, reproducing
  `TerminalBuffer.scrollDownOneLine(top, bottom, style)`: the two fixed bands are rotated by
  moving row references in the Java `mLines` array in Java's exact order (zero JNI work for
  the full-screen subcase, both band lengths 0), `mScreenFirstRow` bumps mod `mTotalRows`,
  the transcript counter increments capped at `total_rows - screen_rows`, the emulator scroll
  counter increments, and the blank row (its source slot computed by inverting the two
  rotations) is cleared via Java's own `TerminalRow.clear(style)`. Mirror scalars stay
  mirror-only until the next sync-out, as in ADR-016.
- What moved (Task 8): render preparation — new own JNI entry
  `nativePrepareRows(TerminalEmulator, char[][], long[][], int[])` fills reusable prepared
  text/style/used arrays on `TerminalBuffer` (`prepareDisplayRows()`), fetching screen/lines
  once and copying each screen row (`getSpaceUsed`, `mText[0..used)`, `mStyle[0..columns)`)
  with one region get/set per array; the Java side allocates every screen row first
  (preserving the renderer's old allocation side effect) and reallocates prepared arrays on
  length mismatch (resize, and combining-growth of `mText`). Java fields remain authoritative
  (the entry reads them; there is no sync-out concept for a render snapshot).
  `TerminalRenderer` calls `prepareDisplayRows()` once per frame and reads screen rows from
  the snapshot. A back-reference (`TerminalBuffer.mEmulator`, set by the `TerminalEmulator`
  constructor on both buffers) supplies the emulator argument the fixed native signature
  requires; standalone buffers and inactive (non-active-screen) buffers use the identical
  Java fill.
- What stayed delegated, by name: resize (all forms, Java; covered by chunk-entry bulk sync);
  horizontal margins (the emulator `blockCopy`/`blockSet` between-margins branch);
  bitmap-carrying and not-yet-allocated (null) blank-source rows on a scroll (Java allocates /
  removes scrolled-out bitmaps first); wide codepoints themselves (non-ASCII bytes never enter
  a Rust run — the scanner delegates them to Java via pending/`processByte`, so Java still
  writes the wide char; only later ASCII cells on that row take the Task 6 setChar path);
  transcript rows in the renderer (negative `topRow` rows keep the exact direct-field reads:
  allocate + `mText`/`getSpaceUsed()`/`getStyle()`); and all ADR-016/017 classes unchanged —
  guarded OSC `1337;`/sixel-DCS strings, started-before/spanning-chunk sequences (chunk rule),
  private-marker/non-plain/colon CSI, sequences delegating under the ADR-017 sticky bail, and
  the writer's other delegate cases. Kill switch (`-Dtermux.terminal.core=java`) unchanged.
- Verified: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`
  (59 passed), `cargo build` and `cargo build --release` all clean; JVM suite 162/162 in Rust
  mode and 162/162 under the kill switch (JUnit XML counts, `cleanTestDebugUnitTest` forced,
  `--no-daemon` both modes — a long-lived daemon does not inherit a later `JAVA_TOOL_OPTIONS`).
- Gate (EmuBench, release `.so`, release Java classes refreshed with
  `:terminal-emulator:compileReleaseJavaWithJavac`, aarch64, interleaved alternating
  Java/Rust, medians over 7 runs per mode per workload per scale; exact invocation in
  HANDOFF.md): **FAILED under ADR-008**, judged fresh (ADR-019 not carried over).

  | Workload (EmuBench repeats) | Java median | Rust median | Ratio Rust/Java |
  |---|---|---|---|
  | mixed, 300 (1,056,971 bytes) | 2.94 MB/s | 3.02 MB/s | 1.027x |
  | plain, 300 (418,890 bytes) | 7.26 MB/s | 8.50 MB/s | 1.171x |
  | mixed, 3000 (10,689,303 bytes) | 5.72 MB/s | 5.33 MB/s | 0.932x |
  | plain, 3000 (4,248,890 bytes) | 9.67 MB/s | 12.10 MB/s | 1.251x |

  Three of four rows pass in this session; mixed@3000 (0.932x) does not, so ADR-008's
  both-workloads-at-both-scales requirement is not met and the gate fails. For context only
  (not the verdict basis): the ADR-018 controller-final Phase 1 session measured mixed@300
  0.73x (bimodal Java), plain@300 1.22x, mixed@3000 0.96x, plain@3000 1.28x; absolute medians
  vary by session, and no claim is made here that Phase 2 caused the mixed@3000 ratio
  difference in either direction. Rust engagement was verified (with no `.so` on the library
  path, single sanity runs were Java-like: mixed@300 3.52, plain@300 7.83, mixed@3000 5.62,
  plain@3000 9.72 MB/s — at 3000 essentially the Java medians and well below the Rust
  plain@3000 median of 12.10 MB/s).
- Checkpoint: gate FAILED recorded truthfully; the Rust path is neither disabled nor reverted
  by this record, and no code was changed by the gate task. Per ADR-008/ADR-009, stop before
  Task 10 and report Phase 2 to the user; no Phase 3 work has started. Disposition (merge,
  further optimization, or revert) is the checkpoint decision.

## ADR-021: Controller final verification of Phase 2 (gate still FAILED)
Status: accepted (2026-12-11); supersedes nothing (ADR-020 numbers stand)
Context: Independent controller rerun at the Phase 2 gate tip (4ca5b050), heavy-claimed:
cargo fmt/clippy clean, cargo test 59 passed; JVM 162/162 in Rust mode and 162/162 under the
kill switch (JUnit XML counts, `--no-daemon` both modes). EmuBench interleaved medians over
7 runs (HANDOFF invocation): mixed@300 Java 5.83 / Rust 3.92 MB/s (0.67x), plain@300 Java
10.24 / Rust 9.08 (0.89x), mixed@3000 Java 7.23 / Rust 5.29 (0.73x), plain@3000 Java 10.89 /
Rust 11.99 (1.10x).
Decision: verdict unchanged — **still FAILED under ADR-008**: mixed@3000 is below Java in
every recorded session (0.69x pre-redesign, 0.96-0.97x post-redesign, 0.932x at the Phase 2
gate session, 0.73x here; Java-side session variance is large while Rust absolutes are
comparatively stable ~5.3-6.1 MB/s). Plain passes at 3000 in every session and at 300 in
most. Phase 2 does not switch on by this gate; disposition is the ADR-009 checkpoint
decision (ADR-019's exception was Phase-1-only and is not extended). No Phase 3 work has
started.

## ADR-022: User accepts the Phase 2 gate exception (ADR-008 superseded for this measured case only)
Status: accepted (2026-12-11); supersedes ADR-008 for this measured Phase 2 case only
(ADR-020/021 numbers and the ADR-018 revert recommendation superseded by explicit user
decision; ADR-019 remains Phase-1-only)
Context: The user was presented the ADR-020/021 Phase 2 checkpoint result and explicitly
picked: accept the exception and merge Phase 2 as executed, same pattern as ADR-019.
Measured case, judged fresh under ADR-008: gate session (ADR-020) mixed@3000 0.932x
(Java 5.72 / Rust 5.33 MB/s), plain@3000 1.251x (9.67 / 12.10), mixed@300 1.027x,
plain@300 1.171x; controller rerun (ADR-021) mixed@3000 0.732x
(Java 7.23 / Rust 5.29 MB/s, a fast-Java session), plain@3000 1.101x (10.89 / 11.99).
Correctness in both measurements: cargo 59/59, JVM 162/162 in both modes.
Decision: ADR-008's "ship only if not slower" is superseded **only** for this measured
Phase 2 case with these numbers. Rationale: coverage completeness — wide-row `setChar`
batching, inline scroll-region rotation, and `nativePrepareRows` render preparation now
run in Rust with Java fields authoritative and byte-for-byte state (162/162 both modes) —
plus plain-text speed (1.17x-1.28x across sessions). This exception does not loosen
ADR-008 for later phases: Phase 3 is again judged not-slower on its own measurements,
and neither ADR-019 nor this ADR-022 may be cited as a general precedent that a slower
gate passes.
Consequences: Phase 2 merges to master as-is at this tip. ADR-012..021 records stand
unedited. No Phase 3 work has started.


