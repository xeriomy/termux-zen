# Deep Rust inside the current app — design

Status: approved short design (2026-12-07); implementation not started by this document.
Scope owner: the `terminal-emulator` Rust port (`rust/terminal-core`), continuing the
work recorded in `rust/MAP.md`, `rust/HANDOFF.md` and `rust/DECISIONS.md` (ADR-001 to
ADR-011). This document does not implement anything; it records *why* the next work goes
deeper into Rust inside the existing Android app, which options were considered, and the
phases and gates each phase must pass.

## 1. Intent / why

termux-zen is a Java/Kotlin Android app (a Termux fork). The work so far (ADR-010,
ADR-011) already moved the ground-state fast path to Rust behind JNI: printable runs,
direct cell writes, and CR/LF/VT/FF with pending-wrap handling and whole-screen scroll
run natively, while Java keeps the buffer objects and the escape-sequence state machine.
Measured on device (EmuBench, release build, see `rust/HANDOFF.md`): plain scrolling
text is ahead of Java (1.17x medians), but escape-heavy mixed output is only at parity
(~1.0x vs Java).

That parity ceiling has a named cause: escape-sequence bytes still run Java's state
machine per byte. The remaining Java work per chunk is therefore exactly the work an
escape-heavy workload (full-screen TUIs, `vim`/`tmux`-style redraws, agent CLIs that
emit frequent cursor/attribute sequences) pays most. Going deeper in Rust is the direct
way to lift that ceiling without touching the Android app around the core.

A second, separate motivation arrived with the same discussion: users run long-lived
work inside Termux sessions — servers, agents, watchers — and lose them when Android
reclaims processes. A faster terminal that still loses the workload is only half the
point; the deep-Rust direction therefore also carries a heavy-workload mode (phase 3)
so long-lived sessions survive and their cost is visible per session.

Recent industry reporting made the question concrete: Discord's "Phoenix" rewrite moves
its clients to Rust ([InfoQ], §7). The lesson relevant here is not "rewrite the app in a
Rust GUI framework" — Discord itself keeps native UI on mobile (§3, option 2) — it is
that the shared, hot, portable logic is where Rust pays. termux-zen's equivalent of that
logic is the terminal emulation core, and that is where this design goes deeper.

## 2. Goals, non-goals, anti-goals

### Goals

- Move the full escape-sequence parser into Rust, so escape-heavy output is processed
  natively instead of per byte in Java (phase 1).
- Move buffer and render-preparation work into Rust while Java fields remain
  authoritative for the proof, so the JVM suite keeps reading the same state it reads
  today (phase 2).
- Add a heavy-workload mode for long-lived sessions/servers/agents: protection against
  Android's phantom-process killer and a per-session memory view (phase 3).
- Keep every phase shippable on its own: byte-for-byte output, a working kill switch,
  the full JVM suite, and a bench gate that must show "not slower" (§4).

### Non-goals

- No Android UI work: Activities, Services, Compose screens, the terminal `View`, key
  handling and the pty JNI (`terminal-emulator/src/main/jni/termux.c`) stay as they are
  (ADR-001, ADR-002, and `rust/MAP.md` out-of-scope list).
- No Rust GUI framework anywhere in the app (see option 2, rejected).
- No other ABIs: Rust is built and proven for `arm64-v8a` only (ADR-006).
- No test rewrite to fit the port: the 20 JVM suites and their recorded expectations
  are the proof, not an obstacle to be edited away (ADR-003, ADR-007).
- No versioned-release or distribution changes; this design is about the emulation
  core and session longevity, not how APKs are published.

### Anti-goals

- Not a rewrite for its own sake: a phase that cannot pass the bench gate (ADR-008)
  does not switch on, however elegant the Rust is.
- Not "close enough" rendering: a byte-for-byte mismatch is a bug in the port, never
  in the recording (ADR-003).
- Not removing the Java implementation or the kill switch: the JNI boundary is
  permanent (ADR-004) and `-Dtermux.terminal.core=java` must keep restoring the pure
  Java loop after every phase.
- Not per-byte JNI callbacks: ADR-010 measured those 5x slower than Java; coarse,
  per-chunk crossings remain the rule.

## 3. Approaches considered

### Option 1 — Deeper Rust inside the current app [CHOSEN]

Keep the Java/Kotlin Android app and its public APIs, and progressively move the
portable emulation core into `rust/terminal-core` behind JNI: first the escape-sequence
parser, then buffer/render preparation, then a heavy-workload layer folded in as
phase 3 (option 3).

Why it wins here:

- It attacks the measured ceiling directly (escape handling is the remaining Java hot
  path on mixed output) without betting the app on an immature mobile GUI stack.
- It preserves the proof system: same JVM suites, same recorded cases, same
  package-private state the tests read (with Java fields authoritative in phase 2).
- It preserves the escape hatch: every phase keeps the kill switch and the ADR-008
  bench gate, so a slower or divergent phase simply does not ship.
- It matches ADR-001/002/004, which already settled "Rust core, Java app, permanent
  JNI boundary" — this design deepens that decision instead of relitigating it.

### Option 2 — Full Rust + GPUI rewrite, like Discord Phoenix [REJECTED]

Rewrite the whole app in Rust using GPUI (the GPU-accelerated Rust UI framework from
the Zed team), as Discord is doing for its Phoenix desktop client.

Rejected on the evidence (§7):

- **GPUI's official support is desktop.** GPUI's own site lists "Runs on" as macOS,
  Windows, Linux and Web, plus "iOS (experimental)" — Android is not listed at all
  ([gpui.rs]).
- **Discord mobile does not use GPUI UI.** Discord's CTO states Phoenix means
  "Electron goes away, and so does React Native, mobile keeps native UI but shares
  app code with desktop via Rust", and InfoQ summarises the mobile rewrite as native
  iOS/Android views reusing a common Rust core ([InfoQ]). Even Discord — with far
  more resources than this project — keeps native UI on mobile and puts Rust in the
  shared logic layer. That is option 1's shape, not GPUI-on-Android.
- **GPUI on Android is community/experimental.** The `gpui-mobile` platform layer is a
  community project (created by itsbalamurali, "developed with the community" per the
  GPUI Kit mobile guide), is labelled experimental, and its own README states mobile
  IME composition, accessibility and lifecycle hooks are not complete ([GPUI Kit
  mobile], [gpui_mobile README]). The GPUI Kit guide likewise says its "primary
  target remains the desktop", the mobile integration "is experimental", and Android
  compatibility outside one validated chat scenario is not established.

A full rewrite would therefore mean replacing a working Java Android app — Activities,
Services, plugins, the terminal `View`, accessibility, IME behaviour — with an
experimental community platform layer, in exchange for performance that option 1
already obtains on the hot path. Rejected.

### Option 3 — Heavy-workload layer only [FOLDED INTO OPTION 1 AS PHASE 3]

Add only the long-lived-workload protection and visibility (surviving Android's
phantom-process killer, per-session memory view), leaving the emulation core's speed
ceiling where ADR-011 left it.

Folded, not chosen standalone: the workload protection is wanted, but on its own it
does nothing for escape-heavy rendering, which is the measured gap. It becomes
phase 3 of option 1 (§5), after the parser and buffer phases that make the core worth
keeping alive in the first place.

## 4. Constraints (every phase, no exceptions)

These already bind the port; the deep-Rust phases inherit all of them. A phase is not
done until each applicable constraint is demonstrated, not merely intended.

| Constraint | Source | What it means per phase |
| --- | --- | --- |
| Byte-for-byte equivalence | ADR-003 | Output and observable state reproduce the Java original exactly; recorded cases and the JVM suite's calls diff N/N with no loosened comparison. A mismatch is a port bug. |
| Kill switch | ADR-004, ADR-010/011 | `-Dtermux.terminal.core=java` must still select the pure Java emulator after every phase (Gradle: `JAVA_TOOL_OPTIONS=-Dtermux.terminal.core=java ./gradlew :terminal-emulator:testDebugUnitTest --offline`). |
| Bench gate per phase | ADR-008 | `bench`/`EmuBench` must show the Rust path is not slower than Java *as callers call it*, on the workloads the phase touches (plain and escape-heavy mixed at minimum). Slower ⇒ phase does not switch on; report instead. |
| 146 JVM tests per phase | ADR-003, ADR-007; `run_tests.yml` terminal-emulator gate (min 146) | All 146 terminal-emulator JVM tests pass in Rust mode *and* with the kill switch, every phase, before the next phase starts. Debug `.so` must be rebuilt after any Rust change — Gradle does not rebuild it and tests will happily run a stale library (`rust/HANDOFF.md`). |
| arm64-v8a only | ADR-006 | Rust is built and proven for `arm64-v8a` only; other ABIs keep the Java implementation. |
| Checkpoint after each unit | ADR-009 | Stop and report after each phase's gate passes, before starting the next phase or any cut-over. |
| Coarse JNI boundary | ADR-010/011 (superseding ADR-005) | One (or few) JNI entries per `process(byte[])` chunk, never per byte; anything Rust cannot reproduce exactly delegates to Java and re-reads mirrored state. |

## 5. Phases

### Phase 1 — Full escape-sequence parser in Rust

Move the byte-level escape-sequence state machine (currently Java, fed per byte for
anything that is not a ground-state run) into Rust, inside `rust/terminal-core`.

- Rust parses the full stream — ground state and every escape/CSI/OSC-style sequence
  the Java parser handles — and applies the resulting operations, instead of handing
  non-ground bytes back to Java per byte.
- The ADR-011 delegation cases (scroll regions, horizontal margins, bitmap rows,
  unallocated blank rows, wide rows) remain the correctness model: anything not yet
  reproduced exactly delegates to Java, then mirrored state is re-read. Delegation is
  a correctness tool, not a failure — but each delegated class must be named, and the
  bench must show the phase still wins on escape-heavy output with delegations counted.
- Proof obligation beyond §4: escape-heavy workloads are the point of this phase, so
  the bench gate must include them explicitly (not only plain text), and the recorded
  cases must cover sequence boundaries split across chunks.
- Exit gate: §4 constraints green, including 146/146 in both modes and a non-slower
  mixed-workload bench. Report to the user (ADR-009) before phase 2.

### Phase 2 — Buffer + render preparation in Rust, Java fields authoritative for the proof

Move buffer manipulation and render preparation (row/cell materialisation and the
data the terminal `View` consumes per frame) into Rust, while the Java fields
(`TerminalRow`/`TerminalBuffer` state) remain authoritative for the proof.

- The reason is ADR-010's: the JVM suites read package-private row state directly
  (`TerminalRow.mText` and friends), so those objects stay Java and Rust writes the
  same fields — exactly the ADR-011 pattern, extended from linefeed/scroll to the
  rest of buffer and render-prep work. Rust prepares and writes; Java fields are the
  ground truth the tests (and, initially, the `View`) read.
- Render preparation in Rust means the per-frame work of turning screen state into
  display-ready cells happens natively in batches (coarse JNI boundary, §4), instead
  of Java-side preparation per chunk — measured, per phase, by the bench gate.
- Flipping authority away from the Java fields is explicitly out of this phase: it
  would require rewriting the proof itself, which ADR-003 forbids doing casually. If
  it is ever wanted, it needs its own ADR superseding ADR-010/011 and a proof plan
  that replaces field-reading tests with equivalent recorded cases first.
- Exit gate: §4 constraints green; report (ADR-009) before phase 3.

### Phase 3 — Heavy-workload mode: long-lived sessions, servers and agents

Add the workload layer from option 3: make sessions that run servers, agents and
other long-lived processes first-class, so they survive Android process management
and their cost is visible.

- **Long-lived sessions/servers/agents:** sessions designed to run for hours/days
  (build servers, agent loops, watchers) rather than only interactive shells — the
  mode must not depend on the terminal screen being visible or the app being in the
  foreground to keep the work alive.
- **Phantom-process-killer protection:** Android kills processes it classes as
  phantom/background; this phase designs and applies the protection available to a
  user-installed app (the exact mechanisms — e.g. how the session process is held,
  what the user must opt into, and what Android version differences apply — must be
  verified against current Android documentation during implementation, not assumed
  here). Protection is opt-in per session, never silent magic, and must degrade
  honestly where the platform offers no protection.
- **Per-session memory view:** show memory (and, as implementation reveals what is
  measurable, related resource use) per session, so a user can see which session/
  server/agent is consuming what — and tell a protected-but-cheap session from a
  protected-and-hungry one.
- Proof obligation: §4 still applies to anything the mode changes in the emulation
  path (byte-for-byte output and kill switch included). Workload claims (survival,
  memory figures) must be measured on device and reported as measured, with the
  device/Android version named — no borrowed numbers.
- Exit gate: §4 constraints green where applicable, on-device survival/memory proof
  recorded, report (ADR-009).

## 6. What success looks like

- Escape-heavy output (the ADR-011 parity case) is faster than Java, not merely equal,
  with 146/146 JVM tests green in both modes and the kill switch intact.
- Buffer/render preparation runs natively in batches while the Java fields the tests
  read remain the authoritative, byte-identical state.
- A long-lived session running a server/agent survives the conditions that kill
  unprotected sessions, and the user can see its memory cost per session.
- At every step, "slower" or "divergent" still means "does not ship" (ADR-008/003).

## 7. Sources

External claims were verified by web search on 2026-12-09; numbers below are as
reported by those sources, attributed, and are **not** targets for this project.

- GPUI official site — platform support: [gpui.rs](https://gpui.rs/) lists "Runs on"
  macOS, Windows, Linux, Web and "iOS (experimental)"; Android is not listed.
- Discord Phoenix architecture: [InfoQ, "Discord Rewrites Desktop and Mobile Clients
  in Rust Using Zed's GPU-Accelerated Rendering Framework" (2026-11-19)](https://www.infoq.com/news/2026/11/discord-rust-rewrite-gpui-zed/)
  — desktop drops Chromium/Node.js for GPUI; the mobile rewrite uses "native iOS and
  Android views and reusing a common Rust core"; quotes Discord CTO Stanislav
  Vishnevskiy: "mobile keeps native UI but shares app code with desktop via Rust".
  InfoQ also reported early internal desktop builds at around 290 MB RAM with two
  accounts logged in (Vishnevskiy via X) — an early, uncontrolled report, not a
  controlled benchmark and not used as evidence for any decision here.
- GPUI mobile maturity (community/experimental): [GPUI Kit mobile guide](https://gpui-kit.com/versions/main/docs/mobile/)
  — "GPUI Kit's primary target remains the desktop"; mobile "builds on gpui-mobile,
  created by itsbalamurali and developed with the community"; "The current integration
  is experimental"; Android compatibility outside the validated chat scenario "is not
  established". And the [gpui_mobile README](https://github.com/mesa-hills-research/gpui/blob/main/crates/gpui_mobile/README.md):
  "This platform is experimental. Mobile IME composition, accessibility, and the
  mobile lifecycle hooks are not complete."

Internal sources: `rust/DECISIONS.md` (ADR-001 to ADR-011), `rust/HANDOFF.md` (current
state and EmuBench numbers quoted in §1), `rust/MAP.md` (unit state and out-of-scope
list), `docs/CI_WORKFLOWS.md` (146-test gate).
