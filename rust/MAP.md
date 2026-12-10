# Map - terminal core to Rust

Goal: the terminal emulation core of termux-zen runs in Rust behind JNI, byte-for-byte identical and
not slower, with the Android app unchanged around it. Decisions: [DECISIONS.md](DECISIONS.md).
Terms: [GLOSSARY.md](GLOSSARY.md).

## Units

| Unit | State | Crate | Notes |
|---|---|---|---|
| `terminal-emulator/src/main/java/com/termux/terminal/` | claimed by this session (2026-12-07), Phase 1 merged by user exception (ADR-019), Phase 2 done on `phase2-buffer`, gate FAILED (ADR-020) | `rust/terminal-core` | Segment plan + direct cell writes + inline CR/LF, pending wrap and full-screen scroll (ADR-011), plus the escape parser in Rust with native CSI cursor/erase/SGR and one-entry OSC/DCS/APC string batching (ADR-012), optimized by one fused scan walk with batched zero-copy delegation and direct positive runs (ADR-013), a parser ASCII fast path and inline breaks-only segments (ADR-014), then a chunk-scoped mirror with batched row sync-out and grounded trust (ADR-016, bail fix ADR-017). Phase 2 (ADR-020) added wide-row ASCII `setChar` batching (Task 6, incl. the descriptor fix in its fix round), inline scroll-region rotation (Task 7), and `nativePrepareRows` render preparation with renderer wiring and a buffer-to-emulator back-reference (Task 8). 162/162 JVM tests green in both modes; 59 cargo tests. Phase 1 gate FAILED under ADR-008 but accepted by explicit user exception (ADR-019, superseding ADR-008 for this measured case only): EmuBench medians Rust vs Java plain 1.22x/1.28x, mixed@3000 0.960x controller-final (see HANDOFF.md). Phase 2 gate FAILED fresh under ADR-008 (ADR-019 exception not carried over; ADR-020 gate session mixed@3000 0.932x, controller rerun ADR-021 0.73x with fast Java session — mixed@3000 below Java in every recorded session): mixed@300 1.027x, plain@300 1.171x, mixed@3000 0.932x, plain@3000 1.251x gate-session medians (see HANDOFF.md/ADR-020/021). See HANDOFF.md |

Session claims a unit in this table before starting; a claimed unit belongs to its session.

## Open questions

- None. The grilling frontier is empty (ADR-001 to ADR-021). The Phase 1 gate checkpoint is closed by the ADR-019 user exception. The Phase 2 gate checkpoint is open (ADR-020/021): gate FAILED fresh under ADR-008 (mixed@3000 0.932x gate session, 0.73x controller rerun), checkpoint report made, stop before Task 10, no Phase 3 started.

## Out of scope

- Android UI, Activities, Services, Compose screens, terminal View rendering and key handling.
- The pty JNI code `terminal-emulator/src/main/jni/termux.c` (kept as is).
- ABIs other than arm64-v8a (ADR-006).
