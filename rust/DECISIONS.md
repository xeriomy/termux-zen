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

