# Map - terminal core to Rust

Goal: the terminal emulation core of termux-zen runs in Rust behind JNI, byte-for-byte identical and
not slower, with the Android app unchanged around it. Decisions: [DECISIONS.md](DECISIONS.md).
Terms: [GLOSSARY.md](GLOSSARY.md).

## Units

| Unit | State | Crate | Notes |
|---|---|---|---|
| `terminal-emulator/src/main/java/com/termux/terminal/` | claimed by this session (2026-12-07), Phase 1 merged by user exception (ADR-019) | `rust/terminal-core` | Segment plan + direct cell writes + inline CR/LF, pending wrap and full-screen scroll (ADR-011), plus the escape parser in Rust with native CSI cursor/erase/SGR and one-entry OSC/DCS/APC string batching (ADR-012), optimized by one fused scan walk with batched zero-copy delegation and direct positive runs (ADR-013), a parser ASCII fast path and inline breaks-only segments (ADR-014), then a chunk-scoped mirror with batched row sync-out and grounded trust (ADR-016, bail fix ADR-017). 158/158 JVM tests green in both modes; 56 cargo tests. Phase 1 gate FAILED under ADR-008 but accepted by explicit user exception (ADR-019, superseding ADR-008 for this measured case only): EmuBench medians Rust vs Java plain 1.22x/1.28x, mixed@3000 0.960x controller-final (see HANDOFF.md). See HANDOFF.md |

Session claims a unit in this table before starting; a claimed unit belongs to its session.

## Open questions

- None. The grilling frontier is empty (ADR-001 to ADR-019). The Phase 1 gate checkpoint is closed by the ADR-019 user exception.

## Out of scope

- Android UI, Activities, Services, Compose screens, terminal View rendering and key handling.
- The pty JNI code `terminal-emulator/src/main/jni/termux.c` (kept as is).
- ABIs other than arm64-v8a (ADR-006).
