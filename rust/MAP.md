# Map - terminal core to Rust

Goal: the terminal emulation core of termux-zen runs in Rust behind JNI, byte-for-byte identical and
not slower, with the Android app unchanged around it. Decisions: [DECISIONS.md](DECISIONS.md).
Terms: [GLOSSARY.md](GLOSSARY.md).

## Units

| Unit | State | Crate | Notes |
|---|---|---|---|
| `terminal-emulator/src/main/java/com/termux/terminal/` | claimed by this session (2026-12-07), Phase 1 optimized, gate still FAILED | `rust/terminal-core` | Segment plan + direct cell writes + inline CR/LF, pending wrap and full-screen scroll (ADR-011), plus the escape parser in Rust with native CSI cursor/erase/SGR and one-entry OSC/DCS/APC string batching (ADR-012), optimized by one fused scan walk with batched zero-copy delegation and direct positive runs (ADR-013), then a parser ASCII fast path and inline breaks-only segments (ADR-014), then a chunk-scoped mirror with batched row sync-out and grounded trust (ADR-016, bail fix ADR-017). 158/158 JVM tests green in both modes; 56 cargo tests. Phase 1 gate still FAILED (ADR-008, ADR-018): EmuBench medians Rust vs Java plain 1.07-1.28x, mixed@3000 0.96-0.97x in three final-code sessions (mixed@300 session-dependent 0.73-1.34x; see HANDOFF.md); disposition is the ADR-009 checkpoint decision, recommendation revert to ADR-011 line. See HANDOFF.md |

Session claims a unit in this table before starting; a claimed unit belongs to its session.

## Open questions

- None. The grilling frontier is empty (ADR-001 to ADR-018). Open: the ADR-009 checkpoint decision on the still-failed Phase 1 gate (ADR-018).

## Out of scope

- Android UI, Activities, Services, Compose screens, terminal View rendering and key handling.
- The pty JNI code `terminal-emulator/src/main/jni/termux.c` (kept as is).
- ABIs other than arm64-v8a (ADR-006).
