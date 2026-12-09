# Deep Rust Phases Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Implement the approved deep-Rust design in three independently shippable phases — full escape parser in Rust, buffer/render preparation in Rust with Java fields authoritative, then heavy-workload mode — each passing byte-for-byte, kill-switch, 146-test and bench gates before the next phase starts.

**Architecture:** The Java/Kotlin Android app and the permanent JNI boundary stay (ADR-001/002/004). Rust in `rust/terminal-core` progressively owns more of the portable emulation core per `append(byte[], int)` chunk — never per-byte JNI callbacks — reproducing Java's exact field writes, and delegates named cases back to Java with state re-sync. Phase 3 adds an app-layer workload mode (opt-in protection plus per-session memory) on top of the proven core.

**Tech Stack:** Rust (cdylib `terminal_core`, `jni = "0.21"`, edition 2021), Java (terminal-emulator), Gradle JVM unit tests (offline), EmuBench (`rust/research/bench/EmuBench.java`), Android app layer for phase 3.

**Spec:** `docs/superpowers/specs/2026-12-07-deep-rust-design.md`

## Global Constraints

Copied from the spec (§4); every task implicitly includes this section.

- Byte-for-byte equivalence (ADR-003): output and observable state reproduce the Java original exactly; recorded cases and the JVM suite's calls diff N/N with no loosened comparison. A mismatch is a port bug.
- Kill switch (ADR-004, ADR-010/011): `-Dtermux.terminal.core=java` still selects the pure Java emulator after every phase. Gradle form: `JAVA_TOOL_OPTIONS=-Dtermux.terminal.core=java ./gradlew :terminal-emulator:testDebugUnitTest --offline`.
- Bench gate per phase (ADR-008): EmuBench must show Rust not slower than Java as callers call it, plain **and** escape-heavy mixed, release build on aarch64, interleaved medians over 5–7 runs (`rust/HANDOFF.md` method). Slower ⇒ phase does not switch on; report instead.
- 146 JVM tests per phase (ADR-003/007): all 146 terminal-emulator JVM tests pass in Rust mode **and** with the kill switch, before the next phase starts. Rebuild the debug `.so` after any Rust change (`cargo build` in `rust/terminal-core`) — Gradle does not rebuild it and tests will run a stale library.
- arm64-v8a only (ADR-006): Rust built and proven for `arm64-v8a` only; other ABIs keep Java.
- Checkpoint after each phase (ADR-009): stop and report to the user after each phase gate passes. Do not start the next phase in the same task/commit series without that report.
- Coarse JNI boundary (ADR-010/011): one (or few) JNI entries per chunk, never per byte; anything not reproduced exactly delegates to Java and mirrored state is re-read.
- Rust gates (every Rust task): `cargo test`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo build` (debug, for JVM tests) and, at phase gates, `cargo build --release` (for bench). Working directory for all cargo commands: `rust/terminal-core`.
- No Android UI rewrite, no Rust GUI framework, no test-expectation edits to fit the port (spec §2 non-goals).

Phase gate protocol (used by Tasks 5, 9, 13 — "run the phase gate"):

```bash
cd rust/terminal-core && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test && cargo build && cargo build --release
```
```bash
./gradlew :terminal-emulator:testDebugUnitTest --offline
JAVA_TOOL_OPTIONS=-Dtermux.terminal.core=java ./gradlew :terminal-emulator:testDebugUnitTest --offline
```
Expected: cargo all green; JVM 146/146 in **both** modes. Then EmuBench plain + mixed in both modes (release `.so`, kill switch on/off, 5–7 interleaved runs, medians): Rust ≥ Java on both workloads. Record exact invocation, device, and medians in `rust/HANDOFF.md` (the repo documents the method, not a fixed classpath — record the precise command used).

## Review Focus

Failure modes the spec implies but existing tests may not exercise. Each line is pinned by the owning task's tests.

1. Escape sequence split across `append()` chunks (CSI params/intermediates, OSC/DCS/APC string payloads, multi-byte UTF-8 pending at chunk end) behaves byte-identically to the same stream delivered unchunked. → Tasks 1–2 (Rust table tests split at every byte position) and Task 4 (JVM split-chunk tests).
2. Delegated cases (scroll regions, horizontal margins, bitmap rows, unallocated blank rows, wide rows) interleaved with fast runs do not leave stale cursor, style, or parser state after re-sync. → Task 2 (resync tests) and Tasks 6–7.
3. Boundary inputs follow Java exactly: CAN/SUB aborting a sequence, stray ESC inside OSC/DCS/APC that is not ST, overlong/invalid UTF-8, C1 controls (ignored). → Task 1 (parser truth table) and Task 3.
4. Resize or alternate-screen switch while a sequence or pending wrap is in flight preserves Java's state (resize itself remains delegated in phase 2 — named, not silent). → Task 7 tests (`ResizeTest`, `CursorAndScreenTest` in both modes).
5. Phase 3 boundaries: pid `<= 0` (not started / finished), `/proc` entry vanishing mid-read, and Android versions where protection is ineffective must report "unknown/unprotected" — never crash, never fabricate a number. → Tasks 11–12.

## File Structure

Current state (verified on `deep-rust-core`): one Rust file (`rust/terminal-core/src/lib.rs`, ~1400 lines) with the conservative `track()` classifier, `nativeAppend` and `nativeRunCells`; Java shim `TerminalCore.java` (54 lines); parser and state machine in `TerminalEmulator.java` (`append` :688, `applySegments` :702, `processByte` :744, `ESC_*` constants :56–173); buffer/rows in `TerminalBuffer.java` / `TerminalRow.java` (`setChar(int,int,long)` :155).

- Create: `rust/terminal-core/src/parser.rs` — pure Rust escape state machine (no JNI), mirroring Java's `ESC_*` values; unit-testable with `cargo test` alone.
- Modify: `rust/terminal-core/src/lib.rs` — JNI dispatch uses the parser; existing field-write machinery (`Ids`, `read_state`, `write_cells`, `nativeRunCells`) extended per task.
- Modify: `terminal-emulator/src/main/java/com/termux/terminal/TerminalCore.java` — native signatures only where a task states them; signatures from earlier phases are consumed unchanged later.
- Modify: `terminal-emulator/src/main/java/com/termux/terminal/TerminalEmulator.java` — `append` dispatch, batch sequence entries (Task 4); `processByte` fallback is **not** deleted in any phase.
- Modify: `terminal-emulator/src/main/java/com/termux/terminal/TerminalBuffer.java`, `TerminalRow.java` — phase 2 only; Java fields remain authoritative, no field is removed or reinterpreted.
- Modify (phase 2 consumption only): the terminal View's per-frame consumer in the `terminal-view` module (`TerminalRenderer.java` is the expected entry point; Task 8 Step 1 confirms the actual consumer before editing).
- Create (phase 3): `app/src/main/java/com/termux/app/terminal/SessionMemory.java`; Modify: `termux-shared/.../TermuxSession.java`, `app/.../TermuxService.java`, `app/.../terminal/TermuxSessionsListViewController.java` — exact touchpoints decided by the Task 10 ADR, recorded there before code.
- Modify (each phase gate): `rust/DECISIONS.md` (new sequential ADR), `rust/HANDOFF.md` (measured numbers + exact commands), `rust/MAP.md` (unit state line).

---

## Phase 1 — Full escape-sequence parser in Rust

### Task 1: Pure Rust parser core (state machine mirroring Java)

**Files:**
- Create: `rust/terminal-core/src/parser.rs`
- Modify: `rust/terminal-core/src/lib.rs` (add `mod parser;` only; `track()` untouched until Task 2)

**Interfaces:**
- Consumes: Java `ESC_*` constant values from `TerminalEmulator.java:56-173`, copied verbatim (starting `ESC_NONE = 0`).
- Produces (fixed for Tasks 2–4):
  - `pub struct EscapeParser { pub state: u8, pub utf8_to_follow: u8 }`
  - `impl EscapeParser { pub fn new() -> Self; pub fn sync(&mut self, state: u8, utf8_to_follow: u8); pub fn feed(&mut self, b: u8) -> Feed; }`
  - `pub enum Feed { Ground, InSequence, SequenceComplete, SequenceAborted }`
  - `pub const ESC_NONE: u8 = 0;` … every `ESC_*` value Java defines, same names/values.

- [ ] **Step 1: Write the failing tests**

In `parser.rs` `#[cfg(test)]`, table-driven: representative streams (CSI final byte, CSI with `?`/`>`/`$`/space/`*`/`"`/`'` intermediates, OSC terminated by BEL, OSC terminated by ST, OSC containing stray ESC not followed by `\`, DCS, APC, two-byte ESC, charset `ESC ( B`, `ESC % G`, CAN (0x18) and SUB (0x1A) aborts, UTF-8 lead byte with continuation split across feeds). For each stream: feed byte-by-byte **and** split at every position into two chunks (fresh parser, `sync` carry-over between chunks); assert identical `Feed` sequences and final `state == ESC_NONE`/`utf8_to_follow == 0` where Java ends grounded.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cd rust/terminal-core && cargo test parser`
Expected: FAIL (module/types do not exist yet).

- [ ] **Step 3: Implement `EscapeParser` in `parser.rs`**

State transitions mirror `TerminalEmulator.processCodePoint`'s escape handling exactly for state purposes (classification only — no screening side effects, no JNI). `sync` overwrites both fields (used after Java delegation). Keep the conservative rule in the module doc: never report grounded while Java could be inside a sequence.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cd rust/terminal-core && cargo test && cargo fmt --check && cargo clippy --all-targets -- -D warnings`
Expected: PASS (existing `lib.rs` tests plus new parser tests).

- [ ] **Step 5: Commit**

```bash
git add rust/terminal-core/src/parser.rs rust/terminal-core/src/lib.rs
git commit -m "Rust: add pure escape-sequence parser core mirroring Java states"
```

### Task 2: JNI dispatch driven by the parser (resync after delegation)

**Files:**
- Modify: `rust/terminal-core/src/lib.rs` (`nativeAppend`, scanner; `track()` retired here)
- Modify: `terminal-emulator/src/main/java/com/termux/terminal/TerminalEmulator.java:688-695` (`append` dispatch only)

**Interfaces:**
- Consumes: `EscapeParser` (Task 1); existing `read_state` / `read_state_after_delegate` field mirroring in `lib.rs`; unchanged JNI signature `TerminalCore.nativeAppend(TerminalEmulator, byte[], int, boolean)`.
- Produces: `nativeAppend` accepts a chunk starting in **any** Java state (it syncs the parser from `mEscapeState`/`mUtf8ToFollow` via existing field IDs), processes ground runs through the existing `nativeRunCells` path, hands each completed sequence to the Task 3/4 appliers when present or delegates that sequence's byte range to Java via the existing `applySegments` negative-segment path, then re-syncs (`read_state_after_delegate`). Returns `false` only when it cannot take the chunk at all (Java's original byte loop remains the fallback). Java `append` always calls `nativeAppend` when `TerminalCore.enabled()` (the `ESC_NONE` precondition moves from Java into the Rust sync).

- [ ] **Step 1: Write the failing tests**

Rust unit test in `lib.rs`: a chunk entered mid-CSI (parser synced to `ESC_CSI`, first bytes are params) must not be treated as ground — assert the scanner/parser path marks the leading bytes as sequence, using the same stream delivered from `ESC_NONE` as the oracle. Add a JVM test in `CursorAndScreenTest.java`: feed a CSI sequence split across two `append()` calls at the split point, assert final cursor/screen state equals the unsplit delivery.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cd rust/terminal-core && cargo test` then `./gradlew :terminal-emulator:testDebugUnitTest --offline --tests "*CursorAndScreenTest*"`
Expected: FAIL (current `nativeAppend` refuses non-clean chunks; split delivery diverges or falls back inconsistently).

- [ ] **Step 3: Implement the dispatch change**

Rewrite `nativeAppend`'s scan loop around `EscapeParser::feed`; delete `track()` and its callers; keep `applySegments` semantics (positive = fast run, negative = Java bytes) bit-identical. In Java, change only the `append` precondition.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test` (in `rust/terminal-core`, after `cargo build` for the debug `.so`), then the phase-gate JVM command in Rust mode.
Expected: PASS; 146/146 JVM tests with Rust enabled.

- [ ] **Step 5: Commit**

```bash
git add rust/terminal-core/src/lib.rs terminal-emulator/src/main/java/com/termux/terminal/TerminalEmulator.java terminal-emulator/src/test/java/com/termux/terminal/CursorAndScreenTest.java
git commit -m "Rust: drive JNI dispatch from the parser, resync after delegation"
```

### Task 3: CSI cursor, erase and SGR operations applied in Rust

**Files:**
- Modify: `rust/terminal-core/src/parser.rs` (pure CSI parameter/op decoding)
- Modify: `rust/terminal-core/src/lib.rs` (JNI applier)

**Interfaces:**
- Consumes: completed CSI sequences from Task 2; existing mirrored fields in `Ids`/`RunState` (cursor, style, dimensions).
- Produces:
  - Pure: `pub enum CsiOp { CursorUp(i32), CursorDown(i32), CursorForward(i32), CursorBack(i32), CursorPosition(i32, i32), EraseInDisplay(i32), EraseInLine(i32), Sgr }` and `pub fn csi_op(final_byte: u8, private: u8, params: &[i32]) -> Option<CsiOp>` (`None` ⇒ delegate whole sequence to Java).
  - JNI: `fn apply_csi(env: &mut JNIEnv, emu: &JObject, ids: &Ids, st: &mut RunState, op: CsiOp) -> bool` — writes the same Java fields Java's `processCodePoint` would (`mCursorRow/Col`, style via the existing style path) and clears/erases via the same row/buffer fields; returns `false` for anything not reproduced exactly (caller delegates + resyncs).

- [ ] **Step 1: Write the failing tests**

Rust unit tests for `csi_op`: missing params default to 1 (cursor) / 0 (erase), `0` cursor params treated as 1, private-mode CSI (`?`) returns `None`, unknown final byte returns `None`, SGR param lists (`0`, `1;34`, `38;5;208`, empty) map to `Sgr`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cd rust/terminal-core && cargo test csi`
Expected: FAIL (`csi_op`/`CsiOp` undefined).

- [ ] **Step 3: Implement param decoding + `apply_csi`**

Cover exactly: CUU, CUD, CUF, CUB, CUP/HVP, CHA, VPA, ED, EL, SGR. Everything else (insert/delete lines/chars, scroll regions, mode setting) returns `None` and delegates whole-sequence — named delegations, counted at Task 5.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test && cargo clippy --all-targets -- -D warnings`, rebuild debug `.so`, then `./gradlew :terminal-emulator:testDebugUnitTest --offline`
Expected: PASS; 146/146 (notably `ControlSequenceIntroducerTest`, `CursorAndScreenTest`, `DecSetTest` unmodified).

- [ ] **Step 5: Commit**

```bash
git add rust/terminal-core/src/parser.rs rust/terminal-core/src/lib.rs
git commit -m "Rust: apply CSI cursor, erase and SGR operations natively"
```

### Task 4: OSC/DCS/APC string sequences consumed whole, applied via one Java entry per sequence

**Files:**
- Modify: `terminal-emulator/src/main/java/com/termux/terminal/TerminalEmulator.java` (extract payload entry points from the existing `receiveOsc`/`doDcs`/`receiveApc` handling; package-private, existing fields/state untouched)
- Modify: `rust/terminal-core/src/lib.rs` (method IDs in `Ids`/`init_ids`, one JNI call per completed string sequence)

**Interfaces:**
- Consumes: string sequences (with terminator) detected by Task 1's parser; payload bytes for the sequence only.
- Produces (Java, package-private — exact names fixed here so Rust and Java agree):
  - `void applyOscPayload(byte[] data, int offset, int length)`
  - `void applyDcsPayload(byte[] data, int offset, int length)`
  - `void applyApcPayload(byte[] data, int offset, int length)`
  Each replays its payload through the **existing** incremental handlers it extracts, so semantics are Java's by construction; the optimisation is Rust consuming/scanning the string (possibly across chunks) and one JNI entry per sequence instead of per-byte `processByte` callbacks through `applySegments`.
- Rust: `fn apply_string_sequence(...) -> bool` returning `false` (delegate + resync) when the JNI entry is unavailable.

- [ ] **Step 1: Write the failing tests**

JVM tests: `OperatingSystemControlTest` — OSC title split across chunks at every terminator position (BEL and ST forms) equals unsplit result; `DeviceControlStringTest` and `ApcTest` — payload delivered split mid-string equals unsplit. (Existing assertions stay; add split-delivery variants, do not edit expectations.)

- [ ] **Step 2: Run tests to verify they fail**

Run: `./gradlew :terminal-emulator:testDebugUnitTest --offline --tests "*OperatingSystemControlTest*" --tests "*DeviceControlStringTest*" --tests "*ApcTest*"` and `cd rust/terminal-core && cargo test string_sequence`
Expected: FAIL — Java split-delivery tests fail (payload entries do not exist) and the Rust `apply_string_sequence` test does not compile.

- [ ] **Step 3: Implement extraction + Rust dispatch**

Extract the three payload entries in Java by lifting the existing handler bodies verbatim (no behaviour change); wire method IDs in Rust `init_ids`; dispatch completed OSC/DCS/APC sequences from Task 2's loop.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test`, rebuild debug `.so`, JVM suite Rust mode.
Expected: PASS; 146/146.

- [ ] **Step 5: Commit**

```bash
git add terminal-emulator/src/main/java/com/termux/terminal/TerminalEmulator.java rust/terminal-core/src/lib.rs terminal-emulator/src/test/java/com/termux/terminal/OperatingSystemControlTest.java terminal-emulator/src/test/java/com/termux/terminal/DeviceControlStringTest.java terminal-emulator/src/test/java/com/termux/terminal/ApcTest.java
git commit -m "Rust: consume OSC/DCS/APC strings whole, one Java entry per sequence"
```

### Task 5: Phase 1 gate, ADR and handoff

**Files:**
- Modify: `rust/DECISIONS.md` (append ADR-012: parser in Rust, batch-string delegation, named remaining delegations)
- Modify: `rust/HANDOFF.md`, `rust/MAP.md` (measured numbers, exact bench invocation, delegation list)

- [ ] **Step 1: Run the phase gate**

Run the phase-gate protocol (Global Constraints): cargo fmt/clippy/test/build/release, JVM 146/146 in both modes, EmuBench plain + mixed interleaved medians (5–7 runs) in both modes.
Expected: mixed Rust ≥ Java (the phase's purpose); plain not slower. If either fails, the phase does not switch on (ADR-008): keep the delegation fallback as the shipped path, record numbers, stop and report.

- [ ] **Step 2: Record the outcome**

Write ADR-012 and update HANDOFF/MAP with medians, delegation classes still handled by Java (named, per spec), and the exact bench command used.

- [ ] **Step 3: Commit**

```bash
git add rust/DECISIONS.md rust/HANDOFF.md rust/MAP.md
git commit -m "Docs: ADR-012 phase 1 gate results and measured numbers"
```

- [ ] **Step 4: Checkpoint (ADR-009)**

Stop. Report phase 1 numbers/delegations to the user. Do not start Task 6 until the report is made.

---

## Phase 2 — Buffer + render preparation in Rust (Java fields authoritative)

### Task 6: Wide/unicode rows materialised in Rust batches

**Files:**
- Modify: `rust/terminal-core/src/lib.rs` (`write_cells`/`fetch_row` path; `Ids` gains the `TerminalRow.setChar` method ID)
- Test: `terminal-emulator/src/test/java/com/termux/terminal/TerminalRowTest.java`, `UnicodeInputTest.java` (existing assertions; add split/wide cases only if a gap is found in Step 1)

**Interfaces:**
- Consumes: `TerminalRow.setChar(int columnToSet, int codePoint, long style)` (`TerminalRow.java:155`) semantics exactly, by calling it through JNI.
- Produces: runs that today delegate whole rows to Java (`emitCodePoint`/`emitAsciiRunSlow` for wide rows) are still **one** `nativeAppend` entry; ASCII cells keep the direct `mText`/`mStyle` array writes, wide/surrogate/combining cells go through batched `setChar` calls inside the same entry. Java fields remain the only state. If the Task 9 bench shows wide-cell `setChar` calls dominate, a follow-up task may mirror `WcWidth` in Rust behind the same interface — not in this task.

- [ ] **Step 1: Write the failing tests**

Rust unit test: a run containing a wide codepoint followed by ASCII must take the wide path for that cell only andthe ASCII path for the rest (assert via the pure run-classification helper extracted in this task). JVM: `UnicodeInputTest` cases run in Rust mode (existing).

- [ ] **Step 2: Run tests to verify they fail**

Run: `cd rust/terminal-core && cargo test`
Expected: FAIL (classification treats the whole run as slow/delegated today).

- [ ] **Step 3: Implement batched wide-cell application**

Extend the run writer: per-cell classification (ASCII-fast vs `setChar` cell), cursor/style flushing via existing `RunState` helpers unchanged.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test && cargo clippy --all-targets -- -D warnings`, rebuild debug `.so`, JVM suite Rust mode.
Expected: PASS; 146/146.

- [ ] **Step 5: Commit**

```bash
git add rust/terminal-core/src/lib.rs
git commit -m "Rust: materialise wide/unicode rows in batches via setChar"
```

### Task 7: Scroll-region linefeeds in Rust; resize explicitly delegated

**Files:**
- Modify: `rust/terminal-core/src/lib.rs` (`scroll_safe`/`apply_scroll` extended to margins)
- Test: `terminal-emulator/src/test/java/com/termux/terminal/ScrollRegionTest.java`, `ResizeTest.java`, `HistoryTest.java` (existing)

**Interfaces:**
- Consumes: `TerminalBuffer.scrollDownOneLine(int topMargin, int bottomMargin, long style)` (`TerminalBuffer.java:449`) field effects.
- Produces: `apply_scroll` handles the margin case by reproducing that method's field writes (`mLines` ring contents, `mScreenFirstRow`, `mActiveTranscriptRows`, wrap flags) and blanking via Java's own `TerminalRow.clear` (existing ADR-011 pattern). `resize` stays delegated to Java — named in ADR-013 as a deliberate non-goal for this phase (rare, state-heavy).

- [ ] **Step 1: Write the failing tests**

Rust unit tests for the pure margin/scroll decision (`linefeed_action` extended): linefeed inside a scroll region, at region bottom (scroll), below region (no scroll), with horizontal margins present (delegate). JVM: existing `ScrollRegionTest` in Rust mode is the oracle; add one case — scroll-region scrolling while a fast run is in flight — if Step 1 audit shows no such case.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cd rust/terminal-core && cargo test scroll`
Expected: FAIL (margin case delegates today).

- [ ] **Step 3: Implement margin scroll in Rust**

Extend `scroll_precheck`/`apply_scroll`; keep every existing delegation (bitmap rows, unallocated blank rows) and re-sync after delegating.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test`, rebuild debug `.so`, JVM suite both modes.
Expected: PASS; 146/146 both modes (run the kill-switch mode here too — this task touches shared state).

- [ ] **Step 5: Commit**

```bash
git add rust/terminal-core/src/lib.rs terminal-emulator/src/test/java/com/termux/terminal/ScrollRegionTest.java
git commit -m "Rust: reproduce scroll-region linefeed inline, resize stays delegated"
```

### Task 8: Batch render preparation (`nativePrepareRows`), Java fields authoritative

**Files:**
- Modify: `terminal-emulator/src/main/java/com/termux/terminal/TerminalCore.java` (add native signature below)
- Modify: `terminal-emulator/src/main/java/com/termux/terminal/TerminalBuffer.java` (reusable prepared arrays + `prepareDisplayRows()`)
- Modify: `rust/terminal-core/src/lib.rs` (implement the native)
- Modify (consumption): the per-frame consumer confirmed in Step 1 (expected `terminal-view/.../TerminalRenderer.java`)

**Interfaces:**
- Consumes: authoritative `TerminalRow.mText`/`mStyle` fields and `getSpaceUsed()`; screen-row mapping via existing `externalToInternalRow`.
- Produces (fixed):
  - Java: `static native void nativePrepareRows(TerminalEmulator emulator, char[][] texts, long[][] styles, int[] used);` — fills caller arrays for screen rows `0..mScreenRows-1`: `used[r]` = that row's `getSpaceUsed()`, `texts[r][0..used[r])` = row text, `styles[r][0..mColumns)` = row styles.
  - Java: `public void prepareDisplayRows()` on `TerminalBuffer` — lazily allocates reusable `mPreparedRowTexts`/`mPreparedRowStyles` (reallocated only on resize), calls `nativePrepareRows` when `TerminalCore.enabled()`, else fills the same arrays with the existing Java row-copy loop. Prepared arrays are a snapshot; fields stay authoritative and tests keep reading fields.
  - No signature changes to `nativeAppend`/`nativeRunCells`.

- [ ] **Step 1: Audit + write the failing tests**

Confirm the actual per-frame consumer of row text/style in the `terminal-view` module and record it in the commit body. Add a JVM test (`ScreenBufferTest.java`): after feeding a recorded mixed stream, `prepareDisplayRows()` output equals direct field reads (`mText`/`mStyle`/`getSpaceUsed()`) row-for-row — in both modes via the kill switch.

- [ ] **Step 2: Run the test to verify it fails**

Run: `./gradlew :terminal-emulator:testDebugUnitTest --offline --tests "*ScreenBufferTest*"`
Expected: FAIL (`prepareDisplayRows` does not exist).

- [ ] **Step 3: Implement `nativePrepareRows` + `prepareDisplayRows` + consumer wiring**

Rust implementation iterates screen rows, resolves internal rows with the existing ring logic (`internal_row`), copies via existing field/array access helpers. Wire the confirmed consumer to call `prepareDisplayRows()` once per frame and read the prepared arrays; with the kill switch on, the Java fill path produces identical arrays.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test && cargo clippy --all-targets -- -D warnings`, rebuild debug `.so`, JVM suite both modes.
Expected: PASS; 146/146 both modes; new equality test passes in both modes.

- [ ] **Step 5: Commit**

```bash
git add rust/terminal-core/src/lib.rs terminal-emulator/src/main/java/com/termux/terminal/TerminalCore.java terminal-emulator/src/main/java/com/termux/terminal/TerminalBuffer.java terminal-emulator/src/test/java/com/termux/terminal/ScreenBufferTest.java terminal-view/src/main/java/com/termux/view/TerminalRenderer.java
git commit -m "Rust: batch render preparation into nativePrepareRows, Java fields authoritative"
```
(Adjust the last path to the consumer confirmed in Step 1.)

### Task 9: Phase 2 gate, ADR and handoff

**Files:**
- Modify: `rust/DECISIONS.md` (ADR-013), `rust/HANDOFF.md`, `rust/MAP.md`

- [ ] **Step 1: Run the phase gate**

Phase-gate protocol: cargo fmt/clippy/test/build/release; JVM 146/146 both modes; EmuBench plain + mixed both modes.
Expected: both workloads not slower than Java (mixed must not regress from phase 1). Failure ⇒ do not switch on; report (ADR-008).

- [ ] **Step 2: Record the outcome**

ADR-013: what moved (wide rows, scroll regions, render prep), what stayed delegated by name (resize, bitmap rows/unallocated rows if still delegated), bench medians.

- [ ] **Step 3: Commit**

```bash
git add rust/DECISIONS.md rust/HANDOFF.md rust/MAP.md
git commit -m "Docs: ADR-013 phase 2 gate results and measured numbers"
```

- [ ] **Step 4: Checkpoint (ADR-009)**

Stop. Report phase 2 to the user before Task 10.

---

## Phase 3 — Heavy-workload mode

### Task 10: Research spike — phantom-process-killer protection and memory measurability (no code)

**Files:**
- Modify: `rust/DECISIONS.md` (ADR-014: chosen mechanism(s), opt-in model, honest-degradation rule, exact app files Tasks 11–12 may touch)
- Create: `rust/research/workload/notes.md` (device, Android version, what was measured, links to Android documentation used)

**Interfaces:**
- Consumes: current Android documentation for phantom-process/background-process limits and foreground-service/wake-lock rules as they apply to a user-installed app; on-device probes against a shell pid from `TerminalSession.getPid()` (`TerminalSession.java:292`, `0` = not started, `-1` = finished).
- Produces: a decision — protection mechanism(s) per Android version, what the user opts into, what happens where protection is unavailable (degrade honestly, per spec), and whether `/proc/<pid>/status` (`VmRSS`/`VmSize`) is readable for the session's shell pid (and its process tree limits) on the target device. No numbers may be borrowed from other devices/projects.

- [ ] **Step 1: Probe on device**

With a running session: read `/proc/<pid>/status` for the shell pid and a spawned child; record which fields are present/readable; note pid-reuse hazards. Probe the candidate protection mechanisms from current Android docs and record exactly what each does and does not guarantee.

- [ ] **Step 2: Write ADR-014 from the probe results**

Decision + the exact files Tasks 11–12 will touch (expected candidates: `termux-shared/.../TermuxSession.java`, `app/.../TermuxService.java`, `app/.../terminal/TermuxSessionsListViewController.java` — narrow or replace based on findings, recorded in the ADR).

- [ ] **Step 3: Commit**

```bash
git add rust/DECISIONS.md rust/research/workload/notes.md
git commit -m "Docs: ADR-014 workload protection decision from on-device probe"
```

### Task 11: Per-session memory data layer

**Files:**
- Create: `app/src/main/java/com/termux/app/terminal/SessionMemory.java`
- Create: `app/src/test/java/com/termux/app/terminal/SessionMemoryTest.java`
- Modify (only if the ADR-014 file list says so): `termux-shared/src/main/java/com/termux/shared/termux/shell/command/runner/terminal/TermuxSession.java` (`getTerminalSession()` exists at :275 — consume it, do not change its contract)

**Interfaces:**
- Consumes: `TerminalSession.getPid()` semantics (`>0` running, `0` not started, `-1` finished).
- Produces (fixed):
  - `public static long parseRssKb(String procStatus)` — returns `VmRSS` in kB, or `-1` if absent/malformed.
  - `public static long memoryKbForPid(int pid, File procRoot)` — reads `procRoot/<pid>/status` (tree scope exactly as ADR-014 decides; `procRoot` injectable for tests); `-1` for pid `<= 0`, unreadable, or vanished entry. Never throws.
  - `public static long memoryKbForSession(TermuxSession session)` — delegates to `memoryKbForPid(session.getTerminalSession().getPid(), new File("/proc"))`.

- [ ] **Step 1: Write the failing tests**

`SessionMemoryTest`: sample `/proc/<pid>/status` texts (real shapes from Task 10's probe, anonymised) in a temp `procRoot`: `VmRSS` present → value; fields missing/reordered → `-1` or correct field; empty/missing file → `-1`; pid `0`/`-1` → `-1`; `parseRssKb(null)` → `-1`.

- [ ] **Step 2: Run the test to verify it fails**

Run: `./gradlew :app:testDebugUnitTest --offline --tests "*SessionMemoryTest*"`
Expected: FAIL (class does not exist).

- [ ] **Step 3: Implement `SessionMemory`**

Pure parser + thin IO wrapper per the interfaces above; IO errors map to `-1`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `./gradlew :app:testDebugUnitTest --offline --tests "*SessionMemoryTest*"`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add app/src/main/java/com/termux/app/terminal/SessionMemory.java app/src/test/java/com/termux/app/terminal/SessionMemoryTest.java
git commit -m "Added: per-session memory reader with unknown-on-failure semantics"
```

### Task 12: Memory view in the sessions list + opt-in protection wiring

**Files:**
- Modify: `app/src/main/java/com/termux/app/terminal/TermuxSessionsListViewController.java` (per-session row shows memory from Task 11; `-1` renders as unknown, never `0`)
- Modify: files named in ADR-014 from Task 10 (`TermuxService.java` and/or `TermuxSession.java` for the opt-in flag + protection lifecycle)

**Interfaces:**
- Consumes: `SessionMemory.memoryKbForSession(...)` (Task 11); ADR-014's mechanism and opt-in model.
- Produces: protection is **opt-in per session**, applied/released with that session's lifecycle, and visibly degraded where the platform offers none (UI/notes say so plainly). The sessions list shows live per-session memory; refreshing must not do IO on the UI thread beyond what the existing list already does (follow the list's existing threading pattern — if none exists, read on the same background executor the service already uses, named in the commit body).

- [ ] **Step 1: Write the failing tests**

JVM-testable parts only: opt-in flag default off, toggling on/off idempotent, finishing a protected session releases protection (assert via the lifecycle hooks ADR-014 names). UI rendering and real protection behaviour are proven on device in Step 4, not faked in JVM tests.

- [ ] **Step 2: Run tests to verify they fail**

Run: `./gradlew :app:testDebugUnitTest --offline` (targeted tests from Step 1)
Expected: FAIL (flag/lifecycle do not exist).

- [ ] **Step 3: Implement wiring**

Memory display in the sessions list; opt-in flag + protection apply/release at the ADR-014 points; unknown/unprotected states explicit in UI text.

- [ ] **Step 4: Run tests + on-device proof**

Run: app JVM tests, then the phase-gate JVM command (emulation untouched, but §4 still applies). On device (record device + Android version): start a protected long-lived session (e.g. a server/agent loop), apply the conditions that kill an unprotected session, confirm survival; confirm the displayed memory matches a direct `/proc` reading within the same minute. Record both in `rust/research/workload/notes.md` (append) and the phase report.

- [ ] **Step 5: Commit**

```bash
git add app/src/main/java/com/termux/app/terminal/TermuxSessionsListViewController.java app/src/test/java/com/termux/app/terminal/SessionMemoryTest.java rust/research/workload/notes.md
git commit -m "Added: per-session memory view and opt-in workload protection"
```
(Add the ADR-014-named protection files actually touched.)

### Task 13: Phase 3 gate, ADR and handoff

**Files:**
- Modify: `rust/DECISIONS.md` (ADR-015 or an amendment note under ADR-014), `rust/HANDOFF.md`, `rust/MAP.md`

- [ ] **Step 1: Run the phase gate**

Cargo gates (unchanged code must stay green), JVM 146/146 both modes, EmuBench plain + mixed both modes, app tests.
Expected: emulation numbers not slower than the phase 2 gate; workload claims only as measured in Task 12 Step 4 (device/Android version named).

- [ ] **Step 2: Record the outcome**

ADR-015: shipped behaviour, per-version protection honesty table, measured survival/memory evidence, remaining known limits.

- [ ] **Step 3: Commit**

```bash
git add rust/DECISIONS.md rust/HANDOFF.md rust/MAP.md
git commit -m "Docs: ADR-015 phase 3 gate results and workload evidence"
```

- [ ] **Step 4: Checkpoint (ADR-009)**

Stop. Report phase 3 to the user. Whole-branch review before any merge decision.

---

## Self-review notes (for the executor)

- Spec coverage: §5 phase 1 → Tasks 1–5; phase 2 → Tasks 6–9; phase 3 → Tasks 10–13; §4 constraints → Global Constraints + gate tasks; §2 non-goals → Global Constraints + ADR-013's named resize delegation.
- Open choices deliberately left to evidence, with the decision recorded at the gate: Task 6's possible `WcWidth` mirroring (only if bench demands), Task 8's consumer file (confirmed Step 1), Task 10's mechanism (probe-decided, ADR-gated before code).
