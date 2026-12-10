//! Rust fast path for the Termux terminal emulator.
//!
//! Java owns the screen buffer, the escape-sequence state machine and the pty. This crate only
//! takes the common case: a chunk of output in the ground state is scanned in Rust and split into
//! "printable ASCII run" and "everything else" segments, handed back to Java in one call
//! (`applySegments`). Runs are emitted directly, and every other byte (control, escape, non-ASCII,
//! invalid UTF-8) goes through Java's existing `processByte`, so the original state machine stays
//! the single source of truth and the byte order is exactly the original loop's.
//!
//! The scanner (`scan_chunk`, one fused walk) is driven by `parser::EscapeParser`, synced per chunk from
//! Java's `mEscapeState`/`mUtf8ToFollow` (plus the DCS pending-ESC boolean): a chunk may start
//! in any Java state. It only decides when it is safe to fast-path; it must never report
//! "ground state" while Java could still be inside a sequence. When in doubt it delegates.
//! No parser state is persisted between `nativeAppend` calls: every chunk re-syncs from Java.
//!
//! A fast run may also carry CR / LF / VT / FF: in the ground state those are cursor motion and
//! scrolling only, which `nativeRunCells` reproduces inline (see ADR-011) and otherwise hands to
//! Java's `processCodePoint`. Every other byte still goes through Java's `processByte`, except
//! completed in-chunk CSI cursor/erase/SGR sequences, which `apply_csi` reproduces in Rust
//! exactly (writing the same Java fields `doCsi` would) when Java is grounded at their start,
//! and completed in-chunk OSC/DCS/APC string sequences, which are applied through one Java
//! payload entry per sequence when unguarded and Java is grounded at their ESC. Guarded
//! (OSC `1337;`, sixel DCS) and started-before/spanning strings keep the delegation above.

mod parser;

use jni::objects::{
    JByteArray, JCharArray, JClass, JFieldID, JIntArray, JLongArray, JMethodID, JObject,
    JObjectArray, JValue,
};
use jni::signature::{Primitive, ReturnType};
use jni::sys::{jboolean, jchar, jint, jlong};
use jni::JNIEnv;

/// A guarded string sequence whose bytes must all delegate to Java until its true
/// terminator, whatever `EscapeParser` (the ordinary path) says.
///
/// Java fast paths collect bytes the ordinary path would abort on: OSC `1337;`
/// (`mIsFastPathOsc`) collects CAN/SUB as payload, and sixel DCS (`mIsFastPathDcs`,
/// entered at the `q` of `DCS q` / `DCS P1;P2;P3;q`) collects CAN/SUB, BEL and
/// controls as payload. Resuming fast runs on the parser's completion/abort inside
/// such a sequence would print payload bytes to the screen, so the scanner delegates
/// to BEL or ST (OSC) / ST (DCS) instead. Delegating past a terminator Java actually
/// read differently is always safe (the bytes still go through `processByte`); only
/// ending delegation early is not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Guard {
    None,
    Osc { esc_pending: bool },
    Dcs { esc_pending: bool },
}

/// Advances a guard by one delegated byte; `None` means delegation of this sequence
/// ended at (and including) this byte, so parser-driven classification resumes.
fn guard_after_byte(guard: Guard, b: u8) -> Guard {
    match guard {
        Guard::Osc { esc_pending: false } => match b {
            0x07 => Guard::None, // BEL terminates OSC.
            0x1B => Guard::Osc { esc_pending: true },
            _ => Guard::Osc { esc_pending: false },
        },
        Guard::Osc { esc_pending: true } => match b {
            b'\\' => Guard::None, // ST.
            // A second ESC restarts the escape in Java (`startEscapeSequence` from
            // ESC_OSC__ESC); the parser mirrors that, so parser classification resumes.
            0x1B => Guard::None,
            // CAN/SUB abort from ESC_OSC__ESC in Java (ordinary fallthrough).
            0x18 | 0x1A => Guard::None,
            // BEL and C0 controls execute but retain ESC_OSC__ESC in Java.
            0x00 | 0x07 | 0x08 | 0x09 | 0x0A | 0x0B | 0x0C | 0x0D | 0x0E | 0x0F => {
                Guard::Osc { esc_pending: true }
            }
            _ => Guard::Osc { esc_pending: false },
        },
        Guard::Dcs { esc_pending: false } => match b {
            0x1B => Guard::Dcs { esc_pending: true },
            _ => Guard::Dcs { esc_pending: false },
        },
        Guard::Dcs { esc_pending: true } => match b {
            b'\\' => Guard::None, // ST.
            0x1B => Guard::Dcs { esc_pending: true },
            _ => Guard::Dcs { esc_pending: false },
        },
        Guard::None => Guard::None,
    }
}

/// Incremental mirror of Java's sixel detection (`doDcs` + `getSixelDcsSetupArgs`):
/// fed DCS payload bytes, it decides whether the payload up to a `q` is a sixel
/// setup (`q`, or digits/`;` ending in `q`, at most three parameters). Returns
/// `true` exactly on the deciding `q`.
struct SixelTracker {
    possible: bool,
    arg: usize,
    inc_arg: bool,
    args: [i32; 3],
    arg2_semi: bool,
}

impl SixelTracker {
    fn new() -> Self {
        Self {
            possible: true,
            arg: 0,
            inc_arg: false,
            args: [0; 3],
            arg2_semi: false,
        }
    }

    fn feed(&mut self, b: u8) -> bool {
        if !self.possible {
            return false;
        }
        if self.arg2_semi {
            // Java peeks the char after a `;` in the third parameter: only `q` is sixel.
            self.arg2_semi = false;
            self.possible = false;
            return b == b'q';
        }
        match b {
            b'0'..=b'9' => {
                if self.inc_arg {
                    self.arg += 1;
                    self.inc_arg = false;
                }
                let v = self.args[self.arg]
                    .wrapping_mul(10)
                    .wrapping_add((b - b'0') as i32);
                self.args[self.arg] = v;
                if v < 0 {
                    self.possible = false; // Java: parameter overflow abandons the check.
                }
                false
            }
            b';' => {
                if self.arg == 2 {
                    self.arg2_semi = true;
                } else {
                    self.inc_arg = true;
                }
                false
            }
            b'q' => {
                self.possible = false;
                true
            }
            _ => {
                self.possible = false;
                false
            }
        }
    }
}

/// What Java's `processByte` dispatched to `processCodePoint` for one byte, as
/// far as the guard trackers need it. `None` covers every byte Java collects
/// nothing for: UTF-8 lead/continuation bytes, a completed C1 control (ignored
/// in `processByte`), and a character whose prefix was synced in mid-character
/// (its decode is unknown here, so it must never cancel detection).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dispatch {
    None,
    Ascii(u8),
    /// A completed non-C1 character, or U+FFFD for invalid bytes: dispatched as a
    /// generic code point `>= 0x80`, which Java collects as one (non-ASCII) char.
    Generic,
}

/// Byte-level mirror of Java's `processByte` UTF-8 assembly, tracking what (if
/// anything) is dispatched per byte. Independent of `EscapeParser` (which is
/// stepped in parallel); this mirror only exists so guard detection below is fed
/// exactly the codepoints Java dispatches — never raw bytes it does not collect.
struct Utf8Mirror {
    to_follow: u8,
    value: u32,
    index: u8,
    /// The pending character's prefix arrived via sync: its decode is unknown.
    unknown: bool,
}

impl Utf8Mirror {
    fn new(to_follow: u8) -> Self {
        Self {
            to_follow,
            value: 0,
            index: 0,
            unknown: to_follow > 0,
        }
    }

    fn step(&mut self, b: u8) -> Dispatch {
        if self.to_follow > 0 {
            if b & 0xC0 == 0x80 {
                if !self.unknown {
                    self.value = (self.value << 6) | (b & 0x3F) as u32;
                    self.index += 1;
                }
                self.to_follow -= 1;
                if self.to_follow > 0 {
                    return Dispatch::None;
                }
                if self.unknown {
                    // Ambiguous completion (C1-ignore vs generic collect is
                    // unknowable): dispatch `None` so trackers never cancel on it.
                    self.unknown = false;
                    self.value = 0;
                    self.index = 0;
                    return Dispatch::None;
                }
                let (value, index) = (self.value, self.index);
                self.value = 0;
                self.index = 0;
                let overlong = (index == 2 && value <= 0x7F)
                    || (index == 3 && value < 0x800)
                    || (index == 4 && value < 0x1_0000);
                if !overlong && (0x80..=0x9F).contains(&value) {
                    return Dispatch::None; // C1: ignored, collected nothing.
                }
                return Dispatch::Generic;
            }
            // Interrupted character: Java emits U+FFFD directly (never collected)
            // and reprocesses this byte from scratch below.
            self.to_follow = 0;
            self.unknown = false;
            self.value = 0;
            self.index = 0;
        }
        if b < 0x80 {
            return Dispatch::Ascii(b);
        }
        let (follow, mask) = match b {
            0xC0..=0xDF => (1, 0x1F),
            0xE0..=0xEF => (2, 0x0F),
            0xF0..=0xF7 => (3, 0x07),
            _ => return Dispatch::Generic, // Stray continuation / invalid lead: U+FFFD.
        };
        self.to_follow = follow;
        self.value = (b & mask) as u32;
        self.index = 1;
        self.unknown = false;
        Dispatch::None
    }
}

/// Whether `processCodePoint` intercepts this ASCII codepoint in its leading
/// switch (NUL/BEL/BS/HT/LF/VT/FF/CR/SO/SI/CAN/SUB/ESC), so it is never collected
/// into `mTerminalControlArgs` by the ordinary OSC/DCS dispatch. Intercepted
/// codepoints leave escape state (and OSC/DCS pending flags) untouched, except
/// CAN/SUB aborting and ESC's string-state handling, which the parser mirrors.
#[inline]
fn is_intercepted_cp(c: u8) -> bool {
    matches!(
        c,
        0x00 | 0x07 | 0x08 | 0x09 | 0x0A | 0x0B | 0x0C | 0x0D | 0x0E | 0x0F | 0x18 | 0x1A | 0x1B
    )
}

/// The OSC payload prefix Java's fast path keys on (`OSC 1337;`, iTerm image).
const OSC_FAST_PREFIX: &[u8] = b"1337;";

/// The fused single walk over one chunk: segmentation plus CSI- and
/// string-candidate detection in one pass, merging exactly what the former
/// `scan_segments`, `find_csi_candidates` and `find_string_candidates` walks
/// did (same parser sync incl. the DCS-pending value 5 never written to Java,
/// same Utf8Mirror/guard/`osc_prefix`/`SixelTracker` feeding, same candidate
/// anchoring and guarded-stickiness rules). Candidates are recorded with the
/// separate walks' semantics even on `scan_segments`' guarded fast path:
/// while a guard is active the bytes are negative, but string anchoring,
/// kind/payload-start and guarded tracking still update exactly as
/// `find_string_candidates` did, payload bytes included via the Utf8Mirror.
///
/// A byte is a fast byte only when the parser is grounded before it (no escape
/// state, no UTF-8 pending) and no guard is active. String sequences started
/// before this chunk are guarded from the first byte (chunk rule: they are never
/// eligible for native application, and their collected prefix — hence whether
/// Java has taken or will take a fast path — is not visible from this chunk), as
/// are OSC `1337;` and sixel DCS sequences detected at their start in this chunk.
#[allow(clippy::too_many_lines)]
fn scan_chunk(
    data: &[u8],
    java_state: u8,
    utf8_to_follow: u8,
    dcs_esc_pending: bool,
) -> (Vec<i32>, Vec<CsiCandidate>, Vec<StringCandidate>) {
    let mut parser = parser::EscapeParser::new();
    let synced = if java_state == parser::ESC_DCS && dcs_esc_pending {
        parser::DCS_ESC_PENDING
    } else {
        java_state
    };
    parser.sync(synced, utf8_to_follow);

    let mut guard = match synced {
        parser::ESC_OSC => Guard::Osc { esc_pending: false },
        parser::ESC_OSC__ESC => Guard::Osc { esc_pending: true },
        parser::ESC_DCS => Guard::Dcs { esc_pending: false },
        parser::DCS_ESC_PENDING => Guard::Dcs { esc_pending: true },
        _ => Guard::None,
    };
    // Length of the OSC-fast-prefix matched so far in the current undecided OSC
    // sequence started in this chunk; `None` when not tracking (decided either way).
    let mut osc_prefix: Option<usize> = None;
    let mut sixel: Option<SixelTracker> = None;
    let mut utf8 = Utf8Mirror::new(utf8_to_follow);

    let mut segments: Vec<i32> = Vec::new();
    let mut run: i32 = 0;

    // CSI-candidate anchoring (mirrors `find_csi_candidates`).
    let mut csi_seq_start: Option<usize> = None;
    let mut csi_bracket_seen = false;
    let mut csi_grounded = false;
    let mut csi_out: Vec<CsiCandidate> = Vec::new();

    // String-candidate anchoring (mirrors `find_string_candidates`).
    let mut str_seq_start: Option<usize> = None;
    let mut str_kind: Option<StringKind> = None;
    let mut str_payload_start = 0usize;
    let mut str_guarded = false;
    let mut str_grounded = false;
    let mut str_out: Vec<StringCandidate> = Vec::new();

    for (i, &b) in data.iter().enumerate() {
        // Stepped for every byte (guarded or not) so it stays in sync with the
        // parser; only consumed by guard detection on the unguarded path.
        let dispatched = utf8.step(b);
        let prev_state = parser.state;
        let guard_before = guard;
        let grounded_before = prev_state == parser::ESC_NONE && parser.utf8_to_follow == 0;
        let fast = guard_before == Guard::None && grounded_before && is_fast_byte(b);
        let feed = parser.feed(b);

        // CSI anchoring: a fresh escape (from ground, or an ESC restart of the
        // previous sequence) re-anchors; ESC `[` marks the bracket.
        if b == 0x1B && parser.state == parser::ESC {
            csi_seq_start = Some(i);
            csi_grounded = grounded_before;
            csi_bracket_seen = false;
        } else if prev_state == parser::ESC && parser.state == parser::ESC_CSI {
            csi_bracket_seen = true;
        }

        // String anchoring, plus the shared OSC/sixel tracker initiation the
        // segment walk also performed on an ESC -> OSC/DCS transition. A guard
        // active at the anchor spans the candidate, so it starts out guarded.
        if b == 0x1B && parser.state == parser::ESC {
            str_seq_start = Some(i);
            str_grounded = grounded_before;
            str_kind = None;
            str_guarded = guard_before != Guard::None;
            osc_prefix = None;
            sixel = None;
        } else if prev_state == parser::ESC {
            match parser.state {
                parser::ESC_OSC => osc_prefix = Some(0),
                parser::ESC_DCS => sixel = Some(SixelTracker::new()),
                _ => {}
            }
            // Only an introducer immediately after the anchoring ESC can be
            // batch-applied: executed controls between ESC and `]`/`P`/`_`
            // (LF, BS, ...) have side effects the payload entry never sees,
            // so those candidates delegate instead.
            if str_seq_start.map(|s| i == s + 1).unwrap_or(false) && str_kind.is_none() {
                str_kind = match parser.state {
                    parser::ESC_OSC => Some(StringKind::Osc),
                    parser::ESC_DCS => Some(StringKind::Dcs),
                    parser::ESC_APC => Some(StringKind::Apc),
                    _ => None,
                };
                if str_kind.is_some() {
                    str_payload_start = i + 1;
                }
            }
        }

        if fast {
            run += 1;
            continue;
        }
        if run > 0 {
            segments.push(run);
            run = 0;
        }
        match segments.last_mut() {
            Some(last) if *last < 0 => *last -= 1,
            _ => segments.push(-1),
        }

        if guard_before != Guard::None {
            if str_seq_start.is_some() {
                str_guarded = true;
            }
            guard = guard_after_byte(guard_before, b);
            if guard == Guard::None {
                osc_prefix = None;
                sixel = None;
            }
        } else {
            // Guard detection is fed only codepoints Java actually collects into
            // mTerminalControlArgs (mirroring processCodePoint's intercept order):
            // intercepted controls/CAN/SUB/ESC/BEL, C1s, partial or interrupted
            // UTF-8 bytes and ambiguous synced-prefix completions collect nothing
            // and must never cancel detection (ignoring them can only over-guard,
            // which delegates exactly). A collected mismatch cancels, as in Java.
            if let Some(matched) = osc_prefix {
                // The collected char for this dispatch in an OSC sequence, if any.
                // In ESC_OSC__ESC Java collects the pending ESC first, then the char;
                // ESC matches no prefix byte, so any collected char there cancels.
                let collected: Option<Dispatch> = match prev_state {
                    parser::ESC_OSC => match dispatched {
                        Dispatch::Ascii(c) if !is_intercepted_cp(c) => Some(Dispatch::Ascii(c)),
                        Dispatch::Generic => Some(Dispatch::Generic),
                        _ => None,
                    },
                    parser::ESC_OSC__ESC => match dispatched {
                        // '\\' terminates (not collected); intercepted codepoints
                        // are not collected and retain the pending substate.
                        Dispatch::Ascii(c) if c != b'\\' && !is_intercepted_cp(c) => {
                            Some(Dispatch::Ascii(c))
                        }
                        Dispatch::Generic => Some(Dispatch::Generic),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(c) = collected {
                    let cancel = prev_state == parser::ESC_OSC__ESC
                        || match c {
                            Dispatch::Ascii(c) => c != OSC_FAST_PREFIX[matched],
                            Dispatch::Generic | Dispatch::None => true,
                        };
                    if cancel {
                        osc_prefix = None;
                    } else {
                        let matched = matched + 1;
                        if matched == OSC_FAST_PREFIX.len() {
                            guard = Guard::Osc { esc_pending: false };
                            osc_prefix = None;
                            sixel = None;
                            if str_seq_start.is_some() {
                                str_guarded = true;
                            }
                        } else {
                            osc_prefix = Some(matched);
                        }
                    }
                }
            }

            if let Some(tracker) = sixel.as_mut() {
                // Collected DCS chars, as tracker bytes: a generic character is any
                // "other" char for Java's sixel check. In DCS-pending, a collected
                // '\\' is ST (doDcs terminator branch), not payload; ESC and all
                // intercepted codepoints collect nothing and retain the pending flag.
                let collected: Option<u8> =
                    if prev_state != parser::ESC_DCS && prev_state != parser::DCS_ESC_PENDING {
                        None
                    } else {
                        match dispatched {
                            Dispatch::Ascii(c) if !is_intercepted_cp(c) => {
                                if prev_state == parser::DCS_ESC_PENDING && c == b'\\' {
                                    None
                                } else {
                                    Some(c)
                                }
                            }
                            Dispatch::Generic => Some(0x80),
                            Dispatch::None | Dispatch::Ascii(_) => None,
                        }
                    };
                if let Some(pb) = collected {
                    if tracker.feed(pb) {
                        guard = Guard::Dcs { esc_pending: false };
                    }
                }
                if guard != Guard::None {
                    osc_prefix = None;
                    sixel = None;
                    if str_seq_start.is_some() {
                        str_guarded = true;
                    }
                }
            }
        }

        match feed {
            parser::Feed::SequenceComplete => {
                if csi_bracket_seen {
                    if let Some(start) = csi_seq_start {
                        let parsed = parser::parse_csi(&data[start..=i]);
                        let op = parsed
                            .as_ref()
                            .and_then(|p| parser::csi_op(p.final_byte, p.private, &p.params));
                        csi_out.push(CsiCandidate {
                            start,
                            end: i + 1,
                            op,
                            subparam_mask: parsed.map(|p| p.subparam_mask).unwrap_or(0),
                            grounded_at_start: csi_grounded,
                        });
                    }
                }
                csi_seq_start = None;
                csi_bracket_seen = false;
                csi_grounded = false;
            }
            parser::Feed::SequenceAborted => {
                csi_seq_start = None;
                csi_bracket_seen = false;
                csi_grounded = false;
            }
            _ => {}
        }
        match feed {
            parser::Feed::SequenceComplete => {
                if let (Some(start), Some(k)) = (str_seq_start, str_kind) {
                    str_out.push(StringCandidate {
                        start,
                        end: i + 1,
                        payload_start: str_payload_start,
                        kind: k,
                        guarded: str_guarded,
                        grounded_at_start: str_grounded,
                    });
                }
                str_seq_start = None;
                str_kind = None;
                str_guarded = false;
                osc_prefix = None;
                sixel = None;
            }
            parser::Feed::SequenceAborted => {
                str_seq_start = None;
                str_kind = None;
                str_guarded = false;
                osc_prefix = None;
                sixel = None;
            }
            _ => {}
        }
        // ESC from ESC_OSC__ESC restarts the escape in Java: the OSC sequence ended
        // without a completion feed, so any OSC prefix tracking ends with it.
        if prev_state == parser::ESC_OSC__ESC && b == 0x1B {
            osc_prefix = None;
        }
    }
    if run > 0 {
        segments.push(run);
    }
    (segments, csi_out, str_out)
}

/// Test-only projection of [`scan_chunk`]: the unit tests pin the separate
/// segment walk's exact output.
#[cfg(test)]
fn scan_segments(
    data: &[u8],
    java_state: u8,
    utf8_to_follow: u8,
    dcs_esc_pending: bool,
) -> Vec<i32> {
    scan_chunk(data, java_state, utf8_to_follow, dcs_esc_pending).0
}

/// Whether `b` is a printable byte in the ground state: Java's `processCodePoint` sends every
/// `b >= 32` to `emitCodePoint`. DEL (0x7F) is left out: its display width is not 1, so the row
/// writer cannot take its fast path.
#[inline]
fn is_printable(b: u8) -> bool {
    (0x20..=0x7E).contains(&b)
}

/// Bytes the run writer handles itself in the ground state: printable ASCII plus CR, LF, VT and
/// FF. In the ground state CR is "cursor to left margin" and LF/VT/FF are `doLinefeed` (cursor
/// down, scrolling at the bottom margin); both are reproduced in `nativeRunCells`.
#[inline]
fn is_fast_byte(b: u8) -> bool {
    is_printable(b) || b == b'\r' || (0x0A..=0x0C).contains(&b)
}

/// Appends `buffer[0..length]` to the emulator.
///
/// The chunk may start in any Java escape state: the parser is synced from Java's
/// `mEscapeState`/`mUtf8ToFollow`/DCS-pending fields on entry, so the `clean`
/// argument (kept for signature compatibility) no longer gates anything. Returns
/// `false` only when the chunk cannot be taken at all (field/method lookup
/// failure before anything was applied), in which case Java runs its byte loop.
/// Returns `true` when the whole chunk was processed here.
///
/// Dispatch: one fused [`scan_chunk`] walk plans the chunk. Delegated ranges
/// (negative-segment bytes not applied natively, rejected candidates, positive
/// runs whose direct guards fail or which the run writer only partly takes)
/// accumulate in a contiguous pending region and reach Java in single batched
/// `applySegments` calls over the original buffer, flushed before a candidate
/// is evaluated for native application (the grounded re-read must see Java
/// caught up), before a direct positive run (the writer's Java callbacks read
/// Java cursor/style fields pending bytes would have changed), and at chunk
/// end. Positive runs whose Java-`applySegments` guards pass are applied
/// directly by the run writer on the chunk slice. `started` keeps its
/// pre-batch meaning: until the first byte is actually applied (flush,
/// direct run or native candidate), a pre-call failure can still fall back
/// to Java's byte loop for the whole chunk (return 0); any later failure
/// never replays (return 1, see `delegate_fail_action`).
#[no_mangle]
pub extern "system" fn Java_com_termux_terminal_TerminalCore_nativeAppend<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    emulator: JObject<'local>,
    buffer: JByteArray<'local>,
    length: jint,
    _clean: jboolean,
) -> jboolean {
    let len = length.max(0) as usize;
    if len == 0 {
        return 1;
    }
    let ids = match init_ids(&mut env) {
        Some(i) => i,
        None => return 0,
    };
    // Sync inputs, read before anything is applied: on failure Java's byte loop
    // still owns the whole chunk, exactly once.
    let java_state = match get_i(&mut env, &emulator, ids.escape_state) {
        Some(s) => s as u8,
        None => return 0,
    };
    let utf8_to_follow = match get_b(&mut env, &emulator, ids.utf8_to_follow) {
        Some(u) => u as u8,
        None => return 0,
    };
    let dcs_esc_pending = match get_z(&mut env, &emulator, ids.dcs_esc) {
        Some(p) => p,
        None => return 0,
    };

    let class = match env.get_object_class(&emulator) {
        Ok(c) => c,
        Err(_) => return 0,
    };
    let apply_id = match env.get_method_id(&class, "applySegments", "([BI[I)V") {
        Ok(id) => id,
        Err(_) => return 0,
    };
    let _ = env.delete_local_ref(class);

    // Copy the chunk out for scanning and direct runs: delegated ranges go
    // back through Java on the original (unpinned) buffer, and the array
    // must not stay pinned while Java is called. The pin ends with this block.
    let data: Vec<u8> = {
        // SAFETY: the array is only read and released without copying back when `elements` drops.
        match unsafe { env.get_array_elements(&buffer, jni::objects::ReleaseMode::NoCopyBack) } {
            Ok(elements) => {
                // SAFETY: the VM guarantees at least `len` bytes (Java passes the array's
                // length), and the slice is only read while pinned.
                unsafe { std::slice::from_raw_parts(elements.as_ptr() as *const u8, len) }.to_vec()
            }
            Err(_) => return 0,
        }
    };

    // One fused walk: positive segment = fast run (printable ASCII +
    // CR/LF/VT/FF in the ground state), negative = bytes for processByte.
    // Inside negative segments, completed in-chunk CSI sequences with a decoded
    // op are applied natively when Java is grounded at their start; everything
    // else delegates byte-exact through the pending-region batching above.
    let (segments, candidates, string_candidates) =
        scan_chunk(&data, java_state, utf8_to_follow, dcs_esc_pending);

    let Some((screen, lines)) = fetch_screen_lines(&mut env, &emulator, &ids) else {
        clear_pending_exception(&mut env);
        return 0;
    };
    let mut ctx = ChunkCtx {
        st: RunState::default(),
        cache: RowCache::empty(),
        screen,
        lines,
    };
    let result = native_append_inner(
        &mut env,
        &emulator,
        &ids,
        apply_id,
        &buffer,
        &data,
        &segments,
        candidates,
        string_candidates,
        &mut ctx,
    );
    ctx.cleanup(&env);
    result
}

/// The dispatch body of `nativeAppend`, split out so the wrapper owns the
/// chunk context's local refs and deletes them on every return path
/// (ADR-016): the mirror bulk-syncs at entry, and every early return here
/// (including the exception-pending paths) unwinds to that cleanup.
#[allow(clippy::too_many_arguments)]
fn native_append_inner<'local>(
    env: &mut JNIEnv<'local>,
    emulator: &JObject<'local>,
    ids: &Ids,
    apply_id: JMethodID,
    buffer: &JByteArray<'local>,
    data: &[u8],
    segments: &[i32],
    mut candidates: Vec<CsiCandidate>,
    string_candidates: Vec<StringCandidate>,
    ctx: &mut ChunkCtx<'local>,
) -> jboolean {
    bulk_load(env, emulator, ids, ctx);

    let mut pending = Pending::empty();
    let mut pos = 0usize;
    let mut cand_idx = 0usize;
    let mut scnd_idx = 0usize;
    let mut started = false;
    for &seg in segments {
        if seg > 0 {
            let run_len = seg as usize;
            let run_start = pos;
            // Sticky bail (ADR-017): once a resync has reported Java
            // in-sequence against the walk's grounded belief, nothing in
            // this chunk is applied natively again — delegate whole
            // (exactly once, through the pending region).
            if ctx.st.bail_to_delegation {
                if let Err(fail) = append_pending(
                    env,
                    emulator,
                    apply_id,
                    buffer,
                    ids,
                    &mut pending,
                    ctx,
                    &mut started,
                    run_start,
                    seg,
                ) {
                    return delegate_fail_return(env, emulator, ids, ctx, fail, started);
                }
                pos += run_len;
                continue;
            }
            // Leading-break prefix: delegate it exactly as Java's
            // applySegments pre-loop processes it (processCodePoint per
            // break) instead of handing it to the run writer. The writer
            // can take leading breaks (it handles CR/LF anywhere, and its
            // scroll case delegates per byte when it cannot scroll
            // inline), and delegating the prefix matches the combined
            // Java pre-loop + nativeRunCells behaviour byte-for-byte.
            // The one exception is a breaks-only segment with nothing
            // pending (e.g. the CRLF between two SGRs in escape-heavy
            // output), which `inline_breaks` handles in Rust below:
            // delegating it would force a full `applySegments` flush at
            // the next candidate evaluation, one Java entry per line.
            // The prefix otherwise appends contiguously to any pending
            // delegated bytes and flushes with them below. Mid-run breaks
            // still go to the writer with the remainder.
            let mut lead = 0usize;
            while lead < run_len && matches!(data[run_start + lead], b'\r' | b'\n' | 0x0B | 0x0C) {
                lead += 1;
            }
            if lead > 0 {
                // Breaks-only segment with nothing pending (the CRLF between
                // two escapes in escape-heavy output): handle the breaks
                // inline in Rust. Delegating them would append them to the
                // pending region only for the next candidate evaluation to
                // flush them through a full `applySegments` call — one Java
                // entry per line. `inline_breaks` stops at the first byte it
                // cannot reproduce exactly; only the unconsumed remainder
                // delegates, exactly as today. Leading-break prefixes of
                // longer runs keep the delegation above this round.
                let mut handled = 0usize;
                if pending.is_empty() && lead == run_len {
                    handled =
                        inline_breaks(env, emulator, ids, ctx, &data[run_start..run_start + lead]);
                    // A failed scroll blanking leaves its exception pending;
                    // as after a direct run, propagate it (return 1) instead
                    // of calling Java further.
                    if env.exception_check().unwrap_or(true) {
                        return 1;
                    }
                    if handled > 0 {
                        started = true;
                    }
                }
                if handled < lead {
                    if let Err(fail) = append_pending(
                        env,
                        emulator,
                        apply_id,
                        buffer,
                        ids,
                        &mut pending,
                        ctx,
                        &mut started,
                        run_start + handled,
                        (lead - handled) as i32,
                    ) {
                        return delegate_fail_return(env, emulator, ids, ctx, fail, started);
                    }
                }
                pos += lead;
                if lead == run_len {
                    continue;
                }
            }
            let rem_start = pos;
            let rem_len = run_len - lead;
            // Flush trigger (b): pending delegated bytes must reach Java before
            // the direct-run guards (and the writer's callbacks) read its fields.
            if let Err(fail) = flush_pending(
                env,
                emulator,
                apply_id,
                buffer,
                ids,
                &mut pending,
                ctx,
                &mut started,
            ) {
                return delegate_fail_return(env, emulator, ids, ctx, fail, started);
            }
            match direct_run_style(env, emulator, ids, ctx) {
                Some(style) => {
                    let consumed = run_cells_inner(
                        env,
                        emulator,
                        ids,
                        buffer,
                        &data[rem_start..rem_start + rem_len],
                        rem_start,
                        style,
                        ctx,
                    );
                    // The writer may return with a Java exception pending (a
                    // failed callback); no further JNI call is safe then, and
                    // the pre-batch flow's net effect (exception propagates,
                    // remainder never replayed) is return 1 with it pending.
                    if env.exception_check().unwrap_or(true) {
                        return 1;
                    }
                    let consumed = consumed.max(0) as usize;
                    if consumed > 0 {
                        started = true;
                    }
                    if consumed < rem_len {
                        // Remainder (the whole remainder run when consumed == 0)
                        // delegates as a positive segment: Java's applySegments
                        // then runs its leading-break loop and processCodePoint
                        // remainder, exactly as after a partial nativeRunCells take.
                        let rem = (rem_len - consumed) as i32;
                        if let Err(fail) = append_pending(
                            env,
                            emulator,
                            apply_id,
                            buffer,
                            ids,
                            &mut pending,
                            ctx,
                            &mut started,
                            rem_start + consumed,
                            rem,
                        ) {
                            return delegate_fail_return(env, emulator, ids, ctx, fail, started);
                        }
                    }
                    // The writer changes no style/margin/mode fields (its Java
                    // callbacks are emit/processCodePoint cell writes), so the
                    // mirrored style/mode caches stay valid across direct runs;
                    // any later flush or applied string payload invalidates them.
                }
                None => {
                    if let Err(fail) = append_pending(
                        env,
                        emulator,
                        apply_id,
                        buffer,
                        ids,
                        &mut pending,
                        ctx,
                        &mut started,
                        rem_start,
                        rem_len as i32,
                    ) {
                        return delegate_fail_return(env, emulator, ids, ctx, fail, started);
                    }
                }
            }
            pos = rem_start + rem_len;
            continue;
        }
        let seg_end = pos + (-seg) as usize;
        let mut cur = pos;
        while cur < seg_end {
            // Sticky bail (ADR-017): delegate the rest of this segment
            // whole instead of evaluating any candidate natively.
            if ctx.st.bail_to_delegation {
                if let Err(fail) = append_pending(
                    env,
                    emulator,
                    apply_id,
                    buffer,
                    ids,
                    &mut pending,
                    ctx,
                    &mut started,
                    cur,
                    -((seg_end - cur) as i32),
                ) {
                    return delegate_fail_return(env, emulator, ids, ctx, fail, started);
                }
                break;
            }
            while cand_idx < candidates.len() && candidates[cand_idx].end <= cur {
                cand_idx += 1;
            }
            while scnd_idx < string_candidates.len() && string_candidates[scnd_idx].end <= cur {
                scnd_idx += 1;
            }
            let cand = candidates
                .get(cand_idx)
                .filter(|c| c.start >= cur && c.end <= seg_end);
            let scnd = string_candidates
                .get(scnd_idx)
                .filter(|c| c.start >= cur && c.end <= seg_end)
                .copied();
            // CSI and string candidates never overlap (one parser walk each,
            // anchored at the same ESCs); take the earlier one. A string
            // candidate is batch-applied only when unguarded and Java is
            // grounded at its start — guarded (OSC 1337; / sixel / spanning
            // a guard) and started-before sequences keep delegation.
            let use_string = match (cand, scnd) {
                (Some(c), Some(s)) => s.start < c.start,
                (None, Some(_)) => true,
                _ => false,
            };
            if use_string {
                let sc = scnd.expect("use_string implies a string candidate");
                if sc.start > cur {
                    let n = (sc.start - cur) as i32;
                    if let Err(fail) = append_pending(
                        env,
                        emulator,
                        apply_id,
                        buffer,
                        ids,
                        &mut pending,
                        ctx,
                        &mut started,
                        cur,
                        -n,
                    ) {
                        return delegate_fail_return(env, emulator, ids, ctx, fail, started);
                    }
                    cur = sc.start;
                    continue;
                }
                // cur == sc.start. A guarded candidate is never evaluated for
                // native application: it just extends the pending region.
                let applied = if sc.guarded {
                    false
                } else {
                    // Flush trigger (a): the grounded re-read below must see
                    // Java caught up with every byte before this sequence.
                    if let Err(fail) = flush_pending(
                        env,
                        emulator,
                        apply_id,
                        buffer,
                        ids,
                        &mut pending,
                        ctx,
                        &mut started,
                    ) {
                        return delegate_fail_return(env, emulator, ids, ctx, fail, started);
                    }
                    // Grounded trust (ADR-016): skip the re-reads only when
                    // the walk was grounded at the ESC, nothing is pending
                    // (the flush above just ran, so a delegation would have
                    // set needs_resync), and the mirror is in lockstep.
                    let grounded = if ctx.st.needs_resync {
                        resync_mirror(env, emulator, ids, ctx).unwrap_or(false)
                    } else if sc.grounded_at_start {
                        true
                    } else {
                        get_i(env, emulator, ids.escape_state)
                            .map(|s| s == 0)
                            .unwrap_or(false)
                            && get_b(env, emulator, ids.utf8_to_follow)
                                .map(|u| u == 0)
                                .unwrap_or(false)
                    };
                    grounded
                        && match apply_string_sequence(
                            env,
                            emulator,
                            ids,
                            ctx,
                            sc.kind,
                            &data[sc.payload_start..sc.end],
                        ) {
                            Ok(a) => a,
                            Err(fail) => {
                                return delegate_fail_return(env, emulator, ids, ctx, fail, started)
                            }
                        }
                };
                if applied {
                    started = true;
                    invalidate_after_delegate(env, ctx);
                } else if let Err(fail) = append_pending(
                    env,
                    emulator,
                    apply_id,
                    buffer,
                    ids,
                    &mut pending,
                    ctx,
                    &mut started,
                    cur,
                    -((sc.end - cur) as i32),
                ) {
                    return delegate_fail_return(env, emulator, ids, ctx, fail, started);
                }
                cur = sc.end;
                scnd_idx += 1;
                continue;
            }
            let Some(cand) = cand else {
                let n = (seg_end - cur) as i32;
                if let Err(fail) = append_pending(
                    env,
                    emulator,
                    apply_id,
                    buffer,
                    ids,
                    &mut pending,
                    ctx,
                    &mut started,
                    cur,
                    -n,
                ) {
                    return delegate_fail_return(env, emulator, ids, ctx, fail, started);
                }
                break;
            };
            let (c_start, c_end) = (cand.start, cand.end);
            if c_start > cur {
                let n = (c_start - cur) as i32;
                if let Err(fail) = append_pending(
                    env,
                    emulator,
                    apply_id,
                    buffer,
                    ids,
                    &mut pending,
                    ctx,
                    &mut started,
                    cur,
                    -n,
                ) {
                    return delegate_fail_return(env, emulator, ids, ctx, fail, started);
                }
                cur = c_start;
                continue;
            }
            // cur == c_start: apply natively only when Java is grounded right
            // before the sequence (so skipping its bytes leaves Java exactly
            // where it would be after processing them), the op is reproduced
            // exactly, and colon-subparameter SGR (delegated whole) is absent.
            // A candidate that cannot be applied at all (no op / colon SGR)
            // is never evaluated: it just extends the pending region.
            let delegate_sgr =
                matches!(&cand.op, Some(parser::CsiOp::Sgr(_))) && cand.subparam_mask != 0;
            let applied = if delegate_sgr || cand.op.is_none() {
                false
            } else {
                // Flush trigger (a) before the grounded re-read.
                if let Err(fail) = flush_pending(
                    env,
                    emulator,
                    apply_id,
                    buffer,
                    ids,
                    &mut pending,
                    ctx,
                    &mut started,
                ) {
                    return delegate_fail_return(env, emulator, ids, ctx, fail, started);
                }
                // Grounded trust (ADR-016), as for string candidates above.
                let grounded = if ctx.st.needs_resync {
                    resync_mirror(env, emulator, ids, ctx).unwrap_or(false)
                } else if cand.grounded_at_start {
                    true
                } else {
                    get_i(env, emulator, ids.escape_state)
                        .map(|s| s == 0)
                        .unwrap_or(false)
                        && get_b(env, emulator, ids.utf8_to_follow)
                            .map(|u| u == 0)
                            .unwrap_or(false)
                };
                // Take ownership of the op instead of cloning it: the
                // candidate is consumed by this evaluation either way
                // (`cand_idx` advances below), and cloning a SGR parameter
                // list per evaluation is a wasted allocation.
                let op = candidates[cand_idx].op.take();
                grounded && op.is_some_and(|op| apply_csi(env, emulator, ids, ctx, op))
            };
            if applied {
                started = true;
            } else if let Err(fail) = append_pending(
                env,
                emulator,
                apply_id,
                buffer,
                ids,
                &mut pending,
                ctx,
                &mut started,
                cur,
                -((c_end - cur) as i32),
            ) {
                return delegate_fail_return(env, emulator, ids, ctx, fail, started);
            }
            cur = c_end;
            cand_idx += 1;
        }
        pos = seg_end;
    }
    // Flush trigger (c): chunk end.
    if let Err(fail) = flush_pending(
        env,
        emulator,
        apply_id,
        buffer,
        ids,
        &mut pending,
        ctx,
        &mut started,
    ) {
        return delegate_fail_return(env, emulator, ids, ctx, fail, started);
    }
    sync_out(env, emulator, ids, ctx);
    1
}

/// Reads an int field through a cached field id.
fn get_i(env: &mut JNIEnv, obj: &JObject, id: JFieldID) -> Option<i32> {
    // `id` belongs to obj's class and is an int field.
    env.get_field_unchecked(obj, id, ReturnType::Primitive(Primitive::Int))
        .ok()
        .and_then(|v| v.i().ok())
}

/// Reads a byte field through a cached field id (`mUtf8ToFollow` is a Java `byte`).
fn get_b(env: &mut JNIEnv, obj: &JObject, id: JFieldID) -> Option<i32> {
    // `id` belongs to obj's class and is a byte field.
    env.get_field_unchecked(obj, id, ReturnType::Primitive(Primitive::Byte))
        .ok()
        .and_then(|v| v.b().ok())
        .map(|b| b as i32)
}

/// Reads a boolean field through a cached field id.
fn get_z(env: &mut JNIEnv, obj: &JObject, id: JFieldID) -> Option<bool> {
    // `id` belongs to obj's class and is a boolean field.
    env.get_field_unchecked(obj, id, ReturnType::Primitive(Primitive::Boolean))
        .ok()
        .and_then(|v| v.z().ok())
}

/// Reads an object field through a cached field id.
fn get_o<'a>(env: &mut JNIEnv<'a>, obj: &JObject, id: JFieldID) -> Option<JObject<'a>> {
    // `id` belongs to obj's class and is a reference field.
    env.get_field_unchecked(obj, id, ReturnType::Object)
        .ok()
        .and_then(|v| v.l().ok())
}

fn set_i(env: &mut JNIEnv, obj: &JObject, id: JFieldID, value: i32) {
    // `id` belongs to obj's class and is an int field.
    let _ = env.set_field_unchecked(obj, id, JValue::Int(value));
}

fn set_z(env: &mut JNIEnv, obj: &JObject, id: JFieldID, value: bool) {
    // `id` belongs to obj's class and is a boolean field.
    let _ = env.set_field_unchecked(obj, id, JValue::Bool(value as u8));
}

/// JNI ids of everything the run writer touches, looked up once per process.
#[derive(Copy, Clone)]
struct Ids {
    cursor_row: JFieldID,
    cursor_col: JFieldID,
    right: JFieldID,
    left: JFieldID,
    top: JFieldID,
    bottom: JFieldID,
    emu_rows: JFieldID,
    emu_cols: JFieldID,
    dec_flags: JFieldID,
    scroll_counter: JFieldID,
    about: JFieldID,
    screen: JFieldID,
    last_emitted: JFieldID,
    lines: JFieldID,
    total_rows: JFieldID,
    buf_rows: JFieldID,
    buf_cols: JFieldID,
    active_transcript: JFieldID,
    first_row: JFieldID,
    text: JFieldID,
    style: JFieldID,
    wide: JFieldID,
    line_wrap: JFieldID,
    has_bitmap: JFieldID,
    escape_state: JFieldID,
    utf8_to_follow: JFieldID,
    dcs_esc: JFieldID,
    fore_color: JFieldID,
    back_color: JFieldID,
    underline_color: JFieldID,
    effect: JFieldID,
    main_buffer: JFieldID,
    row_clear: JMethodID,
    /// `TerminalRow.setChar(int, int, long)` for wide-row cells. Optional:
    /// a missing entry only makes the wide branch delegate via
    /// `emitAsciiRunSlow`, never the whole chunk.
    row_set_char: Option<JMethodID>,
    /// `TerminalRow.getSpaceUsed()` for `nativePrepareRows`. Optional: a
    /// missing entry only makes that row's prepared `used` stay 0, never
    /// the append path.
    row_space_used: Option<JMethodID>,
    emit: JMethodID,
    process_cp: JMethodID,
    slow: JMethodID,
    block_set: JMethodID,
    clear_transcript: JMethodID,
    /// Whole-string payload entries. Optional: a missing entry only makes
    /// `apply_string_sequence` delegate that sequence, never the whole chunk.
    osc_payload: Option<JMethodID>,
    dcs_payload: Option<JMethodID>,
    apc_payload: Option<JMethodID>,
    /// Direct-run guard fields (optional: a missing entry only makes direct
    /// positive runs delegate, never the whole chunk).
    use_line_drawing_g0: Option<JFieldID>,
    use_line_drawing_g1: Option<JFieldID>,
    insert_mode: Option<JFieldID>,
}

/// `DECSET_BIT_AUTOWRAP` in TerminalEmulator (`1 << 3`): pending-wrap behaviour is on.
const DECSET_BIT_AUTOWRAP: i32 = 1 << 3;

/// `DECSET_BIT_ORIGIN_MODE` in TerminalEmulator (`1 << 2`): cursor addressing is margin-relative.
const DECSET_BIT_ORIGIN_MODE: i32 = 1 << 2;

static IDS: std::sync::OnceLock<Ids> = std::sync::OnceLock::new();

/// Looks the ids up (once) inside a JNI call.
fn init_ids(env: &mut JNIEnv) -> Option<Ids> {
    if let Some(ids) = IDS.get() {
        return Some(*ids);
    }
    let emu_class = env
        .find_class("com/termux/terminal/TerminalEmulator")
        .ok()?;
    let screen_class = env.find_class("com/termux/terminal/TerminalBuffer").ok()?;
    let row_class = env.find_class("com/termux/terminal/TerminalRow").ok()?;
    let found = Ids {
        cursor_row: env.get_field_id(&emu_class, "mCursorRow", "I").ok()?,
        cursor_col: env.get_field_id(&emu_class, "mCursorCol", "I").ok()?,
        right: env.get_field_id(&emu_class, "mRightMargin", "I").ok()?,
        left: env.get_field_id(&emu_class, "mLeftMargin", "I").ok()?,
        top: env.get_field_id(&emu_class, "mTopMargin", "I").ok()?,
        bottom: env.get_field_id(&emu_class, "mBottomMargin", "I").ok()?,
        emu_rows: env.get_field_id(&emu_class, "mRows", "I").ok()?,
        emu_cols: env.get_field_id(&emu_class, "mColumns", "I").ok()?,
        dec_flags: env
            .get_field_id(&emu_class, "mCurrentDecSetFlags", "I")
            .ok()?,
        scroll_counter: env.get_field_id(&emu_class, "mScrollCounter", "I").ok()?,
        about: env.get_field_id(&emu_class, "mAboutToAutoWrap", "Z").ok()?,
        screen: env
            .get_field_id(
                &emu_class,
                "mScreen",
                "Lcom/termux/terminal/TerminalBuffer;",
            )
            .ok()?,
        last_emitted: env
            .get_field_id(&emu_class, "mLastEmittedCodePoint", "I")
            .ok()?,
        lines: env
            .get_field_id(
                &screen_class,
                "mLines",
                "[Lcom/termux/terminal/TerminalRow;",
            )
            .ok()?,
        total_rows: env.get_field_id(&screen_class, "mTotalRows", "I").ok()?,
        buf_rows: env.get_field_id(&screen_class, "mScreenRows", "I").ok()?,
        buf_cols: env.get_field_id(&screen_class, "mColumns", "I").ok()?,
        active_transcript: env
            .get_field_id(&screen_class, "mActiveTranscriptRows", "I")
            .ok()?,
        first_row: env
            .get_field_id(&screen_class, "mScreenFirstRow", "I")
            .ok()?,
        text: env.get_field_id(&row_class, "mText", "[C").ok()?,
        style: env.get_field_id(&row_class, "mStyle", "[J").ok()?,
        wide: env
            .get_field_id(&row_class, "mHasNonOneWidthOrSurrogateChars", "Z")
            .ok()?,
        line_wrap: env.get_field_id(&row_class, "mLineWrap", "Z").ok()?,
        has_bitmap: env
            .get_field_id(&row_class, "mHasTerminalBitmap", "Z")
            .ok()?,
        escape_state: env.get_field_id(&emu_class, "mEscapeState", "I").ok()?,
        utf8_to_follow: env.get_field_id(&emu_class, "mUtf8ToFollow", "B").ok()?,
        dcs_esc: env.get_field_id(&emu_class, "ESC_DCS__ESC", "Z").ok()?,
        fore_color: env.get_field_id(&emu_class, "mForeColor", "I").ok()?,
        back_color: env.get_field_id(&emu_class, "mBackColor", "I").ok()?,
        underline_color: env.get_field_id(&emu_class, "mUnderlineColor", "I").ok()?,
        effect: env.get_field_id(&emu_class, "mEffect", "I").ok()?,
        main_buffer: env
            .get_field_id(
                &emu_class,
                "mMainBuffer",
                "Lcom/termux/terminal/TerminalBuffer;",
            )
            .ok()?,
        row_clear: env.get_method_id(&row_class, "clear", "(J)V").ok()?,
        row_set_char: match env.get_method_id(&row_class, "setChar", "(IIJ)V") {
            Ok(id) => Some(id),
            Err(_) => {
                let _ = env.exception_clear();
                None
            }
        },
        row_space_used: match env.get_method_id(&row_class, "getSpaceUsed", "()I") {
            Ok(id) => Some(id),
            Err(_) => {
                let _ = env.exception_clear();
                None
            }
        },
        emit: env
            .get_method_id(&emu_class, "emitCodePoint", "(I)V")
            .ok()?,
        process_cp: env
            .get_method_id(&emu_class, "processCodePoint", "(I)V")
            .ok()?,
        slow: env
            .get_method_id(&emu_class, "emitAsciiRunSlow", "([BII)V")
            .ok()?,
        block_set: env
            .get_method_id(&screen_class, "blockSet", "(IIIIIJ)V")
            .ok()?,
        clear_transcript: env
            .get_method_id(&screen_class, "clearTranscript", "()V")
            .ok()?,
        osc_payload: match env.get_method_id(&emu_class, "applyOscPayload", "([BII)V") {
            Ok(id) => Some(id),
            Err(_) => {
                let _ = env.exception_clear();
                None
            }
        },
        dcs_payload: match env.get_method_id(&emu_class, "applyDcsPayload", "([BII)V") {
            Ok(id) => Some(id),
            Err(_) => {
                let _ = env.exception_clear();
                None
            }
        },
        apc_payload: match env.get_method_id(&emu_class, "applyApcPayload", "([BII)V") {
            Ok(id) => Some(id),
            Err(_) => {
                let _ = env.exception_clear();
                None
            }
        },
        use_line_drawing_g0: match env.get_field_id(&emu_class, "mUseLineDrawingG0", "Z") {
            Ok(id) => Some(id),
            Err(_) => {
                let _ = env.exception_clear();
                None
            }
        },
        use_line_drawing_g1: match env.get_field_id(&emu_class, "mUseLineDrawingG1", "Z") {
            Ok(id) => Some(id),
            Err(_) => {
                let _ = env.exception_clear();
                None
            }
        },
        insert_mode: match env.get_field_id(&emu_class, "mInsertMode", "Z") {
            Ok(id) => Some(id),
            Err(_) => {
                let _ = env.exception_clear();
                None
            }
        },
    };
    let _ = IDS.set(found);
    IDS.get().copied()
}

/// Cached emulator/buffer state mirrored from Java and flushed back before any Java delegate
/// call. Java fields stay authoritative: every delegate is followed by a re-read.
#[derive(Clone, Copy, Default)]
struct RunState {
    row: i32,
    col: i32,
    left: i32,
    right: i32,
    top: i32,
    bottom: i32,
    emu_rows: i32,
    emu_cols: i32,
    about: bool,
    autowrap: bool,
    scroll_counter: i32,
    total_rows: i32,
    buf_rows: i32,
    buf_cols: i32,
    active_transcript: i32,
    first_row: i32,
    /// Inline scrolls updated the mirrored scroll fields; they are written back on the next
    /// flush (before any Java delegate, and at the end of the run).
    scroll_dirty: bool,
    /// The current SGR style fields (`mForeColor`/`mBackColor`/`mUnderlineColor`/`mEffect`),
    /// loaded lazily by `ensure_style` for native CSI application.
    fore: i32,
    back: i32,
    underline: i32,
    effect: i32,
    style_loaded: bool,
    /// Cached `mUseLineDrawingG0`/`mUseLineDrawingG1`/`mInsertMode` for the
    /// direct-run guards, loaded lazily like the style and invalidated with
    /// it (only delegated bytes or string payloads can change them, and both
    /// pass through a flush / applied-string invalidation).
    line_drawing_g0: bool,
    line_drawing_g1: bool,
    insert_mode: bool,
    mode_guards_loaded: bool,
    /// Lazy-load flags: most segments never scroll or wrap, so the margin/scroll fields are
    /// only read when a CR, LF or boundary actually needs them (see the `ensure_*` helpers).
    margins_loaded: bool,
    autowrap_loaded: bool,
    buf_dims_loaded: bool,
    counters_loaded: bool,
    /// Cached `mCurrentDecSetFlags` (autowrap/origin bits taken from it).
    dec_flags: i32,
    dec_flags_loaded: bool,
    /// Cursor row/col + pending-wrap flag loaded (bulk sync, a strict
    /// applier load, or a resync). Writer/inline mirror moves keep it true.
    cursor_loaded: bool,
    /// Mirror cursor row/col/about changed in Rust and not yet written to Java.
    cursor_dirty: bool,
    /// Mirror SGR style fields changed in Rust and not yet written to Java.
    style_dirty: bool,
    /// Last printable byte written by the Rust writer since the last sync-out
    /// (Java's `mLastEmittedCodePoint` mirror for REP), written by `sync_out`.
    last_emitted: i32,
    last_emitted_dirty: bool,
    /// A Java delegation happened since the mirror was loaded: the next
    /// mirror need must bulk-resync from Java before use (ADR-016).
    needs_resync: bool,
    /// Sticky bail (ADR-017): a resync reported Java in-sequence while the
    /// walk believed grounded, so mirror trust is abandoned for the rest
    /// of the chunk — no further native candidates, direct runs or inline
    /// breaks; everything delegates through the pending region exactly
    /// once. Set inside `resync_mirror` itself so no call site can discard
    /// a `Some(false)` verdict; never cleared within a chunk.
    bail_to_delegation: bool,
}

/// Entry read: only the fields every run needs. Margin, autowrap, buffer-dimension and
/// scroll-counter fields are loaded lazily by the `ensure_*` helpers when a CR, LF, boundary
/// or scroll actually needs them, so a plain text segment costs the same reads as before.
/// The chunk-scoped mirror context (ADR-016): one scalar [`RunState`], one
/// buffered single-row cache, and the screen/lines local refs obtained once
/// per chunk. The owner deletes the refs in [`ChunkCtx::cleanup`] on every
/// return path (the `nativeAppend` wrapper around its inner function).
struct ChunkCtx<'local> {
    st: RunState,
    cache: RowCache<'local>,
    screen: JObject<'local>,
    lines: JObjectArray<'local>,
}

impl<'local> ChunkCtx<'local> {
    fn cleanup(mut self, env: &JNIEnv) {
        self.cache.invalidate(env);
        let _ = env.delete_local_ref(self.lines);
        let _ = env.delete_local_ref(self.screen);
    }
}

/// Fetches the screen and its lines array once; on failure the caller clears
/// the pending exception and falls back before anything was applied.
fn fetch_screen_lines<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject<'local>,
    ids: &Ids,
) -> Option<(JObject<'local>, JObjectArray<'local>)> {
    let screen = get_o(env, emu, ids.screen)?;
    match get_o(env, &screen, ids.lines) {
        Some(lines_obj) => Some((screen, JObjectArray::from(lines_obj))),
        None => {
            let _ = env.delete_local_ref(screen);
            None
        }
    }
}

/// Writes the buffered row's vecs back to Java once, when dirty. No-op when
/// clean. Returns false (exception left pending, vecs still dirty) on a
/// failed region write.
fn sync_out_row(env: &mut JNIEnv, cache: &mut RowCache) -> bool {
    if !cache.dirty {
        return true;
    }
    let (Some(text), Some(styles)) = (cache.text.as_ref(), cache.style_arr.as_ref()) else {
        return false;
    };
    let (first, last) = (cache.dirty_first, cache.dirty_last);
    if first > last || last > cache.text_buf.len() || last > cache.style_buf.len() {
        return false;
    }
    if env
        .set_char_array_region(text, first as i32, &cache.text_buf[first..last])
        .is_err()
        || env
            .set_long_array_region(styles, first as i32, &cache.style_buf[first..last])
            .is_err()
    {
        return false;
    }
    cache.dirty = false;
    cache.dirty_first = 0;
    cache.dirty_last = 0;
    true
}

/// Pushes every dirty mirror group to Java: the buffered row, cursor
/// row/col/about, last-emitted, SGR style and the scroll fields. Runs
/// before any Java call that can observe terminal state and at chunk end.
/// With an exception pending it does nothing (the caller propagates it),
/// exactly as the pre-mirror code exited its exception paths.
fn sync_out(env: &mut JNIEnv, emu: &JObject, ids: &Ids, ctx: &mut ChunkCtx) {
    if env.exception_check().unwrap_or(true) {
        return;
    }
    if !sync_out_row(env, &mut ctx.cache) {
        return;
    }
    let st = &mut ctx.st;
    if st.cursor_dirty {
        set_i(env, emu, ids.cursor_row, st.row);
        set_i(env, emu, ids.cursor_col, st.col);
        set_z(env, emu, ids.about, st.about);
        st.cursor_dirty = false;
    }
    if st.last_emitted_dirty {
        set_i(env, emu, ids.last_emitted, st.last_emitted);
        st.last_emitted_dirty = false;
    }
    if st.style_dirty {
        set_i(env, emu, ids.fore_color, st.fore);
        set_i(env, emu, ids.back_color, st.back);
        set_i(env, emu, ids.underline_color, st.underline);
        set_i(env, emu, ids.effect, st.effect);
        st.style_dirty = false;
    }
    if st.scroll_dirty {
        let (sc, fr, at) = (st.scroll_counter, st.first_row, st.active_transcript);
        set_i(env, emu, ids.scroll_counter, sc);
        set_i(env, &ctx.screen, ids.first_row, fr);
        set_i(env, &ctx.screen, ids.active_transcript, at);
        st.scroll_dirty = false;
    }
}

/// Marks every scalar mirror group unloaded and the mirror needing a bulk
/// resync. Callers sync out first (dirty flags are cleared here because a
/// sync-out just wrote them, or the values are being discarded wholesale).
fn invalidate_all_scalars(st: &mut RunState) {
    st.cursor_loaded = false;
    st.margins_loaded = false;
    st.autowrap_loaded = false;
    st.dec_flags_loaded = false;
    st.buf_dims_loaded = false;
    st.counters_loaded = false;
    st.style_loaded = false;
    st.mode_guards_loaded = false;
    st.cursor_dirty = false;
    st.style_dirty = false;
    st.last_emitted_dirty = false;
    st.scroll_dirty = false;
    st.needs_resync = true;
    // `bail_to_delegation` deliberately survives invalidation: it is a
    // sticky per-chunk verdict (ADR-017), cleared only by the next chunk's
    // fresh context.
}

/// Full invalidation after a Java delegation at dispatch level: the row
/// cache (Java wrote rows) and every scalar group, lazily bulk-resynced on
/// the next mirror need.
fn invalidate_after_delegate(env: &JNIEnv, ctx: &mut ChunkCtx) {
    ctx.cache.invalidate(env);
    invalidate_all_scalars(&mut ctx.st);
}

/// Loads every mandatory mirror group atomically: all fields are read into
/// locals first, and only assigned (with loaded flags) when every read
/// succeeded. On failure the pending exception is cleared, nothing is
/// assigned, and `needs_resync` stays set for the next attempt.
fn load_all_groups(env: &mut JNIEnv, emu: &JObject, ids: &Ids, ctx: &mut ChunkCtx) -> bool {
    let screen = &ctx.screen;
    let locals = (
        get_i(env, emu, ids.cursor_row),
        get_i(env, emu, ids.cursor_col),
        get_z(env, emu, ids.about),
        get_i(env, emu, ids.left),
        get_i(env, emu, ids.right),
        get_i(env, emu, ids.top),
        get_i(env, emu, ids.bottom),
        get_i(env, emu, ids.emu_rows),
        get_i(env, emu, ids.emu_cols),
        get_i(env, emu, ids.dec_flags),
        get_i(env, screen, ids.total_rows),
        get_i(env, screen, ids.buf_rows),
        get_i(env, screen, ids.buf_cols),
        get_i(env, screen, ids.first_row),
        get_i(env, emu, ids.scroll_counter),
        get_i(env, screen, ids.active_transcript),
        get_i(env, emu, ids.fore_color),
        get_i(env, emu, ids.back_color),
        get_i(env, emu, ids.underline_color),
        get_i(env, emu, ids.effect),
    );
    // Check each element explicitly (the tuple reads above already happened).
    let ok = locals.0.is_some()
        && locals.1.is_some()
        && locals.2.is_some()
        && locals.3.is_some()
        && locals.4.is_some()
        && locals.5.is_some()
        && locals.6.is_some()
        && locals.7.is_some()
        && locals.8.is_some()
        && locals.9.is_some()
        && locals.10.is_some()
        && locals.11.is_some()
        && locals.12.is_some()
        && locals.13.is_some()
        && locals.14.is_some()
        && locals.15.is_some()
        && locals.16.is_some()
        && locals.17.is_some()
        && locals.18.is_some()
        && locals.19.is_some();
    if !ok {
        clear_pending_exception(env);
        return false;
    }
    let st = &mut ctx.st;
    st.row = locals.0.unwrap();
    st.col = locals.1.unwrap();
    st.about = locals.2.unwrap();
    st.cursor_loaded = true;
    st.left = locals.3.unwrap();
    st.right = locals.4.unwrap();
    st.top = locals.5.unwrap();
    st.bottom = locals.6.unwrap();
    st.emu_rows = locals.7.unwrap();
    st.emu_cols = locals.8.unwrap();
    st.margins_loaded = true;
    st.dec_flags = locals.9.unwrap();
    st.autowrap = st.dec_flags & DECSET_BIT_AUTOWRAP != 0;
    st.dec_flags_loaded = true;
    st.autowrap_loaded = true;
    st.total_rows = locals.10.unwrap();
    st.buf_rows = locals.11.unwrap();
    st.buf_cols = locals.12.unwrap();
    st.buf_dims_loaded = true;
    st.first_row = locals.13.unwrap();
    st.scroll_counter = locals.14.unwrap();
    st.active_transcript = locals.15.unwrap();
    st.counters_loaded = true;
    st.fore = locals.16.unwrap();
    st.back = locals.17.unwrap();
    st.underline = locals.18.unwrap();
    st.effect = locals.19.unwrap();
    st.style_loaded = true;
    // Mode guards are optional fields: load them when present, ignore
    // failures (the direct-run guard then delegates, as before).
    if let (Some(g0id), Some(g1id), Some(insid)) = (
        ids.use_line_drawing_g0,
        ids.use_line_drawing_g1,
        ids.insert_mode,
    ) {
        if let (Some(g0), Some(g1), Some(ins)) = (
            get_z(env, emu, g0id),
            get_z(env, emu, g1id),
            get_z(env, emu, insid),
        ) {
            st.line_drawing_g0 = g0;
            st.line_drawing_g1 = g1;
            st.insert_mode = ins;
            st.mode_guards_loaded = true;
        } else {
            clear_pending_exception(env);
        }
    }
    true
}

/// Bulk-syncs the mirror at chunk entry: loads every group, or leaves
/// `needs_resync` set so the first need retries and strict appliers
/// delegate on failure.
fn bulk_load(env: &mut JNIEnv, emu: &JObject, ids: &Ids, ctx: &mut ChunkCtx) {
    ctx.st.needs_resync = !load_all_groups(env, emu, ids, ctx);
}

/// Syncs out any dirty mirror updates, then bulk-reloads from Java,
/// returning whether Java is grounded (escape state none, no UTF-8
/// pending). `None` on a failed load (exception cleared, `needs_resync`
/// stays set). A `Some(false)` verdict sets the sticky
/// `bail_to_delegation` flag (ADR-017) before returning — callers must
/// still stop native application themselves, but they can no longer lose
/// the verdict by checking only `is_none()`. Syncing first preserves
/// Rust-applied updates that precede the reload; after a delegation they
/// were already synced, so this is a no-op then.
fn resync_mirror<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject<'local>,
    ids: &Ids,
    ctx: &mut ChunkCtx<'local>,
) -> Option<bool> {
    sync_out(env, emu, ids, ctx);
    // A delegation may have switched the active buffer (alternate-screen
    // DECSET sequences run in Java): re-fetch the screen/lines refs before
    // reloading anything screen-based, or the writer would keep writing
    // the old buffer's rows. The old refs are read out and deleted only
    // after the new ones are in hand (JObject has no Drop; the bit copy is
    // the ownership move, and the old handles are deleted exactly once).
    match fetch_screen_lines(env, emu, ids) {
        Some((new_screen, new_lines)) => {
            let screen_changed = new_screen.as_raw() != ctx.screen.as_raw();
            // SAFETY: JObject/JObjectArray are transparent raw handles with
            // no Drop; reading a field's bits out and immediately assigning
            // the replacement preserves exactly-one-owner for both handles.
            let (old_screen, old_lines) =
                unsafe { (std::ptr::read(&ctx.screen), std::ptr::read(&ctx.lines)) };
            ctx.screen = new_screen;
            ctx.lines = new_lines;
            if screen_changed {
                ctx.cache.invalidate(env);
            }
            let _ = env.delete_local_ref(old_lines);
            let _ = env.delete_local_ref(old_screen);
        }
        None => {
            clear_pending_exception(env);
            ctx.st.needs_resync = true;
            return None;
        }
    }
    let grounded = match (
        get_i(env, emu, ids.escape_state),
        get_b(env, emu, ids.utf8_to_follow),
    ) {
        (Some(s), Some(u)) => s == 0 && u == 0,
        _ => {
            clear_pending_exception(env);
            ctx.st.needs_resync = true;
            return None;
        }
    };
    if !load_all_groups(env, emu, ids, ctx) {
        ctx.st.needs_resync = true;
        return None;
    }
    ctx.st.needs_resync = false;
    if !grounded {
        // Sticky bail (ADR-017): Java is in-sequence at a point where the
        // walk/dispatch may believe grounded (the parser does not track
        // Java's 16384-char control-args overflow, after which payload
        // bytes can re-enter a sequence in Java while the walk still
        // treats them as string payload). Setting the flag here, inside
        // the resync, makes the verdict impossible to discard at any
        // call site: every later mirror consumer checks it and delegates.
        ctx.st.bail_to_delegation = true;
    }
    Some(grounded)
}

fn ensure_margins(env: &mut JNIEnv, emu: &JObject, ids: &Ids, st: &mut RunState) {
    if st.margins_loaded {
        return;
    }
    st.left = get_i(env, emu, ids.left).unwrap_or(st.left);
    st.right = get_i(env, emu, ids.right).unwrap_or(st.right);
    st.top = get_i(env, emu, ids.top).unwrap_or(st.top);
    st.bottom = get_i(env, emu, ids.bottom).unwrap_or(st.bottom);
    st.emu_rows = get_i(env, emu, ids.emu_rows).unwrap_or(st.emu_rows);
    st.emu_cols = get_i(env, emu, ids.emu_cols).unwrap_or(st.emu_cols);
    st.margins_loaded = true;
}

fn ensure_autowrap(env: &mut JNIEnv, emu: &JObject, ids: &Ids, st: &mut RunState) {
    if st.autowrap_loaded {
        return;
    }
    if let Some(f) = get_i(env, emu, ids.dec_flags) {
        st.dec_flags = f;
        st.autowrap = f & DECSET_BIT_AUTOWRAP != 0;
    }
    st.autowrap_loaded = true;
    st.dec_flags_loaded = true;
}

/// Strictly loads the cursor/margin/dec group apply_cursor needs (atomically:
/// any failed read assigns nothing and returns false, with the exception
/// cleared so the caller can delegate the candidate whole).
fn ensure_cursor_group_strict(
    env: &mut JNIEnv,
    emu: &JObject,
    ids: &Ids,
    st: &mut RunState,
) -> bool {
    if st.cursor_loaded && st.margins_loaded && st.dec_flags_loaded {
        return true;
    }
    let locals = (
        get_i(env, emu, ids.cursor_row),
        get_i(env, emu, ids.cursor_col),
        get_z(env, emu, ids.about),
        get_i(env, emu, ids.left),
        get_i(env, emu, ids.right),
        get_i(env, emu, ids.top),
        get_i(env, emu, ids.bottom),
        get_i(env, emu, ids.emu_rows),
        get_i(env, emu, ids.emu_cols),
        get_i(env, emu, ids.dec_flags),
    );
    if locals.0.is_none()
        || locals.1.is_none()
        || locals.2.is_none()
        || locals.3.is_none()
        || locals.4.is_none()
        || locals.5.is_none()
        || locals.6.is_none()
        || locals.7.is_none()
        || locals.8.is_none()
        || locals.9.is_none()
    {
        clear_pending_exception(env);
        return false;
    }
    st.row = locals.0.unwrap();
    st.col = locals.1.unwrap();
    st.about = locals.2.unwrap();
    st.cursor_loaded = true;
    st.left = locals.3.unwrap();
    st.right = locals.4.unwrap();
    st.top = locals.5.unwrap();
    st.bottom = locals.6.unwrap();
    st.emu_rows = locals.7.unwrap();
    st.emu_cols = locals.8.unwrap();
    st.margins_loaded = true;
    st.dec_flags = locals.9.unwrap();
    st.autowrap = st.dec_flags & DECSET_BIT_AUTOWRAP != 0;
    st.dec_flags_loaded = true;
    st.autowrap_loaded = true;
    true
}

/// Strictly loads the buffer-dimension group (total/rows/cols).
fn ensure_buf_dims_strict(
    env: &mut JNIEnv,
    screen: &JObject,
    ids: &Ids,
    st: &mut RunState,
) -> bool {
    if st.buf_dims_loaded {
        return true;
    }
    let locals = (
        get_i(env, screen, ids.total_rows),
        get_i(env, screen, ids.buf_rows),
        get_i(env, screen, ids.buf_cols),
    );
    if locals.0.is_none() || locals.1.is_none() || locals.2.is_none() {
        clear_pending_exception(env);
        return false;
    }
    // buf_dims_loaded is set here; total_rows rides with this group.
    st.total_rows = locals.0.unwrap();
    st.buf_rows = locals.1.unwrap();
    st.buf_cols = locals.2.unwrap();
    st.buf_dims_loaded = true;
    true
}

fn ensure_buf_dims(env: &mut JNIEnv, screen: &JObject, ids: &Ids, st: &mut RunState) {
    if st.buf_dims_loaded {
        return;
    }
    st.total_rows = get_i(env, screen, ids.total_rows).unwrap_or(st.total_rows);
    st.buf_rows = get_i(env, screen, ids.buf_rows).unwrap_or(st.buf_rows);
    st.buf_cols = get_i(env, screen, ids.buf_cols).unwrap_or(st.buf_cols);
    st.buf_dims_loaded = true;
}

/// Strictly loads the scroll-counter group (counter, first row, transcript).
fn ensure_counters_strict(
    env: &mut JNIEnv,
    emu: &JObject,
    screen: &JObject,
    ids: &Ids,
    st: &mut RunState,
) -> bool {
    if st.counters_loaded {
        return true;
    }
    let locals = (
        get_i(env, emu, ids.scroll_counter),
        get_i(env, screen, ids.first_row),
        get_i(env, screen, ids.active_transcript),
    );
    if locals.0.is_none() || locals.1.is_none() || locals.2.is_none() {
        clear_pending_exception(env);
        return false;
    }
    st.scroll_counter = locals.0.unwrap();
    st.first_row = locals.1.unwrap();
    st.active_transcript = locals.2.unwrap();
    st.counters_loaded = true;
    true
}

fn ensure_counters(
    env: &mut JNIEnv,
    emu: &JObject,
    screen: &JObject,
    ids: &Ids,
    st: &mut RunState,
) {
    if st.counters_loaded {
        return;
    }
    st.scroll_counter = get_i(env, emu, ids.scroll_counter).unwrap_or(st.scroll_counter);
    st.first_row = get_i(env, screen, ids.first_row).unwrap_or(st.first_row);
    st.active_transcript =
        get_i(env, screen, ids.active_transcript).unwrap_or(st.active_transcript);
    st.counters_loaded = true;
}

fn ensure_scroll_group(
    env: &mut JNIEnv,
    emu: &JObject,
    screen: &JObject,
    ids: &Ids,
    st: &mut RunState,
) {
    ensure_margins(env, emu, ids, st);
    ensure_buf_dims(env, screen, ids, st);
    ensure_counters(env, emu, screen, ids, st);
}

/// Loads the SGR style fields for native CSI application. Strict: returns
/// `false` (nothing loaded) when any field cannot be read, so the caller
/// delegates the sequence whole instead of guessing from stale defaults.
fn ensure_style(env: &mut JNIEnv, emu: &JObject, ids: &Ids, st: &mut RunState) -> bool {
    if st.style_loaded {
        return true;
    }
    let (Some(fore), Some(back), Some(underline), Some(effect)) = (
        get_i(env, emu, ids.fore_color),
        get_i(env, emu, ids.back_color),
        get_i(env, emu, ids.underline_color),
        get_i(env, emu, ids.effect),
    ) else {
        return false;
    };
    st.fore = fore;
    st.back = back;
    st.underline = underline;
    st.effect = effect;
    st.style_loaded = true;
    true
}

/// Applies one cursor-motion CSI (CUU/CUD/CUF/CUB/CUP/HVP/CHA/VPA) exactly as
/// `doCsi` + `setCursorRow`/`setCursorCol`/`setCursorPosition` would: same
/// clamping formulas (origin-mode margins for CUP/HVP, plain rows/columns for
/// CHA/VPA), same pending-wrap clear. The cursor group is loaded strictly
/// (resyncing first when a delegation intervened), so a failed load returns
/// `false` (delegate whole) with nothing mutated in Java; on success only
/// the mirror moves (dirty), written back by the next `sync_out`.
fn apply_cursor<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject<'local>,
    ids: &Ids,
    ctx: &mut ChunkCtx<'local>,
    op: &parser::CsiOp,
) -> bool {
    if ctx.st.bail_to_delegation {
        return false;
    }
    if ctx.st.needs_resync && resync_mirror(env, emu, ids, ctx).is_none() {
        return false;
    }
    if ctx.st.bail_to_delegation {
        return false;
    }
    if !ensure_cursor_group_strict(env, emu, ids, &mut ctx.st) {
        return false;
    }
    let st = &ctx.st;
    let (row, col) = (st.row as i64, st.col as i64);
    let (rows, cols) = (st.emu_rows as i64, st.emu_cols as i64);
    let (left, right, top, bottom) = (
        st.left as i64,
        st.right as i64,
        st.top as i64,
        st.bottom as i64,
    );
    let flags = st.dec_flags;
    if rows <= 0 || cols <= 0 {
        return false;
    }
    // (new_row, new_col, write_row, write_col) per Java's setter each op uses.
    let (new_row, new_col, write_row, write_col) = match op {
        parser::CsiOp::CursorUp(n) => (0.max(row - *n as i64), col, true, false),
        parser::CsiOp::CursorDown(n) => ((row + *n as i64).min(rows - 1), col, true, false),
        parser::CsiOp::CursorForward(n) => (row, (col + *n as i64).min(right - 1), false, true),
        parser::CsiOp::CursorBack(n) => (row, (col - *n as i64).max(left), false, true),
        parser::CsiOp::CursorPosition(ra, ca) => {
            // (ra, ca) are the 0-based targets: Java's setCursorPosition(x=ca, y=ra).
            let origin = flags & DECSET_BIT_ORIGIN_MODE != 0;
            let (eff_top, eff_bottom, eff_left, eff_right) = if origin {
                (top, bottom, left, right)
            } else {
                (0, rows, 0, cols)
            };
            match (*ra, *ca) {
                (parser::CURSOR_KEEP, parser::CURSOR_KEEP) => return false,
                // CHA: setCursorCol(min(max(1, arg), mColumns) - 1) with arg-1 == ca.
                (parser::CURSOR_KEEP, ca) => (row, (ca as i64).min(cols - 1).max(0), false, true),
                // VPA: setCursorRow(min(max(1, arg), mRows) - 1) with arg-1 == ra.
                (ra, parser::CURSOR_KEEP) => ((ra as i64).min(rows - 1).max(0), col, true, false),
                (ra, ca) => {
                    // setCursorPosition(ca, ra), then setCursorRowCol's clamp.
                    let (ra, ca) = (ra as i64, ca as i64);
                    let new_row = eff_top
                        .max((eff_top + ra).min(eff_bottom - 1))
                        .clamp(0, rows - 1);
                    let new_col = eff_left
                        .max((eff_left + ca).min(eff_right - 1))
                        .clamp(0, cols - 1);
                    (new_row, new_col, true, true)
                }
            }
        }
        _ => return false,
    };
    let st = &mut ctx.st;
    if write_row {
        st.row = new_row as i32;
    }
    if write_col {
        st.col = new_col as i32;
    }
    st.about = false;
    st.cursor_dirty = true;
    true
}

/// Applies one erase CSI (ED/EL) exactly as `doCsi` + `blockClear` would:
/// `mScreen.blockSet(..., ' ', getStyle())` per rectangle (Java allocates rows
/// and clears line-wrap flags itself), then the pending-wrap clear. All
/// rectangles are validated against the buffer dimensions before the first
/// call, so an out-of-range cursor delegates instead of throwing mid-erase;
/// a failed `blockSet` call clears its exception and returns `false`, which
/// re-delegates the (idempotent) erase whole. The dirty mirror is synced out
/// before the Java calls (they read the style/cursor fields in Java's own
/// `doCsi` form). Afterwards only the row cache is invalidated: verified in
/// `TerminalBuffer.blockSet`/`setChar` — it writes row text/style/line-wrap
/// (allocating rows), and neither moves the emulator cursor nor changes its
/// style/margin fields, so those mirrors stay valid. ED3's `clearTranscript`
/// additionally zeroes the main buffer's transcript counter (and nulls its
/// rows), so it conservatively invalidates the counters group and marks the
/// mirror for resync; the pending-wrap clear then rides the next sync-out.
fn apply_erase<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject<'local>,
    ids: &Ids,
    ctx: &mut ChunkCtx<'local>,
    display: bool,
    arg: i32,
) -> bool {
    if ctx.st.bail_to_delegation {
        return false;
    }
    if ctx.st.needs_resync && resync_mirror(env, emu, ids, ctx).is_none() {
        return false;
    }
    if ctx.st.bail_to_delegation {
        return false;
    }
    if display && arg == 3 {
        // ED 3: delete the scrollback transcript off the main buffer.
        let Some(main) = get_o(env, emu, ids.main_buffer) else {
            clear_pending_exception(env);
            return false;
        };
        sync_out(env, emu, ids, ctx);
        // SAFETY: `ids.clear_transcript` is TerminalBuffer.clearTranscript()V.
        let r = unsafe {
            env.call_method_unchecked(
                &main,
                ids.clear_transcript,
                ReturnType::Primitive(Primitive::Void),
                &[],
            )
        };
        let _ = env.delete_local_ref(main);
        if r.is_err() {
            let _ = env.exception_clear();
            ctx.cache.invalidate(env);
            ctx.st.counters_loaded = false;
            ctx.st.needs_resync = true;
            return false;
        }
        ctx.cache.invalidate(env);
        ctx.st.counters_loaded = false;
        ctx.st.about = false;
        ctx.st.cursor_dirty = true;
        ctx.st.needs_resync = true;
        return true;
    }
    if arg < 0 || (!display && arg > 2) || (display && arg > 3) {
        return false; // Java: unknownSequence, no state change (delegate).
    }
    if !ensure_style(env, emu, ids, &mut ctx.st) {
        clear_pending_exception(env);
        return false;
    }
    if !ensure_cursor_group_strict(env, emu, ids, &mut ctx.st) {
        return false;
    }
    if !ensure_buf_dims_strict(env, &ctx.screen, ids, &mut ctx.st) {
        return false;
    }
    let (row, col, rows, cols) = (
        ctx.st.row as i64,
        ctx.st.col as i64,
        ctx.st.emu_rows as i64,
        ctx.st.emu_cols as i64,
    );
    let (buf_rows, buf_cols) = (ctx.st.buf_rows as i64, ctx.st.buf_cols as i64);
    if rows <= 0 || cols <= 0 {
        return false;
    }
    // Rectangles (sx, sy, w, h) per doCsi's blockClear calls.
    let rects: &[(i64, i64, i64, i64)] = match (display, arg) {
        (true, 0) => &[
            (col, row, cols - col, 1),
            (0, row + 1, cols, rows - (row + 1)),
        ],
        (true, 1) => &[(0, 0, cols, row), (0, row, col + 1, 1)],
        (true, 2) => &[(0, 0, cols, rows)],
        (false, 0) => &[(col, row, cols - col, 1)],
        (false, 1) => &[(0, row, col + 1, 1)],
        (false, 2) => &[(0, row, cols, 1)],
        _ => unreachable!("arg range checked above"),
    };
    let valid = rects.iter().all(|&(sx, sy, w, h)| {
        sx >= 0 && sy >= 0 && w >= 0 && h >= 0 && sx + w <= buf_cols && sy + h <= buf_rows
    });
    if !valid {
        return false;
    }
    let style = parser::encode_style(ctx.st.fore, ctx.st.back, ctx.st.effect);
    sync_out(env, emu, ids, ctx);
    let mut ok = true;
    for &(sx, sy, w, h) in rects {
        if w == 0 || h == 0 {
            continue; // blockSet over an empty rect changes nothing in Java.
        }
        // SAFETY: `ids.block_set` is TerminalBuffer.blockSet(IIIIIJ)V; the
        // rect was validated above, `val`/`style` are a blank cell.
        let r = unsafe {
            env.call_method_unchecked(
                &ctx.screen,
                ids.block_set,
                ReturnType::Primitive(Primitive::Void),
                &[
                    JValue::Int(sx as i32).as_jni(),
                    JValue::Int(sy as i32).as_jni(),
                    JValue::Int(w as i32).as_jni(),
                    JValue::Int(h as i32).as_jni(),
                    JValue::Int(b' ' as i32).as_jni(),
                    JValue::Long(style).as_jni(),
                ],
            )
        };
        if r.is_err() {
            let _ = env.exception_clear();
            ok = false;
            break;
        }
    }
    // Java wrote rows (possibly a prefix of the rects on failure): the
    // buffered row can no longer be trusted either way.
    ctx.cache.invalidate(env);
    if !ok {
        return false;
    }
    ctx.st.about = false;
    ctx.st.cursor_dirty = true;
    true
}

/// Applies one semicolon-form SGR CSI: computes the new style fields with the
/// pure `selectGraphicRendition` mirror and records them in the mirror
/// (dirty), so the next delegated run's `getStyle()` (and any erase) sees
/// them after the next `sync_out`. `false` (delegate) when the current
/// fields cannot be loaded.
fn apply_sgr_csi<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject<'local>,
    ids: &Ids,
    ctx: &mut ChunkCtx<'local>,
    params: &[i32],
) -> bool {
    if ctx.st.bail_to_delegation {
        return false;
    }
    if ctx.st.needs_resync && resync_mirror(env, emu, ids, ctx).is_none() {
        return false;
    }
    if ctx.st.bail_to_delegation {
        return false;
    }
    if !ensure_style(env, emu, ids, &mut ctx.st) {
        clear_pending_exception(env);
        return false;
    }
    let mut state = parser::SgrState {
        fore: ctx.st.fore,
        back: ctx.st.back,
        underline: ctx.st.underline,
        effect: ctx.st.effect,
    };
    parser::apply_sgr(params, &mut state);
    if state.fore != ctx.st.fore
        || state.back != ctx.st.back
        || state.underline != ctx.st.underline
        || state.effect != ctx.st.effect
    {
        ctx.st.fore = state.fore;
        ctx.st.back = state.back;
        ctx.st.underline = state.underline;
        ctx.st.effect = state.effect;
        ctx.st.style_dirty = true;
    }
    true
}

/// Applies one completed in-chunk CSI in the mirror (Java delegations, for
/// erase, sync out first and invalidate the row cache). Returns `false` for
/// anything not reproduced exactly (the caller then delegates the whole
/// byte range to Java and resyncs).
fn apply_csi<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject<'local>,
    ids: &Ids,
    ctx: &mut ChunkCtx<'local>,
    op: parser::CsiOp,
) -> bool {
    match op {
        parser::CsiOp::EraseInDisplay(arg) => apply_erase(env, emu, ids, ctx, true, arg),
        parser::CsiOp::EraseInLine(arg) => apply_erase(env, emu, ids, ctx, false, arg),
        parser::CsiOp::Sgr(params) => apply_sgr_csi(env, emu, ids, ctx, &params),
        cursor => apply_cursor(env, emu, ids, ctx, &cursor),
    }
}

/// One completed CSI found inside the chunk by the parser walk: byte range
/// `[start, end)`, its decoded op (`None` = delegate whole), and the
/// sub-parameter mask (only SGR consults it; see `nativeAppend`).
struct CsiCandidate {
    start: usize,
    end: usize,
    op: Option<parser::CsiOp>,
    subparam_mask: u32,
    /// Walk was grounded (ESC_NONE and no UTF-8 pending) immediately before
    /// the anchoring ESC. See the grounded-trust argument in ADR-016.
    grounded_at_start: bool,
}

/// Test-only projection of [`scan_chunk`]: the unit tests pin the separate
/// CSI-finder walk's exact output (completed in-chunk CSI sequences only;
/// started-before and spanning sequences are never candidates, and an ESC
/// restart re-anchors at the new ESC).
#[cfg(test)]
fn find_csi_candidates(
    data: &[u8],
    java_state: u8,
    utf8_to_follow: u8,
    dcs_esc_pending: bool,
) -> Vec<CsiCandidate> {
    scan_chunk(data, java_state, utf8_to_follow, dcs_esc_pending).1
}

/// Which string sequence a [`StringCandidate`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StringKind {
    Osc,
    Dcs,
    Apc,
}

/// One completed OSC/DCS/APC string sequence found inside the chunk by the
/// parser walk: byte range `[start, end)` from the anchoring ESC through the
/// terminator, `payload_start` just after the two-byte introducer, and
/// whether the sequence is guarded (OSC `1337;`, sixel DCS, or spanned by a
/// guard active at its anchor). Guarded candidates are located so dispatch
/// can delegate them whole with the guard state visible; only unguarded
/// candidates may be batch-applied through the Java payload entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StringCandidate {
    start: usize,
    end: usize,
    payload_start: usize,
    kind: StringKind,
    guarded: bool,
    grounded_at_start: bool,
}

/// Test-only projection of [`scan_chunk`]: the unit tests pin the separate
/// string-finder walk's exact output (completed in-chunk string sequences
/// only; started-before and spanning sequences are never candidates, and an
/// ESC restart re-anchors at the new ESC).
#[cfg(test)]
fn find_string_candidates(
    data: &[u8],
    java_state: u8,
    utf8_to_follow: u8,
    dcs_esc_pending: bool,
) -> Vec<StringCandidate> {
    scan_chunk(data, java_state, utf8_to_follow, dcs_esc_pending).2
}

/// Applies one completed, unguarded, in-chunk string sequence (payload bytes
/// plus terminator, `ESC ]`/`ESC P`/`ESC _` already consumed by the scanner)
/// through its single Java payload entry. `Ok(true)` = applied; `Ok(false)`
/// = the entry is unavailable, so the caller delegates the range whole and
/// resyncs. Failure kinds follow [`CopyFail`]: `PreCall` (allocation /
/// set-region before Java ran) may fall back only if nothing was applied;
/// `CallFailed` (Java may be part-way through the entry) must never replay.
fn apply_string_sequence(
    env: &mut JNIEnv,
    emu: &JObject,
    ids: &Ids,
    ctx: &mut ChunkCtx,
    kind: StringKind,
    bytes: &[u8],
) -> Result<bool, CopyFail> {
    let method = match kind {
        StringKind::Osc => ids.osc_payload,
        StringKind::Dcs => ids.dcs_payload,
        StringKind::Apc => ids.apc_payload,
    };
    let Some(method) = method else {
        return Ok(false);
    };
    let Ok(arr) = env.new_byte_array(bytes.len() as i32) else {
        return Err(CopyFail::PreCall);
    };
    // SAFETY: `i8` and `u8` have the same size and alignment, and
    // `set_byte_array_region` only reads the slice (reinterpreting each byte
    // as the signed Java byte, exactly the old `*b as i8` collect produced).
    let jbytes: &[i8] =
        unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const i8, bytes.len()) };
    if env.set_byte_array_region(&arr, 0, jbytes).is_err() {
        let _ = env.delete_local_ref(arr);
        return Err(CopyFail::PreCall);
    }
    // The payload entry runs Java's handlers, which read the emulator
    // fields: sync the mirror out first.
    sync_out(env, emu, ids, ctx);
    // SAFETY: the payload methods are applyOscPayload/applyDcsPayload/
    // applyApcPayload(byte[], int, int) of this class, and the arguments
    // match (offset 0, length = the copied payload+terminator length).
    let r = unsafe {
        env.call_method_unchecked(
            emu,
            method,
            ReturnType::Primitive(Primitive::Void),
            &[
                JValue::Object(&arr).as_jni(),
                JValue::Int(0).as_jni(),
                JValue::Int(bytes.len() as i32).as_jni(),
            ],
        )
    };
    let _ = env.delete_local_ref(arr);
    r.map(|_| true).map_err(|_| CopyFail::CallFailed)
}

/// How delegating one byte range through `applySegments` failed. The two
/// kinds must never be conflated: a pre-call failure applied nothing, while a
/// call failure may already have processed a prefix of the segment before
/// Java threw — replaying the chunk after the latter would double-apply it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyFail {
    /// Byte-array allocation / set-region failed before Java ran anything.
    PreCall,
    /// The `applySegments` invocation itself errored (Java may be part-way).
    CallFailed,
}

/// What `nativeAppend` does after a delegation copy fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DelegateFailAction {
    /// Nothing was applied yet: return 0 so Java's byte loop owns the whole
    /// chunk exactly once (any pending exception is cleared first).
    FallBackToJavaLoop,
    /// Something may already be applied: return 1 (handled here) and never
    /// replay, exactly as the pre-change code treated a call error. Any
    /// pending Java exception is left to propagate, also as before.
    StopHandled,
}

/// Maps a copy failure to the `nativeAppend` action: whole-chunk fallback is
/// only safe for a pre-call failure before anything was applied.
fn delegate_fail_action(fail: CopyFail, started: bool) -> DelegateFailAction {
    match fail {
        CopyFail::CallFailed => DelegateFailAction::StopHandled,
        CopyFail::PreCall if !started => DelegateFailAction::FallBackToJavaLoop,
        CopyFail::PreCall => DelegateFailAction::StopHandled,
    }
}

/// The `nativeAppend` return value for a failed delegation copy.
///
/// Decision (ADR-016): on a started PreCall path the pending allocation
/// exception is cleared and the dirty mirror is synced out before
/// returning 1 — the applied prefix must reach Java, because returning 1
/// tells the caller the chunk was handled and it will not be replayed;
/// discarding the mirror would silently lose the Rust-applied prefix.
/// The PreCall failure applied nothing in Java, so at-most-once is kept.
/// A CallFailed path keeps its exception pending and skips the sync-out
/// (Java may be part-way through the call; `sync_out` refuses to run with
/// an exception pending anyway).
fn delegate_fail_return(
    env: &mut JNIEnv,
    emu: &JObject,
    ids: &Ids,
    ctx: &mut ChunkCtx,
    fail: CopyFail,
    started: bool,
) -> jboolean {
    match delegate_fail_action(fail, started) {
        DelegateFailAction::FallBackToJavaLoop => {
            let _ = env.exception_clear();
            0
        }
        DelegateFailAction::StopHandled => {
            if fail == CopyFail::PreCall {
                let _ = env.exception_clear();
                sync_out(env, emu, ids, ctx);
            }
            1
        }
    }
}

/// A contiguous byte region of the current chunk accumulated for one batched
/// `applySegments` flush: `segs` (signed lengths, partitioning
/// `data[start..end]`) are delegated ranges not yet sent to Java. Appends must
/// be contiguous with the region (the dispatch walks the chunk in order, and
/// every native application is preceded by a flush, so a fresh region always
/// starts after the last applied byte); the debug assertion pins that.
#[derive(Default)]
struct Pending {
    segs: Vec<i32>,
    start: usize,
    end: usize,
}

impl Pending {
    fn empty() -> Self {
        Self::default()
    }

    fn is_empty(&self) -> bool {
        self.segs.is_empty()
    }

    /// Appends one signed segment `[start, start + |seg|)` to the region.
    fn push(&mut self, start: usize, seg: i32) {
        debug_assert!(seg != 0);
        if self.segs.is_empty() {
            self.start = start;
        } else {
            debug_assert_eq!(self.end, start, "pending appends must be contiguous");
        }
        self.end = start + seg.unsigned_abs() as usize;
        self.segs.push(seg);
    }

    fn clear(&mut self) {
        self.segs.clear();
        self.start = 0;
        self.end = 0;
    }
}

/// Delegates one contiguous byte region of the original chunk buffer to Java
/// through a single `applySegments(byte[], int, int[])` call — no byte-slice
/// copy (the caller passes the original `JByteArray` unpinned and only the
/// segment plan is allocated). Failures are split by [`CopyFail`]: allocation
/// and set-region failures are pre-call (Java ran nothing); only the
/// invocation itself is a call failure.
fn apply_segments_range(
    env: &mut JNIEnv,
    emu: &JObject,
    apply_id: JMethodID,
    buffer: &JByteArray,
    offset: i32,
    segments: &[i32],
) -> Result<(), CopyFail> {
    if segments.is_empty() {
        return Ok(());
    }
    let seg_array = match env.new_int_array(segments.len() as i32) {
        Ok(a) => a,
        Err(_) => return Err(CopyFail::PreCall),
    };
    if env.set_int_array_region(&seg_array, 0, segments).is_err() {
        let _ = env.delete_local_ref(seg_array);
        return Err(CopyFail::PreCall);
    }
    // SAFETY: `apply_id` is applySegments(byte[], int, int[]) of this class, and
    // the arguments match its signature (`segments` partitions the buffer range
    // starting at `offset`).
    let r = unsafe {
        env.call_method_unchecked(
            emu,
            apply_id,
            ReturnType::Primitive(Primitive::Void),
            &[
                JValue::Object(buffer).as_jni(),
                JValue::Int(offset).as_jni(),
                JValue::Object(&seg_array).as_jni(),
            ],
        )
    };
    let _ = env.delete_local_ref(seg_array);
    // On call failure the exception stays pending and propagates exactly as
    // the pre-change code left it (return 1, at-most-once); never cleared
    // here, because Java may have applied a prefix of this region already.
    r.map(|_| ()).map_err(|_| CopyFail::CallFailed)
}

/// Flushes the accumulated delegated region to Java in one call, when non-empty.
/// The dirty mirror is synced out before the call; on success the region is
/// marked started and the whole mirror invalidated for resync (the delegated
/// bytes may have moved the cursor or changed the style/margins/rows in
/// Java). On failure nothing is cleared or marked and the caller routes
/// through [`delegate_fail_return`].
#[allow(clippy::too_many_arguments)]
fn flush_pending(
    env: &mut JNIEnv,
    emu: &JObject,
    apply_id: JMethodID,
    buffer: &JByteArray,
    ids: &Ids,
    pending: &mut Pending,
    ctx: &mut ChunkCtx,
    started: &mut bool,
) -> Result<(), CopyFail> {
    if pending.is_empty() {
        return Ok(());
    }
    if ctx.st.bail_to_delegation {
        // ADR-017: after a bail, positive pending segments must NOT go
        // through Java's applySegments positive path (it would hand them
        // to nativeRunCells, which prints them as ground text even while
        // Java sits in a phantom sequence). Flip them to negative so the
        // whole bail flush runs through Java's processByte loop, exactly
        // the pure-Java outcome for the remaining bytes.
        for s in pending.segs.iter_mut() {
            if *s > 0 {
                *s = -*s;
            }
        }
    }
    sync_out(env, emu, ids, ctx);
    apply_segments_range(
        env,
        emu,
        apply_id,
        buffer,
        pending.start as i32,
        &pending.segs,
    )?;
    pending.clear();
    *started = true;
    invalidate_after_delegate(env, ctx);
    Ok(())
}

/// Appends one delegated range `[start, start + |seg|)` to the pending region
/// instead of calling Java immediately. The dispatch is sequential, so the
/// range is contiguous by construction; a gap (which would mean a bug) first
/// flushes the region so byte order can never be corrupted silently.
#[allow(clippy::too_many_arguments)]
fn append_pending(
    env: &mut JNIEnv,
    emu: &JObject,
    apply_id: JMethodID,
    buffer: &JByteArray,
    ids: &Ids,
    pending: &mut Pending,
    ctx: &mut ChunkCtx,
    started: &mut bool,
    start: usize,
    seg: i32,
) -> Result<(), CopyFail> {
    if !pending.is_empty() && pending.end != start {
        flush_pending(env, emu, apply_id, buffer, ids, pending, ctx, started)?;
    }
    pending.push(start, seg);
    Ok(())
}

/// The guards Java's `applySegments` checks before handing a positive run to
/// `nativeRunCells`, replicated in Rust so a run can be applied directly
/// (no Java roundtrip): the current style (via the mirrored SGR fields and
/// `encode_style`, as `getStyle()` computes it) must not be a terminal
/// bitmap, line-drawing G0/G1 must be off, and insert mode must be off. Any
/// read failure (incl. a missing optional field) returns `None`, and the
/// caller delegates the run whole as a pending positive segment instead.
fn direct_run_style<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject<'local>,
    ids: &Ids,
    ctx: &mut ChunkCtx<'local>,
) -> Option<i64> {
    if ctx.st.bail_to_delegation {
        return None;
    }
    if ctx.st.needs_resync && resync_mirror(env, emu, ids, ctx).is_none() {
        return None;
    }
    if ctx.st.bail_to_delegation {
        return None;
    }
    if !ensure_style(env, emu, ids, &mut ctx.st) {
        clear_pending_exception(env);
        return None;
    }
    let style = parser::encode_style(ctx.st.fore, ctx.st.back, ctx.st.effect);
    // TextStyle.TERMINAL_BITMAP (1 << 15) in the encoded style.
    if style & (1 << 15) != 0 {
        return None;
    }
    if !ctx.st.mode_guards_loaded {
        let (Some(g0), Some(g1), Some(insert)) = (
            ids.use_line_drawing_g0.and_then(|id| get_z(env, emu, id)),
            ids.use_line_drawing_g1.and_then(|id| get_z(env, emu, id)),
            ids.insert_mode.and_then(|id| get_z(env, emu, id)),
        ) else {
            clear_pending_exception(env);
            return None;
        };
        ctx.st.line_drawing_g0 = g0;
        ctx.st.line_drawing_g1 = g1;
        ctx.st.insert_mode = insert;
        ctx.st.mode_guards_loaded = true;
    }
    if ctx.st.line_drawing_g0 || ctx.st.line_drawing_g1 || ctx.st.insert_mode {
        return None;
    }
    Some(style)
}

/// Handles one breaks-only positive segment (CR/LF/VT/FF only) inline,
/// reproducing ground-state `processCodePoint` for those bytes exactly as
/// the run writer's break handling does — CR: `setCursorCol(mLeftMargin)`;
/// LF/VT/FF: `doLinefeed` (`setCursorRow` clears the pending-wrap flag;
/// `ScrollThenRow` goes through the writer's inline scroll) — without a
/// writer entry, a screen fetch, or a Java flush. Cursor row/col, margins
/// and dec flags come from the chunk mirror (bulk-synced at chunk entry or
/// resynced after a delegation, strictly loaded on first use here); every
/// byte updates only the mirror (`cursor_dirty`), and the writes reach
/// Java at the next `sync_out` / chunk end.
///
/// Scrolls sync out the buffered row first (the scroll discards the cached
/// row) and then reuse `scroll_precheck`/`apply_scroll`. Deliberate
/// narrowing of the full sync-out rule (ADR-016): the scroll scalars are
/// not written before the precheck/clear, because those read only the
/// blank row's bitmap flag at a mirror-computed ring index and
/// `TerminalRow.clear` touches only that row; scalar fields are synced
/// before any Java call that reads them. A failed blank-row clear counts
/// the byte consumed and stops with the exception pending for the caller;
/// the dirty mirror is then discarded with the chunk (no sync-out runs
/// with an exception pending). Any failed strict load or unsafe scroll
/// stops the loop and the caller delegates the unconsumed remainder, so
/// partial takes stay byte-exact. `mLastEmittedCodePoint` is untouched:
/// Java's CR/LF handling never writes it.
///
/// Known accepted delta, shared with ADR-011 mid-run breaks in the writer:
/// the per-break `doTerminalBitmapsGC` that `applySegments` runs once per
/// call is skipped for the inlined bytes.
///
/// Returns the number of leading bytes consumed (0..=breaks.len()).
fn inline_breaks<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject<'local>,
    ids: &Ids,
    ctx: &mut ChunkCtx<'local>,
    breaks: &[u8],
) -> usize {
    if ctx.st.bail_to_delegation {
        return 0;
    }
    if ctx.st.needs_resync && resync_mirror(env, emu, ids, ctx).is_none() {
        return 0;
    }
    if ctx.st.bail_to_delegation {
        return 0;
    }
    if !ensure_cursor_group_strict(env, emu, ids, &mut ctx.st) {
        return 0;
    }
    let mut consumed = 0usize;
    for &b in breaks {
        match b {
            b'\r' => {
                // Ground-state CR: setCursorCol(mLeftMargin), clearing the wrap flag.
                ctx.st.col = ctx.st.left;
                ctx.st.about = false;
                ctx.st.cursor_dirty = true;
                consumed += 1;
            }
            b'\n' | 0x0B | 0x0C => {
                match linefeed_action(ctx.st.row, ctx.st.emu_rows, ctx.st.bottom) {
                    Linefeed::MoveRow(new_row) => {
                        ctx.st.row = new_row;
                        ctx.st.about = false;
                        ctx.st.cursor_dirty = true;
                        consumed += 1;
                    }
                    Linefeed::Nothing => {
                        // Below the region on the last row: Java does nothing.
                        consumed += 1;
                    }
                    Linefeed::ScrollThenRow(new_row) => {
                        if !ensure_style(env, emu, ids, &mut ctx.st) {
                            clear_pending_exception(env);
                            break;
                        }
                        if !ensure_buf_dims_strict(env, &ctx.screen, ids, &mut ctx.st)
                            || !ensure_counters_strict(env, emu, &ctx.screen, ids, &mut ctx.st)
                        {
                            break;
                        }
                        let style = parser::encode_style(ctx.st.fore, ctx.st.back, ctx.st.effect);
                        if !sync_out_row(env, &mut ctx.cache) {
                            break;
                        }
                        let Some((blank_obj, new_first)) =
                            scroll_precheck(env, emu, &ctx.screen, &ctx.lines, ids, &mut ctx.st)
                        else {
                            clear_pending_exception(env);
                            break;
                        };
                        let ok = apply_scroll(
                            env,
                            ids,
                            &ctx.lines,
                            &mut ctx.st,
                            &blank_obj,
                            new_first,
                            style,
                        );
                        ctx.cache.invalidate(env);
                        ctx.st.row = new_row;
                        ctx.st.about = false;
                        ctx.st.cursor_dirty = true;
                        consumed += 1;
                        if ok {
                            seed_row_cache(env, blank_obj, ids, &ctx.st, style, &mut ctx.cache);
                        } else {
                            let _ = env.delete_local_ref(blank_obj);
                            // The scroll is applied; consume this byte rather than
                            // redo it, and stop with the exception pending.
                            break;
                        }
                    }
                }
            }
            _ => break,
        }
    }
    consumed
}

/// Clears a pending exception left by a failed field/method read, so the
/// caller can fall back to delegating the byte(s) to Java untouched.
fn clear_pending_exception(env: &mut JNIEnv) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

/// The currently fetched row, chunk-persistent and buffering (ADR-016):
/// `write_cells` mutates Rust vecs with no pinning, and `sync_out_row`
/// writes back only the dirty column range with one region set per array.
/// Local refs for the row and its arrays are owned until invalidated.
struct RowCache<'local> {
    obj: Option<JObject<'local>>,
    text: Option<JCharArray<'local>>,
    style_arr: Option<JLongArray<'local>>,
    text_buf: Vec<jchar>,
    style_buf: Vec<jlong>,
    index: i32,
    dirty: bool,
    /// Dirty column range `[dirty_first, dirty_last)` written since the
    /// last sync-out; only this range is written back (ADR-016 amendment:
    /// range-tracked rows, so fetches need no array copy at all).
    dirty_first: usize,
    dirty_last: usize,
    wide: bool,
}

impl<'local> RowCache<'local> {
    fn empty() -> Self {
        Self {
            obj: None,
            text: None,
            style_arr: None,
            text_buf: Vec::new(),
            style_buf: Vec::new(),
            index: -1,
            dirty: false,
            dirty_first: 0,
            dirty_last: 0,
            wide: false,
        }
    }

    fn invalidate(&mut self, env: &JNIEnv) {
        if let Some(o) = self.obj.take() {
            let _ = env.delete_local_ref(o);
        }
        if let Some(t) = self.text.take() {
            let _ = env.delete_local_ref(t);
        }
        if let Some(s) = self.style_arr.take() {
            let _ = env.delete_local_ref(s);
        }
        self.text_buf.clear();
        self.style_buf.clear();
        self.index = -1;
        self.dirty = false;
        self.dirty_first = 0;
        self.dirty_last = 0;
        self.wide = false;
    }
}

/// Copies a row's text/style arrays into vecs (one region get each).
/// Returns false (exception left pending) on any JNI failure.
/// Copies a fetched row's text/style arrays into the vecs (one region get
/// each; ADR-016). The vecs are then a coherent snapshot: `write_cells`
/// only overwrites the cells it writes, and a range sync-out writes the
/// dirty range (gaps inside it hold the snapshot values). The width hint
/// is the buffer's column count — the row arrays' length by construction
/// (`TerminalBuffer` allocates rows at `mColumns`, resize reallocates) —
/// with the array lengths as fallback when no hint is loaded. Returns
/// false on a JNI failure (exception left pending).
fn copy_row_arrays(
    env: &mut JNIEnv,
    text: &JCharArray,
    styles: &JLongArray,
    width_hint: i32,
    cache: &mut RowCache,
) -> bool {
    let (tlen, slen) = if width_hint > 0 {
        (width_hint, width_hint)
    } else {
        let (Ok(t), Ok(s)) = (env.get_array_length(text), env.get_array_length(styles)) else {
            return false;
        };
        (t, s)
    };
    if tlen <= 0 || slen <= 0 {
        return false;
    }
    cache.text_buf.resize(tlen as usize, 0);
    cache.style_buf.resize(slen as usize, 0);
    if env
        .get_char_array_region(text, 0, &mut cache.text_buf)
        .is_err()
        || env
            .get_long_array_region(styles, 0, &mut cache.style_buf)
            .is_err()
    {
        return false;
    }
    cache.dirty = false;
    cache.dirty_first = 0;
    cache.dirty_last = 0;
    true
}

/// Sizes the vecs for a just-cleared blank row without reading its arrays
/// back: `TerminalRow.clear(style)` fills text with `' '` and style with
/// `style` (verified in the Java source), which is exactly the snapshot a
/// seeded row needs. Returns false when the width cannot be determined.
fn fill_blank_vecs(
    env: &mut JNIEnv,
    text: &JCharArray,
    styles: &JLongArray,
    width_hint: i32,
    style: jlong,
    cache: &mut RowCache,
) -> bool {
    let (tlen, slen) = if width_hint > 0 {
        (width_hint, width_hint)
    } else {
        let (Ok(t), Ok(s)) = (env.get_array_length(text), env.get_array_length(styles)) else {
            return false;
        };
        (t, s)
    };
    if tlen <= 0 || slen <= 0 {
        return false;
    }
    cache.text_buf.resize(tlen as usize, b' ' as jchar);
    cache.text_buf.iter_mut().for_each(|c| *c = b' ' as jchar);
    cache.style_buf.resize(slen as usize, style);
    cache.style_buf.iter_mut().for_each(|s| *s = style);
    cache.dirty = false;
    cache.dirty_first = 0;
    cache.dirty_last = 0;
    true
}

/// Seeds the row cache with a just-cleared blank row (its wide flag is known
/// false after `clear`), saving a ring fetch for the next write. The vecs
/// start as the blank snapshot `clear(style)` left in Java, with an empty
/// dirty range. Consumes the row reference either way.
fn seed_row_cache<'local>(
    env: &mut JNIEnv<'local>,
    blank: JObject<'local>,
    ids: &Ids,
    st: &RunState,
    style: jlong,
    cache: &mut RowCache<'local>,
) {
    let text = get_o(env, &blank, ids.text);
    let styles = get_o(env, &blank, ids.style);
    match (text, styles) {
        (Some(t), Some(s)) => {
            let text_arr = JCharArray::from(t);
            let style_arr = JLongArray::from(s);
            if fill_blank_vecs(env, &text_arr, &style_arr, st.buf_cols, style, cache) {
                cache.obj = Some(blank);
                cache.text = Some(text_arr);
                cache.style_arr = Some(style_arr);
                cache.index = st.row;
                cache.wide = false;
                cache.dirty = false;
            } else {
                let _ = env.delete_local_ref(text_arr);
                let _ = env.delete_local_ref(style_arr);
                let _ = env.delete_local_ref(blank);
                cache.invalidate(env);
            }
        }
        (t, s) => {
            if let Some(t) = t {
                let _ = env.delete_local_ref(t);
            }
            if let Some(s) = s {
                let _ = env.delete_local_ref(s);
            }
            let _ = env.delete_local_ref(blank);
            cache.invalidate(env);
        }
    }
}

enum Fetch {
    Ready,
    Null,
    Wide,
    Error,
}

fn fetch_row<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject<'local>,
    screen: &JObject<'local>,
    lines: &JObjectArray<'local>,
    ids: &Ids,
    st: &mut RunState,
    cache: &mut RowCache<'local>,
) -> Fetch {
    if cache.index == st.row && cache.obj.is_some() {
        return if cache.wide {
            Fetch::Wide
        } else {
            Fetch::Ready
        };
    }
    // Switching rows: the previously buffered row must reach Java before
    // its vec is discarded (its scalar cursor state lives in the mirror).
    if cache.dirty && !sync_out_row(env, cache) {
        return Fetch::Error;
    }
    cache.invalidate(env);
    ensure_buf_dims(env, screen, ids, st);
    ensure_counters(env, emu, screen, ids, st);
    if st.total_rows <= 0 {
        return Fetch::Error;
    }
    let internal = internal_row(st.first_row, st.row, st.total_rows);
    let obj = match env.get_object_array_element(lines, internal) {
        Ok(o) => o,
        Err(_) => return Fetch::Error,
    };
    if obj.is_null() {
        let _ = env.delete_local_ref(obj);
        return Fetch::Null;
    }
    if get_z(env, &obj, ids.wide).unwrap_or(true) {
        cache.obj = Some(obj);
        cache.index = st.row;
        cache.wide = true;
        return Fetch::Wide;
    }
    let Some(t) = get_o(env, &obj, ids.text) else {
        let _ = env.delete_local_ref(obj);
        return Fetch::Error;
    };
    let Some(s) = get_o(env, &obj, ids.style) else {
        let _ = env.delete_local_ref(obj);
        let _ = env.delete_local_ref(t);
        return Fetch::Error;
    };
    let text_arr = JCharArray::from(t);
    let style_arr = JLongArray::from(s);
    if !copy_row_arrays(env, &text_arr, &style_arr, st.buf_cols, cache) {
        let _ = env.delete_local_ref(obj);
        let _ = env.delete_local_ref(text_arr);
        let _ = env.delete_local_ref(style_arr);
        cache.invalidate(env);
        return Fetch::Error;
    }
    cache.obj = Some(obj);
    cache.text = Some(text_arr);
    cache.style_arr = Some(style_arr);
    cache.index = st.row;
    cache.wide = false;
    cache.dirty = false;
    Fetch::Ready
}

/// Per-cell decision for applying one byte to a wide row through
/// `TerminalRow.setChar`: printable ASCII inside the writable range is a
/// setChar cell; the cell at the last column additionally ends the sequence
/// so the writer loop's pending-wrap handling owns the next byte. Anything
/// else stops the sequence (CR/LF/VT/FF are handled by the loop's own arms
/// before the fetch, columns outside the range are delegated by the loop).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum WideCellAction {
    SetChar,
    SetCharLast,
    Stop,
}

fn wide_cell_action(b: u8, col: i32, right: i32) -> WideCellAction {
    if !is_printable(b) || col < 0 || col >= right {
        return WideCellAction::Stop;
    }
    if col == right - 1 {
        WideCellAction::SetCharLast
    } else {
        WideCellAction::SetChar
    }
}

/// Mirrors `TerminalEmulator.emitCodePoint`'s footer for width-1 code points
/// exactly (Java `if (autoWrap && displayWidth > 0) mAboutToAutoWrap =
/// (mCursorCol == mRightMargin - displayWidth);` then
/// `mCursorCol = Math.min(mCursorCol + displayWidth, mRightMargin - 1);`),
/// plus the writer's `mLastEmittedCodePoint` bookkeeping. With autowrap off
/// the about flag is unchanged — it can be true mid-row in Java state loaded
/// into the mirror (CBT/DECBI/resize preserve it), and it steers the
/// combining-char offset of the next delegated code point. `at_last_col` is
/// whether the (last) code point was written at `right - 1`; `advance` is the
/// total width written (1 per cell, the batch length for a Ready batch —
/// Java's per-cell clamp equals one clamp of the monotone total). Callers
/// `ensure_autowrap` first so `st.autowrap` is the loaded dec-flag bit.
fn advance_after_emit(st: &mut RunState, code_point: i32, at_last_col: bool, advance: i32) {
    if st.autowrap {
        st.about = at_last_col;
    }
    st.col = (st.col + advance).min(st.right - 1);
    st.last_emitted = code_point;
    st.last_emitted_dirty = true;
    st.cursor_dirty = true;
}

/// Writes `bytes` at `col` of the buffered row: chars into the text vec,
/// `style` into the style vec, marking the row dirty for the next sync-out.
/// No JNI at all.
fn write_cells(cache: &mut RowCache, col: i32, bytes: &[u8], style: jlong) -> bool {
    let n = bytes.len();
    if n == 0 {
        return true;
    }
    if cache.wide || col < 0 {
        return false;
    }
    let end = col as usize + n;
    if end > cache.text_buf.len() || end > cache.style_buf.len() {
        return false;
    }
    for k in 0..n {
        cache.text_buf[col as usize + k] = bytes[k] as jchar;
        cache.style_buf[col as usize + k] = style;
    }
    let (first, last_excl) = (col as usize, end);
    if cache.dirty {
        cache.dirty_first = cache.dirty_first.min(first);
        cache.dirty_last = cache.dirty_last.max(last_excl);
    } else {
        cache.dirty = true;
        cache.dirty_first = first;
        cache.dirty_last = last_excl;
    }
    true
}

/// External (screen) row to ring index, as in `TerminalBuffer.externalToInternalRow` for the
/// non-negative rows the cursor can be on.
fn internal_row(first_row: i32, row: i32, total_rows: i32) -> i32 {
    let x = first_row + row;
    if x < 0 {
        total_rows + x
    } else {
        x % total_rows
    }
}

/// What `TerminalEmulator.doLinefeed` does for one LF/VT/FF in the ground state.
#[derive(Debug, PartialEq)]
enum Linefeed {
    /// `setCursorRow(new_row)`: move, and clear the pending-wrap flag.
    MoveRow(i32),
    /// Scroll the region up one line, then `setCursorRow(bottom - 1)`.
    ScrollThenRow(i32),
    /// Below the scrolling region on the last row: nothing happens, flag kept.
    Nothing,
}

fn linefeed_action(row: i32, emu_rows: i32, bottom: i32) -> Linefeed {
    if row >= bottom {
        if row != emu_rows - 1 {
            Linefeed::MoveRow(row + 1)
        } else {
            Linefeed::Nothing
        }
    } else {
        let new_row = row + 1;
        if new_row == bottom {
            Linefeed::ScrollThenRow(bottom - 1)
        } else {
            Linefeed::MoveRow(new_row)
        }
    }
}

/// Whether `TerminalBuffer.scrollDownOneLine(mTopMargin, mBottomMargin, style)` can be
/// reproduced inline: no horizontal margins (the emulator would take its
/// `blockCopy`-characters branch, growing no transcript), a valid vertical
/// region `0 <= top < bottom <= emu_rows` (Java throws otherwise), and buffer
/// dimensions matching the emulator's. Any vertical region is fine: the fixed
/// top/bottom bands are preserved by the reference rotation in
/// [`block_copy_lines_down`], exactly as Java's two `blockCopyLinesDown` calls
/// preserve them; for the full-screen region both calls are empty.
fn scroll_safe(st: &RunState) -> bool {
    st.left == 0
        && st.right == st.emu_cols
        && st.top >= 0
        && st.top < st.bottom
        && st.bottom <= st.emu_rows
        && st.buf_cols == st.emu_cols
        && st.buf_rows == st.emu_rows
        && st.total_rows > 0
        // The blank-source inverse assumes each copy length is below the
        // ring size (a bijective permutation); a buffer taller than the
        // ring delegates whole rather than risk validating the wrong row.
        && st.buf_rows <= st.total_rows
        && st.emu_rows > 0
}

/// Ring index in `[0, total_rows)` for any (possibly negative or over-large)
/// ring coordinate. Callers guarantee `total_rows > 0` ([`scroll_safe`]).
fn ring_index(x: i32, total_rows: i32) -> i32 {
    x.rem_euclid(total_rows)
}

/// The pre-scroll slot whose row object lands in `dest` after one Java
/// `blockCopyLinesDown(src_internal, len)`: that copy saves the row at
/// `src_internal + len`, shifts rows `src_internal .. src_internal + len - 1`
/// one slot down, and stores the saved row at `src_internal` (all mod the
/// ring size). Pure inverse of that permutation for a single destination.
fn block_copy_down_source(dest: i32, src_internal: i32, len: i32, total_rows: i32) -> i32 {
    if len <= 0 || total_rows <= 0 {
        return dest;
    }
    let src = ring_index(src_internal, total_rows);
    if dest == src {
        return ring_index(src_internal + len, total_rows);
    }
    // Destinations `src + i + 1` for `i` in `0..len` hold the row previously
    // at `src + i`, i.e. one slot below the destination in ring order.
    let offset = ring_index(dest - src, total_rows);
    if offset >= 1 && offset <= len {
        return ring_index(dest - 1, total_rows);
    }
    dest
}

/// The pre-scroll ring slot holding the row `scrollDownOneLine` will clear:
/// the blank row is `externalToInternalRow(bottom - 1)` computed after the
/// ring bump, and the two `blockCopyLinesDown` calls run before the bump, so
/// the cleared row is the one those copies move into that slot. For the
/// full-screen region this is `(first_row + buf_rows) % total_rows`, the
/// slot the old precheck read; with a short bottom margin it is the row
/// previously just below the screen; with a small ring it can be a row the
/// fixed-top copy placed there. Pure, so the precheck can validate (exists,
/// no bitmap) the exact object Java would clear before anything mutates.
fn scroll_blank_source(st: &RunState, new_first: i32) -> i32 {
    let blank_dest = internal_row(new_first, st.bottom - 1, st.total_rows);
    let after_bottom_copy = block_copy_down_source(
        blank_dest,
        internal_row(st.first_row, st.bottom, st.total_rows),
        st.buf_rows - st.bottom,
        st.total_rows,
    );
    block_copy_down_source(after_bottom_copy, st.first_row, st.top, st.total_rows)
}

/// Pre-checks an inline scroll without mutating anything: the blank row that the scroll would
/// clear (the pre-scroll slot [`scroll_blank_source`] computes, whose row the two
/// `blockCopyLinesDown` calls move into the cleared slot) must already exist (Java would
/// allocate it) and must not carry a terminal bitmap (Java would first remove scrolled-out
/// bitmaps). Returns that blank row object and the new first row.
fn scroll_precheck<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject,
    screen: &JObject,
    lines: &JObjectArray<'local>,
    ids: &Ids,
    st: &mut RunState,
) -> Option<(JObject<'local>, i32)> {
    ensure_scroll_group(env, emu, screen, ids, st);
    if !scroll_safe(st) {
        return None;
    }
    let new_first = (st.first_row + 1) % st.total_rows;
    let blank_internal = scroll_blank_source(st, new_first);
    let obj = env.get_object_array_element(lines, blank_internal).ok()?;
    if obj.is_null() {
        let _ = env.delete_local_ref(obj);
        return None;
    }
    if get_z(env, &obj, ids.has_bitmap).unwrap_or(true) {
        let _ = env.delete_local_ref(obj);
        return None;
    }
    Some((obj, new_first))
}

/// Reproduces Java's `TerminalBuffer.blockCopyLinesDown(srcInternal, len)` on the
/// `mLines` ring: save the row at `srcInternal + len`, shift rows
/// `srcInternal .. srcInternal + len - 1` one slot down (bottom to top), and store the
/// saved row at `srcInternal` — references move, contents and wrap/bitmap flags travel
/// with their row objects, exactly as in Java. Null slots move as nulls. Returns false
/// with any JNI exception left pending for the caller to propagate.
fn block_copy_lines_down(
    env: &mut JNIEnv,
    lines: &JObjectArray,
    src_internal: i32,
    len: i32,
    total_rows: i32,
) -> bool {
    if len == 0 {
        return true;
    }
    if len < 0 || total_rows <= 0 {
        return false;
    }
    let start = len - 1;
    let overwritten_idx = ring_index(src_internal + start + 1, total_rows);
    let overwritten = match env.get_object_array_element(lines, overwritten_idx) {
        Ok(o) => o,
        Err(_) => return false,
    };
    for i in (0..=start).rev() {
        let src_idx = ring_index(src_internal + i, total_rows);
        let dst_idx = ring_index(src_internal + i + 1, total_rows);
        let obj = match env.get_object_array_element(lines, src_idx) {
            Ok(o) => o,
            Err(_) => {
                let _ = env.delete_local_ref(overwritten);
                return false;
            }
        };
        let r = env.set_object_array_element(lines, dst_idx, &obj);
        let _ = env.delete_local_ref(obj);
        if r.is_err() {
            let _ = env.delete_local_ref(overwritten);
            return false;
        }
    }
    let r = env.set_object_array_element(lines, ring_index(src_internal, total_rows), &overwritten);
    let _ = env.delete_local_ref(overwritten);
    r.is_ok()
}

/// Applies the inline scroll pre-checked by `scroll_precheck`, mirroring Java's
/// `TerminalBuffer.scrollDownOneLine(top, bottom, style)` write for write: first the two
/// `blockCopyLinesDown` rotations that keep the fixed top/bottom bands in place (both
/// empty for the full-screen region, the old ring-bump-only case), then the mirrored
/// scroll counter, ring position and transcript count (written back by the next flush;
/// Java bumps the ring and grows the transcript — capped at `total_rows - buf_rows —
/// on every region scroll, not only full-screen ones), and finally blanks the newly
/// exposed region-bottom row by calling Java's own `TerminalRow.clear`, whose
/// `Arrays.fill` needs no array pinning from here. The blank row reference stays with
/// the caller, which seeds the row cache with it.
fn apply_scroll(
    env: &mut JNIEnv,
    ids: &Ids,
    lines: &JObjectArray,
    st: &mut RunState,
    blank_obj: &JObject,
    new_first: i32,
    style: jlong,
) -> bool {
    let old_first = st.first_row;
    if !block_copy_lines_down(env, lines, old_first, st.top, st.total_rows) {
        return false;
    }
    let bottom_src = internal_row(old_first, st.bottom, st.total_rows);
    if !block_copy_lines_down(
        env,
        lines,
        bottom_src,
        st.buf_rows - st.bottom,
        st.total_rows,
    ) {
        return false;
    }
    st.scroll_counter += 1;
    st.first_row = new_first;
    if st.active_transcript < st.total_rows - st.buf_rows {
        st.active_transcript += 1;
    }
    st.scroll_dirty = true;
    // SAFETY: `ids.row_clear` is TerminalRow.clear(long) of this class.
    let r = unsafe {
        env.call_method_unchecked(
            blank_obj,
            ids.row_clear,
            ReturnType::Primitive(Primitive::Void),
            &[JValue::Long(style).as_jni()],
        )
    };
    r.is_ok()
}

/// One writer-internal delegation to Java (emit/process/slow): syncs the
/// mirror out, makes the call, and on success invalidates everything (the
/// row cache and all scalar groups) so the writer loop's next need
/// bulk-resyncs from Java before using any field. Returns false when the
/// call (or the sync-out) failed with an exception pending; the caller
/// stops the run there, exactly as the old `flush_cursor` + delegate +
/// `read_state_after_delegate` sequence did.
fn writer_delegate<F>(
    env: &mut JNIEnv,
    emu: &JObject,
    ids: &Ids,
    ctx: &mut ChunkCtx,
    call: F,
) -> bool
where
    F: FnOnce(&mut JNIEnv) -> Result<(), jni::errors::Error>,
{
    sync_out(env, emu, ids, ctx);
    if env.exception_check().unwrap_or(true) {
        return false;
    }
    match call(env) {
        Ok(()) => {
            invalidate_after_delegate(env, ctx);
            true
        }
        Err(_) => false,
    }
}

/// Pre-checks a writer scroll and, on success, returns the blank row. The
/// buffered row is synced out first (the scroll discards that cache entry);
/// the scroll scalars deliberately stay mirror-only (see `inline_breaks`).
/// `None` covers every unsafe-scroll delegate case of the old writer (and a
/// failed sync-out, which leaves an exception pending for the caller to
/// stop on rather than delegate into).
#[allow(clippy::too_many_arguments)]
fn writer_scroll_precheck<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject<'local>,
    ids: &Ids,
    ctx: &mut ChunkCtx<'local>,
) -> Option<(JObject<'local>, i32)> {
    if !ensure_buf_dims_strict(env, &ctx.screen, ids, &mut ctx.st)
        || !ensure_counters_strict(env, emu, &ctx.screen, ids, &mut ctx.st)
    {
        return None;
    }
    if !sync_out_row(env, &mut ctx.cache) {
        return None;
    }
    scroll_precheck(env, emu, &ctx.screen, &ctx.lines, ids, &mut ctx.st)
}

/// Writes a fast run (printable ASCII plus CR/LF/VT/FF in the ground state)
/// into the buffered row vecs, doing linefeeds, pending wraps and
/// scroll-region scrolls inline against the chunk mirror (ADR-016).
///
/// Every case the fast path cannot reproduce exactly (horizontal margins,
/// a bitmap blank row, an unallocated blank row, any JNI
/// error) is handed back to Java
/// (`emitCodePoint` / `processCodePoint` / `emitAsciiRunSlow`) through
/// `writer_delegate`, which syncs out first and invalidates the mirror for
/// a bulk resync before the next byte. A row with wide characters cannot
/// take the vec path, so its printable cells go through per-cell
/// `TerminalRow.setChar` calls here (see `wide_cell_action`), falling back
/// to `emitAsciiRunSlow` when that method is unavailable or a call fails.
/// Returns the number of bytes processed; the caller syncs the mirror out
/// (chunk end / flush, or the `nativeRunCells` wrapper) and Java finishes
/// any remainder.
#[allow(clippy::too_many_arguments)]
fn run_cells_inner<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject<'local>,
    ids: &Ids,
    buffer: &JByteArray,
    bytes: &[u8],
    buf_offset: usize,
    style: jlong,
    ctx: &mut ChunkCtx<'local>,
) -> i32 {
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    if ctx.st.bail_to_delegation {
        return 0;
    }
    if ctx.st.needs_resync && resync_mirror(env, emu, ids, ctx).is_none() {
        return 0;
    }
    if ctx.st.bail_to_delegation {
        return 0;
    }
    if ctx.st.total_rows <= 0 || ctx.st.right <= 1 {
        return 0;
    }
    let mut i = 0usize;

    'outer: while i < len {
        if ctx.st.bail_to_delegation {
            break;
        }
        if ctx.st.needs_resync && resync_mirror(env, emu, ids, ctx).is_none() {
            break;
        }
        if ctx.st.bail_to_delegation {
            break;
        }
        let b = bytes[i];
        if b == b'\r' {
            // Ground-state CR: setCursorCol(mLeftMargin), which also clears the wrap flag.
            ensure_margins(env, emu, ids, &mut ctx.st);
            ctx.st.col = ctx.st.left;
            ctx.st.about = false;
            ctx.st.cursor_dirty = true;
            i += 1;
            continue;
        }
        if b == b'\n' || b == 0x0B || b == 0x0C {
            ensure_margins(env, emu, ids, &mut ctx.st);
            match linefeed_action(ctx.st.row, ctx.st.emu_rows, ctx.st.bottom) {
                Linefeed::MoveRow(new_row) => {
                    ctx.st.row = new_row;
                    ctx.st.about = false;
                    ctx.st.cursor_dirty = true;
                }
                Linefeed::Nothing => {}
                Linefeed::ScrollThenRow(new_row) => {
                    match writer_scroll_precheck(env, emu, ids, ctx) {
                        Some((blank_obj, new_first)) => {
                            let ok = apply_scroll(
                                env,
                                ids,
                                &ctx.lines,
                                &mut ctx.st,
                                &blank_obj,
                                new_first,
                                style,
                            );
                            ctx.cache.invalidate(env);
                            ctx.st.row = new_row;
                            ctx.st.about = false;
                            ctx.st.cursor_dirty = true;
                            if ok {
                                seed_row_cache(env, blank_obj, ids, &ctx.st, style, &mut ctx.cache);
                            } else {
                                let _ = env.delete_local_ref(blank_obj);
                                // The scroll is applied; consume this byte rather than redo it.
                                i += 1;
                                break 'outer;
                            }
                        }
                        None => {
                            if env.exception_check().unwrap_or(false) {
                                break 'outer;
                            }
                            let ok = writer_delegate(env, emu, ids, ctx, |env| {
                                // SAFETY: `ids.process_cp` is processCodePoint(int) of this class.
                                unsafe {
                                    env.call_method_unchecked(
                                        emu,
                                        ids.process_cp,
                                        ReturnType::Primitive(Primitive::Void),
                                        &[JValue::Int(b as i32).as_jni()],
                                    )
                                    .map(|_| ())
                                }
                            });
                            if !ok {
                                break 'outer;
                            }
                        }
                    }
                }
            }
            i += 1;
            continue;
        }
        if !is_printable(b) {
            // Not a fast byte: the scanner never puts these in a run, so stop here.
            break;
        }
        if ctx.st.col < 0 || ctx.st.col > ctx.st.right - 1 {
            let ok = writer_delegate(env, emu, ids, ctx, |env| {
                // SAFETY: `ids.emit` is emitCodePoint(int) of this class, called with one code point.
                unsafe {
                    env.call_method_unchecked(
                        emu,
                        ids.emit,
                        ReturnType::Primitive(Primitive::Void),
                        &[JValue::Int(b as i32).as_jni()],
                    )
                    .map(|_| ())
                }
            });
            if !ok {
                break 'outer;
            }
            i += 1;
            continue;
        }
        if ctx.st.col == ctx.st.right - 1 {
            ensure_autowrap(env, emu, ids, &mut ctx.st);
        }
        if ctx.st.autowrap && ctx.st.about && ctx.st.col == ctx.st.right - 1 {
            // Pending wrap: setLineWrap, back to the left margin, down one row or a scroll,
            // exactly as emitCodePoint does before writing this character.
            ensure_margins(env, emu, ids, &mut ctx.st);
            let needs_scroll = !(ctx.st.row + 1 < ctx.st.bottom);
            let mut pending_blank = None;
            if needs_scroll {
                pending_blank = writer_scroll_precheck(env, emu, ids, ctx);
                if pending_blank.is_none() {
                    if env.exception_check().unwrap_or(false) {
                        break 'outer;
                    }
                    let ok = writer_delegate(env, emu, ids, ctx, |env| {
                        // SAFETY: `ids.emit` is emitCodePoint(int) of this class.
                        unsafe {
                            env.call_method_unchecked(
                                emu,
                                ids.emit,
                                ReturnType::Primitive(Primitive::Void),
                                &[JValue::Int(b as i32).as_jni()],
                            )
                            .map(|_| ())
                        }
                    });
                    if !ok {
                        break 'outer;
                    }
                    i += 1;
                    continue 'outer;
                }
            }
            match fetch_row(
                env,
                emu,
                &ctx.screen,
                &ctx.lines,
                ids,
                &mut ctx.st,
                &mut ctx.cache,
            ) {
                Fetch::Ready | Fetch::Wide => {
                    if let Some(row_obj) = ctx.cache.obj.as_ref() {
                        set_z(env, row_obj, ids.line_wrap, true);
                    }
                }
                Fetch::Null | Fetch::Error => {
                    if let Some((blank_obj, _)) = pending_blank.take() {
                        let _ = env.delete_local_ref(blank_obj);
                    }
                    if env.exception_check().unwrap_or(false) {
                        break 'outer;
                    }
                    let ok = writer_delegate(env, emu, ids, ctx, |env| {
                        // SAFETY: `ids.emit` is emitCodePoint(int) of this class.
                        unsafe {
                            env.call_method_unchecked(
                                emu,
                                ids.emit,
                                ReturnType::Primitive(Primitive::Void),
                                &[JValue::Int(b as i32).as_jni()],
                            )
                            .map(|_| ())
                        }
                    });
                    if !ok {
                        break 'outer;
                    }
                    i += 1;
                    continue 'outer;
                }
            }
            ctx.st.col = ctx.st.left;
            ctx.st.about = false;
            ctx.st.cursor_dirty = true;
            if needs_scroll {
                let (blank_obj, new_first) = pending_blank.take().unwrap();
                let ok = apply_scroll(
                    env,
                    ids,
                    &ctx.lines,
                    &mut ctx.st,
                    &blank_obj,
                    new_first,
                    style,
                );
                ctx.cache.invalidate(env);
                if ok && ctx.st.row == ctx.st.bottom - 1 {
                    seed_row_cache(env, blank_obj, ids, &ctx.st, style, &mut ctx.cache);
                } else {
                    let _ = env.delete_local_ref(blank_obj);
                    if !ok {
                        // Scroll applied but the blanking failed: Java writes this character
                        // at the synced post-wrap cursor (or propagates the exception).
                        break 'outer;
                    }
                    // The wrap scroll leaves the cursor row unchanged and the
                    // blank row sits at `bottom - 1`; seeding it under a
                    // cursor row below the region would write the next
                    // character into the blank row instead of the cursor's
                    // fixed-band row. The cache stays invalidated, so the
                    // fall-through fetch loads the row at `st.row`.
                }
            } else {
                if !sync_out_row(env, &mut ctx.cache) {
                    break 'outer;
                }
                ctx.cache.invalidate(env);
                ctx.st.row += 1;
            }
            // Fall through and write the character at the new cursor position, unless the
            // wrap landed outside the writable range (only possible with exotic margins):
            // Java's emitCodePoint then writes (or throws) from the flushed position.
            if ctx.st.col < 0
                || ctx.st.col > ctx.st.right - 1
                || ctx.st.row < 0
                || ctx.st.row >= ctx.st.emu_rows
            {
                let ok = writer_delegate(env, emu, ids, ctx, |env| {
                    // SAFETY: `ids.emit` is emitCodePoint(int) of this class.
                    unsafe {
                        env.call_method_unchecked(
                            emu,
                            ids.emit,
                            ReturnType::Primitive(Primitive::Void),
                            &[JValue::Int(b as i32).as_jni()],
                        )
                        .map(|_| ())
                    }
                });
                if !ok {
                    break 'outer;
                }
                i += 1;
                continue 'outer;
            }
        } else if ctx.st.about && ctx.st.col == ctx.st.right - 1 && !ctx.st.autowrap {
            // Pending wrap with autowrap off: Java writes over the last column and keeps the
            // flag. Hand the character over rather than guess at the invariant.
            let ok = writer_delegate(env, emu, ids, ctx, |env| {
                // SAFETY: `ids.emit` is emitCodePoint(int) of this class.
                unsafe {
                    env.call_method_unchecked(
                        emu,
                        ids.emit,
                        ReturnType::Primitive(Primitive::Void),
                        &[JValue::Int(b as i32).as_jni()],
                    )
                    .map(|_| ())
                }
            });
            if !ok {
                break 'outer;
            }
            i += 1;
            continue 'outer;
        }
        match fetch_row(
            env,
            emu,
            &ctx.screen,
            &ctx.lines,
            ids,
            &mut ctx.st,
            &mut ctx.cache,
        ) {
            Fetch::Ready => {}
            Fetch::Wide => {
                // The row already holds wide/surrogate chars, so the vec fast
                // path cannot take it. Apply the printable sub-run cell by
                // cell through TerminalRow.setChar from here (still inside
                // this one writer entry): the guard conditions of the direct
                // run (no line-drawing translation, no insert mode, no
                // terminal-bitmap style) are exactly the ones under which
                // emitCodePoint would store this width-1 code point at this
                // column, and any pending wrap for the first cell was already
                // handled above. The sequence stops after the last-column
                // cell or at the first non-printable byte so the loop top
                // owns wrap/CR/LF handling again. On any setChar failure the
                // remaining sub-run delegates via emitAsciiRunSlow below.
                let mut slow_from = i;
                if let Some(set_char_id) = ids.row_set_char {
                    // The buffered row must reach Java before setChar changes
                    // it (a later sync-out of stale vecs would overwrite the
                    // setChar cells); the cache is invalidated after the
                    // sequence for the mirror reason (Java row changed behind
                    // the snapshot, and setChar may have replaced its text
                    // array).
                    if sync_out_row(env, &mut ctx.cache) {
                        ensure_autowrap(env, emu, ids, &mut ctx.st);
                        let seq_start = i;
                        let mut failed = false;
                        while i < len {
                            let cell_b = bytes[i];
                            let action = wide_cell_action(cell_b, ctx.st.col, ctx.st.right);
                            if action == WideCellAction::Stop {
                                break;
                            }
                            let is_last = action == WideCellAction::SetCharLast;
                            let col = ctx.st.col;
                            let call_ok = match ctx.cache.obj.as_ref() {
                                Some(row_obj) => unsafe {
                                    // SAFETY: `set_char_id` is TerminalRow.setChar(int, int, long)
                                    // of this row's class, called with the cursor column, the
                                    // ASCII code point and the run style.
                                    env.call_method_unchecked(
                                        row_obj,
                                        set_char_id,
                                        ReturnType::Primitive(Primitive::Void),
                                        &[
                                            JValue::Int(col).as_jni(),
                                            JValue::Int(cell_b as i32).as_jni(),
                                            JValue::Long(style).as_jni(),
                                        ],
                                    )
                                    .is_ok()
                                },
                                None => false,
                            };
                            if !call_ok {
                                failed = true;
                                break;
                            }
                            advance_after_emit(&mut ctx.st, cell_b as i32, is_last, 1);
                            i += 1;
                            if is_last {
                                break;
                            }
                        }
                        if failed {
                            // Cells before `i` are stored; clear the failed
                            // call's exception so the remaining sub-run can
                            // delegate below (writer_delegate syncs the mirror
                            // cursor out first, so Java resumes at `i`).
                            clear_pending_exception(env);
                            ctx.cache.invalidate(env);
                            slow_from = i;
                        } else if i > seq_start {
                            ctx.cache.invalidate(env);
                            continue 'outer;
                        }
                        // Otherwise no cell was classified (unreachable after
                        // the loop-top checks): fall through to the delegation
                        // below to guarantee progress.
                    }
                }
                // Fallback: the printable sub-run (up to the next control
                // byte) to Java in one call, then carry on.
                let mut j = slow_from;
                while j < len && is_printable(bytes[j]) {
                    j += 1;
                }
                let (slow_off, slow_len) =
                    ((buf_offset + slow_from) as i32, (j - slow_from) as i32);
                let ok = writer_delegate(env, emu, ids, ctx, |env| {
                    // SAFETY: `ids.slow` is emitAsciiRunSlow(byte[], int, int) of this class, and
                    // the range is inside the array.
                    unsafe {
                        env.call_method_unchecked(
                            emu,
                            ids.slow,
                            ReturnType::Primitive(Primitive::Void),
                            &[
                                JValue::Object(buffer).as_jni(),
                                JValue::Int(slow_off).as_jni(),
                                JValue::Int(slow_len).as_jni(),
                            ],
                        )
                        .map(|_| ())
                    }
                });
                if !ok {
                    break 'outer;
                }
                i = j;
                continue 'outer;
            }
            Fetch::Null => {
                // Not allocated yet: let Java allocate through setChar.
                let ok = writer_delegate(env, emu, ids, ctx, |env| {
                    // SAFETY: `ids.emit` is emitCodePoint(int) of this class.
                    unsafe {
                        env.call_method_unchecked(
                            emu,
                            ids.emit,
                            ReturnType::Primitive(Primitive::Void),
                            &[JValue::Int(b as i32).as_jni()],
                        )
                        .map(|_| ())
                    }
                });
                if !ok {
                    break 'outer;
                }
                i += 1;
                continue 'outer;
            }
            Fetch::Error => break,
        }
        if ctx.st.col == ctx.st.right - 1 {
            // The last column: write it, then the shared emitCodePoint footer
            // advance (autowrap was ensured at the loop top for this column).
            if !write_cells(&mut ctx.cache, ctx.st.col, &[b], style) {
                break;
            }
            advance_after_emit(&mut ctx.st, b as i32, true, 1);
            i += 1;
            continue;
        }
        // Batch: write up to (not including) the last column, stopping at a control byte.
        let max_n = (ctx.st.right - 1 - ctx.st.col) as usize;
        let mut n = max_n.min(len - i);
        let mut k = 0usize;
        while k < n && is_printable(bytes[i + k]) {
            k += 1;
        }
        n = k;
        if n == 0 {
            break;
        }
        if !write_cells(&mut ctx.cache, ctx.st.col, &bytes[i..i + n], style) {
            break;
        }
        ensure_autowrap(env, emu, ids, &mut ctx.st);
        advance_after_emit(&mut ctx.st, bytes[i + n - 1] as i32, false, n as i32);
        i += n;
    }
    i as i32
}

/// Thin JNI entry over [`run_cells_inner`]: copies the requested slice out
/// under the pin exactly as before (the pin is released before any Java
/// call), then runs the writer on a temporary chunk context (ADR-016: bulk
/// load, buffered rows, sync-out before return and cleanup — pinning
/// behaviour of the entry unchanged, its fields fully written back before
/// returning as the old flush-at-exit did).
#[no_mangle]
pub extern "system" fn Java_com_termux_terminal_TerminalCore_nativeRunCells<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    emulator: JObject<'local>,
    buffer: JByteArray<'local>,
    offset: jint,
    length: jint,
    style: jlong,
) -> jint {
    let off = offset.max(0) as usize;
    let len = length.max(0) as usize;
    if len == 0 {
        return 0;
    }
    let ids = match init_ids(&mut env) {
        Some(i) => i,
        None => return 0,
    };

    // Copy the slice out: the array must not stay pinned while Java is called.
    let data: Vec<u8> = {
        // SAFETY: the array is only read and released without copying back when `elements` drops.
        match unsafe { env.get_array_elements(&buffer, jni::objects::ReleaseMode::NoCopyBack) } {
            Ok(elements) => {
                // SAFETY: the VM guarantees at least `off + len` bytes (Java passes the array's
                // length and a valid range) and the slice is only read while pinned.
                let all = unsafe {
                    std::slice::from_raw_parts(elements.as_ptr() as *const u8, off + len)
                };
                all[off..off + len].to_vec()
            }
            Err(_) => return 0,
        }
    };

    let Some((screen, lines)) = fetch_screen_lines(&mut env, &emulator, &ids) else {
        clear_pending_exception(&mut env);
        return 0;
    };
    let mut ctx = ChunkCtx {
        st: RunState::default(),
        cache: RowCache::empty(),
        screen,
        lines,
    };
    let consumed = if load_all_groups(&mut env, &emulator, &ids, &mut ctx) {
        ctx.st.needs_resync = false;
        run_cells_inner(
            &mut env, &emulator, &ids, &buffer, &data, off, style, &mut ctx,
        )
    } else {
        0
    };
    sync_out(&mut env, &emulator, &ids, &mut ctx);
    ctx.cleanup(&env);
    consumed
}

/// Batch render preparation: fills the caller's per-screen-row arrays from
/// the authoritative Java row fields.
///
/// This is its own entry, called from Java's frame loop outside
/// `nativeAppend` (see ADR-016's chunk mirror): the `ChunkCtx` row vecs are
/// write buffers for one append chunk, not a render snapshot, so there is
/// no sync-out here — the Java `mText`/`mStyle` fields and
/// `TerminalRow.getSpaceUsed()` are the snapshot. Reading them while the
/// append thread writes matches the pre-existing renderer's race profile
/// against that thread, unchanged by this entry.
///
/// For each screen row `0..mScreenRows` (bounded defensively by the caller
/// arrays' lengths): `used[r]` = the row's `getSpaceUsed()`,
/// `texts[r][0..used)` = its text and `styles[r][0..mColumns)` = its styles,
/// with every copy region bounded by `min(needed, source length, target
/// length)` (Java allocation guarantees the target text length equals the
/// row's `mText.length`, so in practice the full region copies). A row that
/// is somehow null (or whose arrays/method call fail) leaves `used[r] = 0`
/// and the loop continues with the next row.
///
/// The screen/lines refs are fetched once here and deleted before return
/// (wrapper/inner split, as in `nativeAppend`).
#[no_mangle]
pub extern "system" fn Java_com_termux_terminal_TerminalCore_nativePrepareRows<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    emulator: JObject<'local>,
    texts: JObjectArray<'local>,
    styles: JObjectArray<'local>,
    used: JIntArray<'local>,
) {
    let Some(ids) = init_ids(&mut env) else {
        clear_pending_exception(&mut env);
        return;
    };
    let Some((screen, lines)) = fetch_screen_lines(&mut env, &emulator, &ids) else {
        clear_pending_exception(&mut env);
        return;
    };
    native_prepare_rows_inner(&mut env, &ids, &screen, &lines, &texts, &styles, &used);
    let _ = env.delete_local_ref(lines);
    let _ = env.delete_local_ref(screen);
}

/// The body of `nativePrepareRows`, split out so the wrapper owns (and
/// always deletes) the fetched screen/lines local refs.
fn native_prepare_rows_inner<'local>(
    env: &mut JNIEnv<'local>,
    ids: &Ids,
    screen: &JObject<'local>,
    lines: &JObjectArray<'local>,
    texts: &JObjectArray<'local>,
    styles: &JObjectArray<'local>,
    used_arr: &JIntArray<'local>,
) {
    let Some(total_rows) = get_i(env, screen, ids.total_rows) else {
        clear_pending_exception(env);
        return;
    };
    let Some(buf_rows) = get_i(env, screen, ids.buf_rows) else {
        clear_pending_exception(env);
        return;
    };
    let Some(cols) = get_i(env, screen, ids.buf_cols) else {
        clear_pending_exception(env);
        return;
    };
    let Some(first_row) = get_i(env, screen, ids.first_row) else {
        clear_pending_exception(env);
        return;
    };
    if total_rows <= 0 || buf_rows <= 0 || cols < 0 {
        return;
    }
    let texts_len = match env.get_array_length(texts) {
        Ok(n) => n,
        Err(_) => {
            clear_pending_exception(env);
            return;
        }
    };
    let styles_len = match env.get_array_length(styles) {
        Ok(n) => n,
        Err(_) => {
            clear_pending_exception(env);
            return;
        }
    };
    let used_len = match env.get_array_length(used_arr) {
        Ok(n) => n,
        Err(_) => {
            clear_pending_exception(env);
            return;
        }
    };
    // Defensive bound: never index past any caller array (Java allocates
    // all three at mScreenRows, so this is buf_rows in practice).
    let rows = buf_rows.min(texts_len).min(styles_len).min(used_len);
    if rows <= 0 {
        return;
    }
    let mut used_vals = vec![0i32; rows as usize];
    let mut text_buf: Vec<jchar> = Vec::new();
    let mut style_buf: Vec<jlong> = Vec::new();

    for r in 0..rows {
        let internal = internal_row(first_row, r, total_rows);
        let row_obj = match env.get_object_array_element(lines, internal) {
            Ok(o) => o,
            Err(_) => {
                clear_pending_exception(env);
                continue;
            }
        };
        if row_obj.is_null() {
            let _ = env.delete_local_ref(row_obj);
            continue;
        }
        let dst_text_obj = match env.get_object_array_element(texts, r) {
            Ok(o) => o,
            Err(_) => {
                clear_pending_exception(env);
                let _ = env.delete_local_ref(row_obj);
                continue;
            }
        };
        if dst_text_obj.is_null() {
            let _ = env.delete_local_ref(dst_text_obj);
            let _ = env.delete_local_ref(row_obj);
            continue;
        }
        let dst_text = JCharArray::from(dst_text_obj);
        let dst_style_obj = match env.get_object_array_element(styles, r) {
            Ok(o) => o,
            Err(_) => {
                clear_pending_exception(env);
                let _ = env.delete_local_ref(dst_text);
                let _ = env.delete_local_ref(row_obj);
                continue;
            }
        };
        if dst_style_obj.is_null() {
            let _ = env.delete_local_ref(dst_style_obj);
            let _ = env.delete_local_ref(dst_text);
            let _ = env.delete_local_ref(row_obj);
            continue;
        }
        let dst_style = JLongArray::from(dst_style_obj);

        let Some(space_used_id) = ids.row_space_used else {
            let _ = env.delete_local_ref(dst_style);
            let _ = env.delete_local_ref(dst_text);
            let _ = env.delete_local_ref(row_obj);
            continue;
        };
        // SAFETY: `space_used_id` is TerminalRow.getSpaceUsed()I of this
        // row's class, called with no arguments as its signature requires.
        let used_val = match unsafe {
            env.call_method_unchecked(
                &row_obj,
                space_used_id,
                ReturnType::Primitive(Primitive::Int),
                &[],
            )
        } {
            Ok(v) => match v.i() {
                Ok(i) => i,
                Err(_) => {
                    clear_pending_exception(env);
                    let _ = env.delete_local_ref(dst_style);
                    let _ = env.delete_local_ref(dst_text);
                    let _ = env.delete_local_ref(row_obj);
                    continue;
                }
            },
            Err(_) => {
                clear_pending_exception(env);
                let _ = env.delete_local_ref(dst_style);
                let _ = env.delete_local_ref(dst_text);
                let _ = env.delete_local_ref(row_obj);
                continue;
            }
        };

        let src_text_obj = get_o(env, &row_obj, ids.text);
        let src_style_obj = get_o(env, &row_obj, ids.style);
        let (src_text_obj, src_style_obj) = match (src_text_obj, src_style_obj) {
            (Some(t), Some(s)) => (t, s),
            (t, s) => {
                clear_pending_exception(env);
                if let Some(o) = t {
                    let _ = env.delete_local_ref(o);
                }
                if let Some(o) = s {
                    let _ = env.delete_local_ref(o);
                }
                let _ = env.delete_local_ref(dst_style);
                let _ = env.delete_local_ref(dst_text);
                let _ = env.delete_local_ref(row_obj);
                continue;
            }
        };
        let src_text = JCharArray::from(src_text_obj);
        let src_style = JLongArray::from(src_style_obj);

        let lens = (
            env.get_array_length(&src_text),
            env.get_array_length(&dst_text),
            env.get_array_length(&src_style),
            env.get_array_length(&dst_style),
        );
        let (src_text_len, dst_text_len, src_style_len, dst_style_len) =
            match (lens.0, lens.1, lens.2, lens.3) {
                (Ok(a), Ok(b), Ok(c), Ok(d)) => (a, b, c, d),
                _ => {
                    clear_pending_exception(env);
                    let _ = env.delete_local_ref(src_style);
                    let _ = env.delete_local_ref(src_text);
                    let _ = env.delete_local_ref(dst_style);
                    let _ = env.delete_local_ref(dst_text);
                    let _ = env.delete_local_ref(row_obj);
                    continue;
                }
            };

        let mut ok = true;
        let text_copy = (used_val.max(0) as usize)
            .min(src_text_len.max(0) as usize)
            .min(dst_text_len.max(0) as usize);
        if text_copy > 0 {
            text_buf.clear();
            text_buf.resize(text_copy, 0);
            if env
                .get_char_array_region(&src_text, 0, &mut text_buf)
                .is_err()
                || env.set_char_array_region(&dst_text, 0, &text_buf).is_err()
            {
                ok = false;
            }
        }
        if ok {
            let style_copy = (cols as usize)
                .min(src_style_len.max(0) as usize)
                .min(dst_style_len.max(0) as usize);
            if style_copy > 0 {
                style_buf.clear();
                style_buf.resize(style_copy, 0);
                if env
                    .get_long_array_region(&src_style, 0, &mut style_buf)
                    .is_err()
                    || env
                        .set_long_array_region(&dst_style, 0, &style_buf)
                        .is_err()
                {
                    ok = false;
                }
            }
        }
        if !ok {
            clear_pending_exception(env);
        }
        let _ = env.delete_local_ref(src_style);
        let _ = env.delete_local_ref(src_text);
        let _ = env.delete_local_ref(dst_style);
        let _ = env.delete_local_ref(dst_text);
        let _ = env.delete_local_ref(row_obj);
        if ok {
            used_vals[r as usize] = used_val;
        }
    }

    if env.set_int_array_region(used_arr, 0, &used_vals).is_err() {
        clear_pending_exception(env);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(data: &[u8]) -> Vec<i32> {
        scan_from(data, parser::ESC_NONE, 0, false)
    }

    #[test]
    fn plain_text_is_one_run() {
        assert_eq!(scan(b"hello"), vec![5]);
    }

    #[test]
    fn csi_is_slow_between_runs() {
        assert_eq!(scan(b"a\x1b[31mb"), vec![1, -5, 1]);
    }

    #[test]
    fn csi_ends_at_final_byte() {
        // The final byte completes the sequence; the following byte is fast text.
        assert_eq!(scan(b"\x1b[31mX"), vec![-5, 1]);
    }

    #[test]
    fn charset_designator_keeps_sequence_open() {
        // ESC ) 0 is a three-byte sequence: the '0' is not text.
        assert_eq!(scan(b"\x1b)0X"), vec![-3, 1]);
    }

    #[test]
    fn osc_bel_and_st() {
        assert_eq!(scan(b"\x1b]0;title\x07X"), vec![-10, 1]);
        assert_eq!(scan(b"\x1b]0;title\x1b\\X"), vec![-11, 1]);
    }

    #[test]
    fn dcs_bel_is_not_a_terminator() {
        // BEL inside (non-sixel) DCS is payload, not a terminator: `X` stays in-string.
        assert_eq!(scan(b"\x1bP$q\x07X"), vec![-6]);
    }

    #[test]
    fn stray_backslash_inside_string_is_payload() {
        // ESC _ some ESC _ \ apc ESC \ : only the last ESC \ terminates.
        assert_eq!(scan(b"\x1b_some\x13\x1b_\\apc#end\x1b\\X"), vec![-19, 1]);
        assert_eq!(scan(b"\x1b_some\x1b_\\apc"), vec![-12]);
    }

    #[test]
    fn apc_can_is_payload_not_an_abort() {
        // Java handles APC before the CAN/SUB switch: CAN is payload there.
        assert_eq!(scan(b"\x1b_a\x18b\x1b\\Z"), vec![-7, 1]);
    }

    #[test]
    fn two_byte_escape() {
        assert_eq!(scan(b"a\x1bcb"), vec![1, -2, 1]);
    }

    #[test]
    fn utf8_bytes_stay_slow_until_complete() {
        // "é" is C3 A9, then "a" is fast again.
        assert_eq!(scan(b"\xc3\xa9a"), vec![-2, 1]);
    }

    #[test]
    fn crlf_is_fast_and_keeps_the_run() {
        // Plain scrolling text is one fast run, line breaks included.
        assert_eq!(scan(b"ab\r\ncd\nef"), vec![9]);
        // ...but only in the ground state: inside CSI the LF is sequence bytes.
        assert_eq!(scan(b"a\x1b[31mb\r\n"), vec![1, -5, 3]);
        assert!(is_fast_byte(b'\r'));
        assert!(is_fast_byte(0x0B));
        assert!(!is_fast_byte(0x1B));
        assert!(!is_fast_byte(0x7F));
    }

    #[test]
    fn linefeed_moves_and_scrolls_like_java() {
        // Middle of the screen: plain move.
        assert_eq!(linefeed_action(3, 24, 24), Linefeed::MoveRow(4));
        // Crossing into the bottom margin: scroll, stay on the last region row.
        assert_eq!(linefeed_action(23, 24, 24), Linefeed::ScrollThenRow(23));
        // Scroll region bottom above the screen bottom.
        assert_eq!(linefeed_action(9, 24, 10), Linefeed::ScrollThenRow(9));
        assert_eq!(linefeed_action(8, 24, 10), Linefeed::MoveRow(9));
        // Below the region: move down until the last screen row.
        assert_eq!(linefeed_action(15, 24, 10), Linefeed::MoveRow(16));
        assert_eq!(linefeed_action(23, 24, 10), Linefeed::Nothing);
        assert_eq!(linefeed_action(0, 24, 24), Linefeed::MoveRow(1));
    }

    #[test]
    fn internal_row_wraps_the_ring() {
        assert_eq!(internal_row(0, 0, 2000), 0);
        assert_eq!(internal_row(1999, 1, 2000), 0);
        assert_eq!(internal_row(5, 3, 2000), 8);
        assert_eq!(internal_row(0, 23, 24), 23);
    }

    #[test]
    fn wide_row_cells_classify_per_cell() {
        // ASCII after a wide character on a wide row ("枝ce" in 5 columns:
        // the wide char occupies columns 0-1, 'c' lands mid-row, 'e' is the
        // last column): mid-row cells continue the setChar sequence, the
        // last-column cell ends it so the outer loop handles wrap/about.
        assert_eq!(wide_cell_action(b'c', 2, 5), WideCellAction::SetChar);
        assert_eq!(wide_cell_action(b'e', 4, 5), WideCellAction::SetCharLast);
        assert_eq!(wide_cell_action(b'a', 0, 5), WideCellAction::SetChar);
        assert_eq!(wide_cell_action(b' ', 4, 5), WideCellAction::SetCharLast);
        assert_eq!(wide_cell_action(b'~', 3, 5), WideCellAction::SetChar);
        // A single-column row: column 0 is already the last column.
        assert_eq!(wide_cell_action(b'a', 0, 1), WideCellAction::SetCharLast);
        // CR/LF/VT/FF are handled by the writer loop's own arms before the
        // fetch, so inside a wide sequence they stop it; DEL, ESC and
        // non-ASCII bytes likewise never become setChar cells here.
        for stop in [b'\r', b'\n', 0x0B, 0x0C, 0x7F, 0x1B, 0x80, 0x00] {
            assert_eq!(wide_cell_action(stop, 2, 5), WideCellAction::Stop);
        }
        // Outside the writable column range the outer loop delegates or
        // wraps, so the sequence stops instead of calling setChar.
        assert_eq!(wide_cell_action(b'a', -1, 5), WideCellAction::Stop);
        assert_eq!(wide_cell_action(b'a', 5, 5), WideCellAction::Stop);
        assert_eq!(wide_cell_action(b'a', 6, 5), WideCellAction::Stop);
        assert_eq!(wide_cell_action(b'a', 0, 0), WideCellAction::Stop);
    }

    #[test]
    fn emit_footer_mirrors_java_about_and_col() {
        // TerminalEmulator.emitCodePoint's footer for a width-1 code point:
        //   if (autoWrap) mAboutToAutoWrap = (mCursorCol == mRightMargin - 1);
        //   mCursorCol = Math.min(mCursorCol + 1, mRightMargin - 1);
        // With autowrap off the flag is left unchanged — CBT/DECBI/resize can
        // leave about=true with the cursor mid-row, and the next width-1 cell
        // must preserve it (it steers the combining-char offset).
        fn st(autowrap: bool, about: bool, col: i32) -> RunState {
            RunState {
                autowrap,
                about,
                col,
                right: 5,
                ..RunState::default()
            }
        }
        // Autowrap off, mid-row: about preserved (true stays true).
        let mut s = st(false, true, 0);
        advance_after_emit(&mut s, b'x' as i32, false, 1);
        assert!(s.about);
        assert_eq!(s.col, 1);
        assert_eq!(s.last_emitted, b'x' as i32);
        assert!(s.last_emitted_dirty && s.cursor_dirty);
        // Autowrap off, mid-row: false stays false.
        let mut s = st(false, false, 2);
        advance_after_emit(&mut s, b'y' as i32, false, 1);
        assert!(!s.about);
        assert_eq!(s.col, 3);
        // Autowrap on, mid-row: clears about.
        let mut s = st(true, true, 0);
        advance_after_emit(&mut s, b'x' as i32, false, 1);
        assert!(!s.about);
        assert_eq!(s.col, 1);
        // Autowrap on, last column: arms about, col clamped at right - 1.
        let mut s = st(true, false, 4);
        advance_after_emit(&mut s, b'z' as i32, true, 1);
        assert!(s.about);
        assert_eq!(s.col, 4);
        // Autowrap off, last column: about preserved either way, col clamped.
        let mut s = st(false, true, 4);
        advance_after_emit(&mut s, b'z' as i32, true, 1);
        assert!(s.about);
        assert_eq!(s.col, 4);
        let mut s = st(false, false, 4);
        advance_after_emit(&mut s, b'z' as i32, true, 1);
        assert!(!s.about);
        assert_eq!(s.col, 4);
        // Batch advance (the Ready path's multi-cell form): the footer applies
        // once with the batch's last code point and total advance; autowrap on
        // clears about (no batch cell is at the last column), off preserves.
        let mut s = st(true, true, 0);
        advance_after_emit(&mut s, b'c' as i32, false, 3);
        assert!(!s.about);
        assert_eq!(s.col, 3);
        assert_eq!(s.last_emitted, b'c' as i32);
        let mut s = st(false, true, 0);
        advance_after_emit(&mut s, b'c' as i32, false, 3);
        assert!(s.about);
        assert_eq!(s.col, 3);
    }

    // --- Parser-driven scanner tests (Task 2) ---

    fn scan_from(data: &[u8], state: u8, utf8: u8, dcs_pending: bool) -> Vec<i32> {
        scan_segments(data, state, utf8, dcs_pending)
    }

    fn scan_ground(data: &[u8]) -> Vec<i32> {
        scan_from(data, parser::ESC_NONE, 0, false)
    }

    /// Normalises a segment list by merging adjacent same-sign segments (a split delivery
    /// legitimately splits one negative segment at the chunk boundary).
    fn merged(segs: &[i32]) -> Vec<i32> {
        let mut out: Vec<i32> = Vec::new();
        for &s in segs {
            match out.last_mut() {
                Some(last) if (*last > 0) == (s > 0) => *last += s,
                _ => out.push(s),
            }
        }
        out
    }

    #[test]
    fn chunk_entered_mid_csi_marks_leading_bytes_as_sequence() {
        use parser::ESC_CSI;
        // Oracle: the same stream delivered whole from the ground state.
        assert_eq!(scan_ground(b"\x1b[31mX"), vec![-5, 1]);
        // A chunk entered mid-CSI (parser synced to ESC_CSI, first bytes are params)
        // must not treat the leading params/final byte as ground text.
        assert_eq!(scan_from(b"31mX", ESC_CSI, 0, false), vec![-3, 1]);
    }

    #[test]
    fn csi_split_at_every_point_matches_unsplit_segments() {
        for stream in [&b"a\x1b[32mb"[..], &b"\x1b[?25hZ"[..]] {
            let whole = scan_ground(stream);
            for split in 0..=stream.len() {
                let mut p = parser::EscapeParser::new();
                for &b in &stream[..split] {
                    p.feed(b);
                }
                // Map the parser state back to the Java fields a resync would read:
                // the internal DCS-pending value 5 is Java ESC_DCS plus its boolean.
                let (state, pending) = if p.state == parser::DCS_ESC_PENDING {
                    (parser::ESC_DCS, true)
                } else {
                    (p.state, false)
                };
                let mut combined = scan_ground(&stream[..split]);
                combined.extend(scan_from(
                    &stream[split..],
                    state,
                    p.utf8_to_follow,
                    pending,
                ));
                assert_eq!(
                    merged(&combined),
                    whole,
                    "stream {stream:?} split at {split}"
                );
            }
        }
    }

    #[test]
    fn guarded_osc_1337_can_is_payload_until_bel() {
        let seq = b"\x1b]1337;ci\x18x\x07";
        let mut data = seq.to_vec();
        data.push(b'Z');
        // CAN inside an OSC 1337 sequence is payload (Java fast path), not an abort:
        // delegation extends to the BEL terminator, then `Z` is a fast run.
        assert_eq!(scan_ground(&data), vec![-(seq.len() as i32), 1]);
    }

    #[test]
    fn sixel_can_and_bel_are_payload_until_st() {
        // ESC P q is Java's sixel detection; CAN and BEL after it are payload.
        assert_eq!(scan_ground(b"\x1bPq\x18\x07~\x1b\\Z"), vec![-8, 1]);
    }

    #[test]
    fn osc_prefix_survives_intercepted_lf_and_c1() {
        // Regression: LF is intercepted by processCodePoint and never collected
        // into mTerminalControlArgs, so the collected args are still "1337;:x":
        // the colon activates Java's fast OSC and CAN/y are payload until BEL.
        assert_eq!(
            scan_ground(b"\x1b]1\n337;:x\x18y\x07Z"),
            vec![-13, 1],
            "LF must not cancel OSC 1337 detection"
        );
        // A decoded C1 (U+0080) is ignored in processByte and likewise not collected.
        assert_eq!(
            scan_ground(b"\x1b]1\xc2\x80337;:x\x18y\x07Z"),
            vec![-14, 1],
            "C1 must not cancel OSC 1337 detection"
        );
    }

    #[test]
    fn osc_collected_generic_char_cancels_prefix() {
        // A completed non-C1 character IS collected by Java (args contain 'é'),
        // so the initial-value parse can never yield 1337: CAN aborts ordinarily
        // and the following bytes are ground again.
        assert_eq!(
            scan_ground(b"\x1b]1\xc3\xa9337;:x\x18y\x07Z"),
            vec![-12, 1, -1, 1]
        );
    }

    #[test]
    fn sixel_detection_survives_intercepted_and_interrupted_bytes() {
        // LF is intercepted in DCS (ignored, not collected, sixel check intact):
        // `q` is still the collected deciding byte.
        assert_eq!(
            scan_ground(b"\x1bP\nq\x18~\x1b\\Z"),
            vec![-8, 1],
            "LF must not kill sixel detection"
        );
        // ESC ESC in DCS-pending: both ESCs only set/retain the pending flag and
        // are never collected; `q` still decides sixel.
        assert_eq!(
            scan_ground(b"\x1bP\x1b\x1bq\x18~\x1b\\Z"),
            vec![-9, 1],
            "ESC in DCS-pending must not kill sixel detection"
        );
        // Interrupted UTF-8: C3 starts a character, `q` is not a continuation, so
        // Java emits U+FFFD directly (not collected) and reprocesses `q` fresh.
        assert_eq!(
            scan_ground(b"\x1bP\xc3q\x18~\x1b\\Z"),
            vec![-8, 1],
            "interrupted UTF-8 must not kill sixel detection"
        );
    }

    #[test]
    fn sixel_collected_generic_char_cancels_detection() {
        // 'é' is collected by doDcs, which clears ESC_DCS__CHECK_IF_SIXEL: the
        // later `q` is ordinary payload and CAN aborts the DCS as usual.
        assert_eq!(
            scan_ground(b"\x1bP\xc3\xa9q\x18~\x1b\\Z"),
            vec![-6, 1, -2, 1]
        );
    }

    #[test]
    fn sixel_bel_before_q_is_not_collected() {
        // BEL in ordinary DCS rings and collects nothing; the sixel check stays
        // intact and `q` still decides sixel.
        assert_eq!(scan_ground(b"\x1bP\x07q\x18~\x1b\\Z"), vec![-8, 1]);
    }

    #[test]
    fn osc_esc_pending_collected_char_cancels_prefix() {
        // ESC then LF: LF is intercepted and retains ESC_OSC__ESC. The next
        // collected char makes Java collect ESC+char, whose ESC breaks the
        // initial-value parse — definitively not 1337, so CAN aborts ordinarily.
        assert_eq!(
            scan_ground(b"\x1b]1\x1b\n337;:x\x18y\x07Z"),
            vec![-12, 1, -1, 1]
        );
    }

    #[test]
    fn started_before_osc_delegates_to_true_terminator() {
        use parser::ESC_OSC;
        // A chunk starting inside an OSC (started before this chunk) delegates the
        // remaining string bytes to the terminator; only `Z` is a fast run.
        assert_eq!(scan_from(b"0;t\x07Z", ESC_OSC, 0, false), vec![-4, 1]);
    }

    #[test]
    fn dcs_pending_sync_terminates_on_backslash() {
        use parser::ESC_DCS;
        // Java ESC_DCS with ESC_DCS__ESC set: a leading backslash is ST.
        assert_eq!(scan_from(b"\\Z", ESC_DCS, 0, true), vec![-1, 1]);
        // Without the pending ESC, the backslash is DCS payload and `Z` is still in-string.
        assert_eq!(scan_from(b"\\Z", ESC_DCS, 0, false), vec![-2]);
    }

    #[test]
    fn mid_utf8_continuation_is_not_ground() {
        assert_eq!(scan_from(b"\xa9Z", parser::ESC_NONE, 1, false), vec![-1, 1]);
    }

    #[test]
    fn inline_scroll_allows_valid_vertical_regions() {
        let full = RunState {
            left: 0,
            right: 80,
            top: 0,
            bottom: 24,
            emu_rows: 24,
            emu_cols: 80,
            total_rows: 2000,
            buf_rows: 24,
            buf_cols: 80,
            ..Default::default()
        };
        assert!(scroll_safe(&full));
        // Vertical scroll regions are reproduced inline (Task 7): a fixed
        // top band, a fixed bottom band, or both.
        assert!(scroll_safe(&RunState { top: 5, ..full }));
        assert!(scroll_safe(&RunState { bottom: 10, ..full }));
        assert!(scroll_safe(&RunState {
            top: 5,
            bottom: 10,
            ..full
        }));
        assert!(scroll_safe(&RunState {
            top: 23,
            bottom: 24,
            ..full
        }));
        // An empty or inverted region delegates (Java throws on it).
        assert!(!scroll_safe(&RunState {
            top: 10,
            bottom: 10,
            ..full
        }));
        assert!(!scroll_safe(&RunState {
            top: 11,
            bottom: 10,
            ..full
        }));
        assert!(!scroll_safe(&RunState { top: -1, ..full }));
        assert!(!scroll_safe(&RunState {
            top: 0,
            bottom: 0,
            ..full
        }));
        assert!(!scroll_safe(&RunState { bottom: 25, ..full }));
        // Horizontal margins must go through Java (the blockCopy-char path).
        assert!(!scroll_safe(&RunState { right: 40, ..full }));
        assert!(!scroll_safe(&RunState { left: 1, ..full }));
        // Dimension mismatches delegate.
        assert!(!scroll_safe(&RunState {
            buf_cols: 40,
            ..full
        }));
        assert!(!scroll_safe(&RunState {
            buf_rows: 20,
            ..full
        }));
        assert!(!scroll_safe(&RunState {
            total_rows: 0,
            ..full
        }));
        assert!(!scroll_safe(&RunState {
            emu_rows: 0,
            buf_rows: 0,
            bottom: 0,
            ..full
        }));
        // A buffer taller than the ring has no bijective copy permutation:
        // the blank-source inverse could validate the wrong row, so the
        // shape delegates whole.
        assert!(!scroll_safe(&RunState {
            total_rows: 2,
            buf_rows: 3,
            emu_rows: 3,
            top: 2,
            bottom: 3,
            ..full
        }));
    }

    #[test]
    fn scroll_blank_source_tracks_java_copies() {
        fn st(first: i32, top: i32, bottom: i32, buf_rows: i32, total: i32) -> RunState {
            RunState {
                first_row: first,
                top,
                bottom,
                buf_rows,
                total_rows: total,
                ..Default::default()
            }
        }
        // Full screen: both copies empty, the cleared row is the slot just
        // below the old screen, `(first + buf_rows) % total`.
        assert_eq!(scroll_blank_source(&st(0, 0, 4, 4, 8), 1), 4);
        assert_eq!(scroll_blank_source(&st(1998, 0, 24, 24, 2000), 1999), 22);
        // Fixed top band only: the bottom copy is empty and the top copy
        // does not reach the cleared slot.
        assert_eq!(scroll_blank_source(&st(2, 1, 4, 4, 8), 3), 6);
        // Fixed bottom band only: the bottom copy moves the row previously
        // just below the screen into the cleared slot.
        assert_eq!(scroll_blank_source(&st(2, 0, 3, 4, 8), 3), 6);
        // Both bands fixed in a large ring.
        assert_eq!(scroll_blank_source(&st(2, 1, 3, 4, 8), 3), 6);
        // Ring as small as the screen (alt buffer): the fixed-top copy
        // wraps its saved row into the cleared slot, so the cleared row is
        // the one previously at `first + top`, not at `first`.
        assert_eq!(scroll_blank_source(&st(0, 1, 4, 4, 4), 1), 1);
        // Both copies wrap a small ring; hand-simulated origins
        // [0,1,2,3] -> copies -> slot of external row 1 holds origin 0.
        assert_eq!(scroll_blank_source(&st(3, 1, 2, 4, 4), 0), 0);
    }

    // --- Completed in-chunk CSI candidates (Task 3) ---

    fn candidates_of(data: &[u8]) -> Vec<(usize, usize)> {
        find_csi_candidates(data, parser::ESC_NONE, 0, false)
            .iter()
            .map(|c| (c.start, c.end))
            .collect()
    }

    #[test]
    fn csi_candidate_starts_and_completes_in_chunk() {
        assert_eq!(candidates_of(b"a\x1b[31mb"), vec![(1, 6)]);
        assert_eq!(candidates_of(b"\x1b[2J\x1b[K"), vec![(0, 4), (4, 7)]);
        // An ESC restart inside a CSI: only the restarted sequence is a candidate.
        assert_eq!(candidates_of(b"\x1b[3\x1b[4m"), vec![(3, 7)]);
    }

    #[test]
    fn candidate_grounded_at_start_tracks_the_walk() {
        // Grounded (ESC_NONE, no UTF-8 pending) immediately before the
        // anchoring ESC: chunk start, after ground text, and after a
        // completed ground-state sequence.
        let cands = find_csi_candidates(b"a\x1b[31mb\x1b[2J", parser::ESC_NONE, 0, false);
        assert_eq!(cands.len(), 2);
        assert!(cands.iter().all(|c| c.grounded_at_start));
        let strs = find_string_candidates(b"x\x1b]0;t\x07", parser::ESC_NONE, 0, false);
        assert_eq!(strs.len(), 1);
        assert!(strs[0].grounded_at_start);
        // An ESC restart anchors at an ESC the walk was not grounded before
        // (mid-CSI / mid-escape), so the trust shortcut must not fire.
        let cands = find_csi_candidates(b"\x1b[3\x1b[4m", parser::ESC_NONE, 0, false);
        assert_eq!(cands.len(), 1);
        assert!(!cands[0].grounded_at_start);
        // A chunk entered mid-UTF-8: the continuation byte completes the
        // character in both walk and Java, so the following ESC is grounded.
        let cands = find_csi_candidates(b"\xa9\x1b[31m", parser::ESC_NONE, 1, false);
        assert_eq!(cands.len(), 1);
        assert!(cands[0].grounded_at_start);
    }

    #[test]
    fn delegation_failure_never_replays_applied_prefix() {
        // (CopyFail, started) -> nativeAppend return value: 0 = Java byte loop
        // replays the whole chunk, 1 = chunk handled here (never replay).
        // Pre-call failure before anything was applied: safe to fall back (0).
        assert_eq!(
            delegate_fail_action(CopyFail::PreCall, false),
            DelegateFailAction::FallBackToJavaLoop
        );
        // Pre-call failure after earlier segments were applied: never replay (1).
        assert_eq!(
            delegate_fail_action(CopyFail::PreCall, true),
            DelegateFailAction::StopHandled
        );
        // Call failure: applySegments may already have processed a prefix of
        // this segment before Java threw — never replay, started or not (1).
        assert_eq!(
            delegate_fail_action(CopyFail::CallFailed, false),
            DelegateFailAction::StopHandled
        );
        assert_eq!(
            delegate_fail_action(CopyFail::CallFailed, true),
            DelegateFailAction::StopHandled
        );
    }

    #[test]
    fn csi_candidate_excludes_spanning_and_started_before() {
        // Incomplete in this chunk: no candidate.
        assert!(candidates_of(b"\x1b[31").is_empty());
        // Started before this chunk (synced mid-CSI): not eligible (chunk rule).
        assert!(find_csi_candidates(b"31mX", parser::ESC_CSI, 0, false).is_empty());
        // Aborted by CAN: not a completed candidate.
        assert!(candidates_of(b"\x1b[3\x18").is_empty());
        // A private-mode sequence is still located as a candidate (op is None,
        // so the caller delegates it whole to Java).
        let cands = find_csi_candidates(b"\x1b[?25h", parser::ESC_NONE, 0, false);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].op, None);
    }

    // --- Completed in-chunk string sequences (Task 4) ---
    // These tests pin the batch decision surface: only a string sequence
    // anchored at an in-chunk ESC, completed by its terminator in this chunk,
    // and not guarded (OSC 1337; / sixel DCS / started-before) may be applied
    // through the one-entry-per-sequence Java payload entries. Everything
    // else must delegate.

    fn string_candidates_of(data: &[u8]) -> Vec<StringCandidate> {
        find_string_candidates(data, parser::ESC_NONE, 0, false)
    }

    #[test]
    fn string_sequence_osc_bel_and_st_candidates() {
        // BEL-terminated OSC completed in-chunk: unguarded batch candidate,
        // payload slice is everything after `ESC ]` through the BEL.
        let data = b"a\x1b]0;title\x07X";
        let cands = string_candidates_of(data);
        assert_eq!(cands.len(), 1);
        let c = cands[0];
        assert_eq!(c.kind, StringKind::Osc);
        assert_eq!((c.start, c.end, c.payload_start), (1, 11, 3));
        assert!(!c.guarded, "ordinary OSC must be batch-eligible");
        assert_eq!(&data[c.payload_start..c.end], b"0;title\x07");
        // ST-terminated OSC.
        let cands = string_candidates_of(b"\x1b]0;t\x1b\\X");
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].kind, StringKind::Osc);
        assert_eq!((cands[0].start, cands[0].end), (0, 7));
        assert!(!cands[0].guarded);
        // A stray ESC inside OSC is payload (ESC + char both collected by
        // Java); the sequence still completes at the BEL.
        let cands = string_candidates_of(b"\x1b]0;a\x1bZb\x07");
        assert_eq!(cands.len(), 1);
        assert_eq!((cands[0].start, cands[0].end), (0, 9));
        assert!(!cands[0].guarded);
    }

    #[test]
    fn string_sequence_dcs_and_apc_candidates() {
        let cands = string_candidates_of(b"\x1bP+qCo\x1b\\X");
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].kind, StringKind::Dcs);
        assert_eq!(
            (cands[0].start, cands[0].end, cands[0].payload_start),
            (0, 8, 2)
        );
        assert!(!cands[0].guarded);
        let cands = string_candidates_of(b"h\x1b_Gi=1\x1b\\X");
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].kind, StringKind::Apc);
        assert_eq!((cands[0].start, cands[0].end), (1, 9));
        assert!(!cands[0].guarded);
    }

    #[test]
    fn string_sequence_guards_are_flagged_not_batched() {
        // OSC 1337; activates Java's fast OSC path: the candidate is located
        // but flagged guarded, so dispatch must delegate it whole (Task 2).
        let cands = string_candidates_of(b"\x1b]1337;File=x:y\x07Z");
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].kind, StringKind::Osc);
        assert!(cands[0].guarded, "OSC 1337; must never be batch-applied");
        // Sixel DCS (`q` or `P1;P2;P3;q` setup) likewise.
        let cands = string_candidates_of(b"\x1bPq~\x1b\\Z");
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].kind, StringKind::Dcs);
        assert!(cands[0].guarded, "sixel DCS must never be batch-applied");
        let cands = string_candidates_of(b"\x1bP1;2q~\x1b\\Z");
        assert_eq!(cands.len(), 1);
        assert!(cands[0].guarded);
        // A non-sixel `q` (clearing char first) stays batch-eligible.
        let cands = string_candidates_of(b"\x1bP$q~\x1b\\Z");
        assert_eq!(cands.len(), 1);
        assert!(!cands[0].guarded);
    }

    #[test]
    fn string_sequence_excludes_started_before_spanning_and_aborted() {
        // Started before this chunk (parser synced mid-string): chunk rule,
        // never a batch candidate — Task 2 delegation owns the remainder.
        assert!(find_string_candidates(b"0;t\x07", parser::ESC_OSC, 0, false).is_empty());
        assert!(find_string_candidates(b"q\x1b\\", parser::ESC_DCS, 0, false).is_empty());
        assert!(find_string_candidates(b"x\x1b\\", parser::ESC_APC, 0, false).is_empty());
        // Synced in plain ESC with the introducer in this chunk: the ESC
        // anchor is not in this chunk, so still not eligible.
        assert!(find_string_candidates(b"]0;t\x07", parser::ESC, 0, false).is_empty());
        // Spanning: incomplete within this chunk.
        assert!(string_candidates_of(b"\x1b]0;t").is_empty());
        assert!(string_candidates_of(b"\x1bP+qCo\x1b").is_empty());
        // Aborted by CAN in the ordinary path: not a completed sequence.
        assert!(string_candidates_of(b"\x1b]0\x18").is_empty());
        // ESC restart re-anchors: only the restarted OSC is a candidate.
        let cands = string_candidates_of(b"\x1b]0;x\x1b\x1b]1;y\x07");
        assert_eq!(cands.len(), 1);
        assert_eq!((cands[0].start, cands[0].end), (6, 12));
        assert!(!cands[0].guarded);
        // Executed controls between ESC and the introducer (LF here) run in
        // Java per-codepoint, so the sequence delegates instead of batching.
        assert!(string_candidates_of(b"\x1b\n]0;t\x07").is_empty());
        assert!(string_candidates_of(b"\x1b\xc2\x80]0;t\x07").is_empty());
    }

    #[test]
    fn pending_region_accumulates_one_contiguous_range() {
        let mut p = Pending::empty();
        assert!(p.is_empty());
        p.push(3, -2);
        p.push(5, 4);
        p.push(9, -1);
        assert_eq!((p.start, p.end), (3, 10));
        assert_eq!(p.segs, vec![-2, 4, -1]);
        p.clear();
        assert!(p.is_empty());
        p.push(0, 7);
        assert_eq!((p.start, p.end, p.segs.as_slice()), (0, 7, &[7][..]));
    }
}
