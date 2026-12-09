//! Pure escape-sequence parser core mirroring Java's `TerminalEmulator` escape states.
//!
//! Classification/state only: no screening side effects, no JNI, and no persistence across
//! calls beyond the two fields below — `sync` exists so a caller can carry the classification
//! over a chunk boundary in tests, or resync from Java's fields after delegating a sequence
//! to Java. The conservative rule from the crate root applies throughout: never report
//! grounded (`Feed::Ground`, `state == ESC_NONE` with nothing pending) while Java could still
//! be inside a sequence. When in doubt the parser stays in-sequence.
//!
//! State transitions mirror the ordinary (non-fast-path) `processByte`/`processCodePoint`
//! paths (including `doEsc`, `doCsi` and friends) for state purposes, including the intercept
//! order: APC is handled before the code-point switch (CAN/SUB/BEL are payload there), then
//! NUL/BEL/BS/HT/LF/VT/FF/CR/SO/SI leave the state untouched, CAN/SUB abort, ESC restarts or
//! enters string-escape substates, and everything else dispatches on the escape state.
//! Control-argument length overflow (which finishes a sequence in Java) is not tracked.
//!
//! Fast-path sequences are out of scope and must never be Rust-applied: OSC sequences
//! beginning `1337;` (Java `mIsFastPathOsc`) and sixel DCS sequences (Java fast-path DCS)
//! enter argument-dependent Java fast paths that collect CAN/SUB — and, for sixel, BEL and
//! control bytes via `doDcs` — as payload, so Java stays in-sequence where this parser's
//! ordinary path would abort or finish. This parser mirrors only the ordinary path for such
//! sequences; the JNI dispatch and string-sequence tasks must detect them at the start and
//! delegate them whole to Java (never Rust-apply, never resume on parser completion).
//!
//! UTF-8 assembly mirrors `processByte`, including its decode: private accumulators track the
//! decoded value, overlong encodings dispatch as the replacement character (a generic code
//! point `>= 0x80`), and a valid non-overlong decode in U+0080..=U+009F (a C1 control) is
//! ignored exactly as Java does — no dispatch, escape state untouched. The one exception is a
//! character whose prefix arrived via `sync` mid-character: the decode prefix is then unknown,
//! so its completion is never dispatched — the parser conservatively stays in-sequence.

/// Escape processing: not currently in an escape sequence.
pub const ESC_NONE: u8 = 0;
/// Escape processing: have seen an ESC character - proceed to `doEsc`.
pub const ESC: u8 = 1;
/// Escape processing: have seen ESC POUND.
pub const ESC_POUND: u8 = 2;
/// Escape processing: have seen ESC and a character-set-select ( char.
pub const ESC_SELECT_LEFT_PAREN: u8 = 3;
/// Escape processing: have seen ESC and a character-set-select ) char.
pub const ESC_SELECT_RIGHT_PAREN: u8 = 4;
/// Escape processing: `ESC [` or CSI (Control Sequence Introducer).
pub const ESC_CSI: u8 = 6;
/// Escape processing: ESC [ ?
pub const ESC_CSI_QUESTIONMARK: u8 = 7;
/// Escape processing: ESC [ $
pub const ESC_CSI_DOLLAR: u8 = 8;
/// Escape processing: ESC %
pub const ESC_PERCENT: u8 = 9;
/// Escape processing: `ESC ]` for Operating System Command (OSC).
pub const ESC_OSC: u8 = 10;
/// Escape processing: `ESC` received while receiving an OSC command.
pub const ESC_OSC__ESC: u8 = 11;
/// Escape processing: ESC [ >
pub const ESC_CSI_BIGGERTHAN: u8 = 12;
/// Escape processing: `ESC P` for Device Control String (DCS).
pub const ESC_DCS: u8 = 13;
/// Escape processing: CSI ? args, then $.
pub const ESC_CSI_QUESTIONMARK_ARG_DOLLAR: u8 = 14;
/// Escape processing: CSI $ARGS ' '
pub const ESC_CSI_ARGS_SPACE: u8 = 15;
/// Escape processing: CSI $ARGS '*'
pub const ESC_CSI_ARGS_ASTERIX: u8 = 16;
/// Escape processing: CSI "
pub const ESC_CSI_DOUBLE_QUOTE: u8 = 17;
/// Escape processing: CSI '
pub const ESC_CSI_SINGLE_QUOTE: u8 = 18;
/// Escape processing: CSI !
pub const ESC_CSI_EXCLAMATION: u8 = 19;
/// Escape processing: `ESC _` for Application Program Command (APC).
pub const ESC_APC: u8 = 20;
/// Escape processing: `ESC` received while receiving an APC command.
pub const ESC_APC__ESC: u8 = 21;
/// Escape processing: ESC [ <parameter bytes>
pub const ESC_CSI_UNSUPPORTED_PARAMETER_BYTE: u8 = 22;
/// Escape processing: ESC [ <parameter bytes> <intermediate bytes>
pub const ESC_CSI_UNSUPPORTED_INTERMEDIATE_BYTE: u8 = 23;

/// DCS with an ESC pending (Java's separate `ESC_DCS__ESC` boolean flag). Java leaves the
/// value 5 unused between `ESC_SELECT_RIGHT_PAREN` and `ESC_CSI`, so the pending-ESC DCS
/// substate is tracked there; it is crate-private because it is not a Java `mEscapeState` value.
/// `sync` with `ESC_DCS` therefore means "no ESC pending", matching a resync at a delegation
/// boundary, while a `sync` carrying this value (only produced by this parser) preserves it.
pub(crate) const DCS_ESC_PENDING: u8 = 5;

/// Sentinel code point for a completed (or invalid) UTF-8 character: any value Java would
/// dispatch as `>= 0x80` (a decoded character, or U+FFFD for invalid bytes).
const HIGH_CODE_POINT: u16 = 0x100;

/// What one fed byte did to the parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feed {
    /// Consumed in the ground state; the parser is grounded afterwards.
    Ground,
    /// Consumed as part of a sequence (or a pending UTF-8 character); still in-sequence.
    InSequence,
    /// This byte finished a sequence; the parser is grounded afterwards.
    SequenceComplete,
    /// This byte (CAN or SUB) aborted a sequence; the parser is grounded afterwards.
    SequenceAborted,
}

/// Byte-fed escape parser mirroring Java's `mEscapeState`/`mUtf8ToFollow` classification.
pub struct EscapeParser {
    pub state: u8,
    pub utf8_to_follow: u8,
    /// Decoded UTF-8 value accumulated so far (lead masked as in Java's `processByte`).
    utf8_value: u32,
    /// Total bytes of the pending UTF-8 character seen so far (`mUtf8Index` in Java).
    utf8_index: u8,
    /// The pending character's prefix is unknown: it was synced in mid-character, so the
    /// accumulators hold no decode of it. Set by `sync` with `utf8_to_follow > 0`, cleared
    /// when a fresh lead byte starts a character.
    utf8_unknown: bool,
}

impl EscapeParser {
    pub fn new() -> Self {
        Self {
            state: ESC_NONE,
            utf8_to_follow: 0,
            utf8_value: 0,
            utf8_index: 0,
            utf8_unknown: false,
        }
    }

    /// Overwrites both fields from Java's `mEscapeState`/`mUtf8ToFollow` after delegation.
    /// Syncing mid-character marks the pending decode unknown (see the module doc).
    pub fn sync(&mut self, state: u8, utf8_to_follow: u8) {
        self.state = state;
        self.utf8_to_follow = utf8_to_follow;
        self.utf8_value = 0;
        self.utf8_index = 0;
        self.utf8_unknown = utf8_to_follow > 0;
    }

    /// Feeds one byte, mirroring `processByte` (UTF-8 assembly) and then
    /// `processCodePoint` (escape-state dispatch) for state purposes.
    pub fn feed(&mut self, b: u8) -> Feed {
        // Ground-state ASCII fast path: with no escape state and no pending
        // UTF-8 character, every byte below 0x80 except ESC already returns
        // `Ground` with the state untouched in the full dispatch below —
        // printables and DEL take `dispatch_default`'s `ESC_NONE` arm, the C0
        // intercepts (NUL/BEL/BS/HT/LF/VT/FF/CR/SO/SI) take `unchanged()`,
        // and CAN/SUB in the ground state are no-ops. ESC is the only ground
        // byte that changes state (`go_to(ESC)`), so it stays on the slow
        // path, as do all bytes >= 0x80 (UTF-8 assembly / replacement char).
        if self.state == ESC_NONE && self.utf8_to_follow == 0 && b != 0x1B && b < 0x80 {
            return Feed::Ground;
        }
        if self.utf8_to_follow > 0 {
            if b & 0xC0 == 0x80 {
                if !self.utf8_unknown {
                    self.utf8_value = (self.utf8_value << 6) | (b & 0x3F) as u32;
                    self.utf8_index += 1;
                }
                self.utf8_to_follow -= 1;
                if self.utf8_to_follow > 0 {
                    return Feed::InSequence;
                }
                return self.complete_utf8();
            }
            // Not a continuation: Java drops the partial character (emitting U+FFFD, which
            // does not touch the escape state) and reprocesses this byte from scratch.
            self.utf8_to_follow = 0;
            self.utf8_unknown = false;
            self.utf8_index = 0;
            self.utf8_value = 0;
        }
        if b >= 0x80 {
            // Java masks the lead byte by the total character length (2/3/4 bytes).
            let (follow, mask) = match b {
                0xC0..=0xDF => (1, 0x1F),
                0xE0..=0xEF => (2, 0x0F),
                0xF0..=0xF7 => (3, 0x07),
                // Stray continuation or invalid lead: Java dispatches U+FFFD.
                _ => return self.dispatch(HIGH_CODE_POINT),
            };
            self.utf8_to_follow = follow;
            self.utf8_value = (b & mask) as u32;
            self.utf8_index = 1;
            self.utf8_unknown = false;
            Feed::InSequence
        } else {
            self.dispatch(b as u16)
        }
    }

    /// A UTF-8 character just completed (`utf8_to_follow` reached 0): decode outcome mirrors
    /// Java — a valid C1 control is ignored with the state untouched, an unknown synced
    /// prefix is never dispatched, and everything else (including overlong encodings, which
    /// Java replaces with U+FFFD) dispatches as a generic code point `>= 0x80`.
    fn complete_utf8(&mut self) -> Feed {
        let (value, index) = (self.utf8_value, self.utf8_index);
        let unknown = self.utf8_unknown;
        self.utf8_value = 0;
        self.utf8_index = 0;
        self.utf8_unknown = false;
        if unknown {
            return if self.state == ESC_NONE {
                Feed::Ground
            } else {
                Feed::InSequence
            };
        }
        let overlong = (index == 2 && value <= 0x7F)
            || (index == 3 && value < 0x800)
            || (index == 4 && value < 0x1_0000);
        if !overlong && (0x80..=0x9F).contains(&value) {
            return if self.state == ESC_NONE {
                Feed::Ground
            } else {
                Feed::InSequence
            };
        }
        self.dispatch(HIGH_CODE_POINT)
    }

    /// The grounded-or-not result for a code point that leaves the state untouched.
    fn unchanged(&self) -> Feed {
        if self.state == ESC_NONE {
            Feed::Ground
        } else {
            Feed::InSequence
        }
    }

    fn finish(&mut self) -> Feed {
        self.state = ESC_NONE;
        Feed::SequenceComplete
    }

    fn go_to(&mut self, state: u8) -> Feed {
        self.state = state;
        Feed::InSequence
    }

    /// `processCodePoint` dispatch for one code point: an ASCII byte value, or
    /// `HIGH_CODE_POINT` for a completed/invalid UTF-8 character.
    fn dispatch(&mut self, cp: u16) -> Feed {
        // APC is handled before the code-point switch in Java (including CAN/SUB/BEL/ESC).
        match self.state {
            ESC_APC => {
                if cp == 0x1B {
                    return self.go_to(ESC_APC__ESC);
                }
                return Feed::InSequence;
            }
            ESC_APC__ESC => {
                if cp == b'\\' as u16 {
                    return self.finish();
                }
                return self.go_to(ESC_APC);
            }
            _ => {}
        }
        match cp {
            // NUL, BS, HT, LF, VT, FF, CR, SO, SI: act (or not) without touching the state.
            0x00 | 0x08 | 0x09 | 0x0A | 0x0B | 0x0C | 0x0D | 0x0E | 0x0F => self.unchanged(),
            // BEL terminates OSC (`receiveOsc` -> `doOsc` finishes); elsewhere it rings.
            0x07 => {
                if self.state == ESC_OSC {
                    self.finish()
                } else {
                    self.unchanged()
                }
            }
            // CAN / SUB abort any sequence (APC never reaches here; see above).
            0x18 | 0x1A => {
                if self.state == ESC_NONE {
                    Feed::Ground
                } else {
                    self.state = ESC_NONE;
                    Feed::SequenceAborted
                }
            }
            // ESC: pending-ST in DCS, OSC-escape, or a fresh escape sequence elsewhere
            // (including restarting from OSC__ESC, whose state is not ESC_OSC).
            0x1B => match self.state {
                ESC_DCS | DCS_ESC_PENDING => self.go_to(DCS_ESC_PENDING),
                ESC_OSC => self.go_to(ESC_OSC__ESC),
                _ => self.go_to(ESC),
            },
            _ => self.dispatch_default(cp),
        }
    }

    /// The `default:` branch of `processCodePoint`: dispatch on the escape state.
    fn dispatch_default(&mut self, cp: u16) -> Feed {
        match self.state {
            ESC_NONE => Feed::Ground,
            ESC => self.do_esc(cp),
            // One-byte-after-intermediate states: every handled final byte either acts or
            // is unknown, and both finish the sequence in Java.
            ESC_POUND
            | ESC_SELECT_LEFT_PAREN
            | ESC_SELECT_RIGHT_PAREN
            | ESC_PERCENT
            | ESC_CSI_DOLLAR
            | ESC_CSI_EXCLAMATION
            | ESC_CSI_DOUBLE_QUOTE
            | ESC_CSI_SINGLE_QUOTE
            | ESC_CSI_ARGS_SPACE
            | ESC_CSI_ARGS_ASTERIX
            | ESC_CSI_QUESTIONMARK_ARG_DOLLAR => self.finish(),
            ESC_CSI => self.do_csi(cp),
            ESC_CSI_QUESTIONMARK => {
                if cp == b'$' as u16 {
                    self.go_to(ESC_CSI_QUESTIONMARK_ARG_DOLLAR)
                } else if is_parse_arg(cp) {
                    // doCsiQuestionMark falls through to parseArg, which continues.
                    Feed::InSequence
                } else {
                    // 'J'/'K'/'h'/'l'/'n'/'r'/'s' act and finish; anything else is
                    // parseArg's unknownSequence, which also finishes.
                    self.finish()
                }
            }
            ESC_CSI_BIGGERTHAN => {
                if is_parse_arg(cp) {
                    Feed::InSequence
                } else {
                    self.finish()
                }
            }
            ESC_CSI_UNSUPPORTED_PARAMETER_BYTE => {
                if (0x30..=0x3F).contains(&cp) {
                    Feed::InSequence
                } else if (0x20..=0x2F).contains(&cp) {
                    self.go_to(ESC_CSI_UNSUPPORTED_INTERMEDIATE_BYTE)
                } else {
                    self.finish()
                }
            }
            ESC_CSI_UNSUPPORTED_INTERMEDIATE_BYTE => {
                if (0x20..=0x2F).contains(&cp) {
                    Feed::InSequence
                } else {
                    self.finish()
                }
            }
            // OSC payload collects (BEL/ESC/CAN/SUB are intercepted in `dispatch`).
            ESC_OSC => Feed::InSequence,
            ESC_OSC__ESC => {
                if cp == b'\\' as u16 {
                    self.finish()
                } else {
                    self.go_to(ESC_OSC)
                }
            }
            // DCS payload collects; a backslash without a pending ESC is payload too.
            ESC_DCS => Feed::InSequence,
            DCS_ESC_PENDING => {
                if cp == b'\\' as u16 {
                    self.finish()
                } else {
                    self.go_to(ESC_DCS)
                }
            }
            // Unknown state (only via a foreign `sync`): Java's default is unknownSequence.
            _ => self.finish(),
        }
    }

    /// `doEsc`: sub-state introducers continue; every final byte finishes.
    fn do_esc(&mut self, cp: u16) -> Feed {
        match cp {
            x if x == b'#' as u16 => self.go_to(ESC_POUND),
            x if x == b'(' as u16 => self.go_to(ESC_SELECT_LEFT_PAREN),
            x if x == b')' as u16 => self.go_to(ESC_SELECT_RIGHT_PAREN),
            x if x == b'P' as u16 => self.go_to(ESC_DCS),
            x if x == b'[' as u16 => self.go_to(ESC_CSI),
            x if x == b']' as u16 => self.go_to(ESC_OSC),
            x if x == b'_' as u16 => self.go_to(ESC_APC),
            _ => self.finish(),
        }
    }

    /// `doCsi` for state purposes: private/intermediate introducers continue, parameter
    /// bytes (`parseArg`) continue, and final bytes (handled or unknown) finish.
    fn do_csi(&mut self, cp: u16) -> Feed {
        match cp {
            x if x == b'!' as u16 => self.go_to(ESC_CSI_EXCLAMATION),
            x if x == b'"' as u16 => self.go_to(ESC_CSI_DOUBLE_QUOTE),
            x if x == b'\'' as u16 => self.go_to(ESC_CSI_SINGLE_QUOTE),
            x if x == b'$' as u16 => self.go_to(ESC_CSI_DOLLAR),
            x if x == b'*' as u16 => self.go_to(ESC_CSI_ARGS_ASTERIX),
            x if x == b'?' as u16 => self.go_to(ESC_CSI_QUESTIONMARK),
            x if x == b'>' as u16 => self.go_to(ESC_CSI_BIGGERTHAN),
            x if x == b'<' as u16 || x == b'=' as u16 => {
                self.go_to(ESC_CSI_UNSUPPORTED_PARAMETER_BYTE)
            }
            x if x == b' ' as u16 => self.go_to(ESC_CSI_ARGS_SPACE),
            _ if (0x40..=0x7E).contains(&cp) => self.finish(),
            _ if is_parse_arg(cp) => Feed::InSequence,
            _ => self.finish(),
        }
    }
}

/// Whether Java's `parseArg` accepts and continues the sequence on this code point.
fn is_parse_arg(cp: u16) -> bool {
    (b'0' as u16..=b'9' as u16).contains(&cp) || cp == b';' as u16 || cp == b':' as u16
}

// --- Completed-CSI decoding (pure mirror of `doCsi`/`parseArg`/`getArg`) ---

/// Sentinel `CursorPosition` coordinate meaning "this operation does not move
/// that coordinate": CHA (`ESC[nG`) sets only the column, VPA (`ESC[nd`) only
/// the row, while CUP/HVP (`ESC[r;cH/f`) set both. Values derived from CSI
/// parameters are always `>= 0` (or `-1` before defaulting), never `i32::MIN`.
pub const CURSOR_KEEP: i32 = i32::MIN;

/// The operation one completed CSI sequence performs, as far as the native
/// applier reproduces it. `None` from [`csi_op`] means delegate the whole
/// sequence to Java. `CursorPosition(row, col)` holds the raw arguments Java
/// passes to `setCursorPosition(x, y)` as `(y, x)`, i.e. 0-based targets before
/// origin-mode clamping; a coordinate may be [`CURSOR_KEEP`] (see there).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CsiOp {
    CursorUp(i32),
    CursorDown(i32),
    CursorForward(i32),
    CursorBack(i32),
    CursorPosition(i32, i32),
    EraseInDisplay(i32),
    EraseInLine(i32),
    /// SGR (`ESC[...m`) with its parameter list as in Java's `mArgs` (`-1` =
    /// omitted). Carrying the list here is what lets `apply_csi` reproduce
    /// `selectGraphicRendition` from the op alone.
    Sgr(Vec<i32>),
}

/// A completed CSI byte slice split into Java's `doCsi` view of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCsi {
    /// Final byte of the sequence (0x40..=0x7E).
    pub final_byte: u8,
    /// Private marker byte (`?`, `>`, `<`, `=`) when one appears before the
    /// final byte, else 0. Java's `doCsi` transitions on such a byte wherever
    /// it occurs in the parameter area, so any of them makes it a private mode.
    pub private: u8,
    /// `mArgs` exactly as Java's `parseArg` accumulates them: `-1` for omitted,
    /// values capped at 9999, at most 32 slots.
    pub params: Vec<i32>,
    /// Bit `i` set when parameter `i` was introduced by `:` (a sub-parameter).
    pub subparam_mask: u32,
}

/// Splits a completed CSI slice (`ESC [` ... final byte) into its final byte,
/// private marker and Java-`mArgs` parameter list.
///
/// Returns `None` — the caller delegates the slice whole to Java — when the
/// slice is not a plain param/final CSI: a byte before the final byte that
/// Java would treat as an intermediate (`0x20..=0x2F`, which enters an
/// intermediate sub-state at `continueSequence`), an executed control byte,
/// a non-ASCII byte, a second private marker, or a missing/short prefix or
/// final byte outside `0x40..=0x7E`.
pub fn parse_csi(seq: &[u8]) -> Option<ParsedCsi> {
    if seq.len() < 3 || seq[0] != 0x1B || seq[1] != b'[' {
        return None;
    }
    let final_byte = *seq.last()?;
    if !(0x40..=0x7E).contains(&final_byte) {
        return None;
    }
    let body = &seq[2..seq.len() - 1];
    let mut private = 0u8;
    let mut params: Vec<i32> = vec![-1];
    let mut subparam_mask: u32 = 0;
    let mut index = 0usize;
    for &b in body {
        match b {
            b'0'..=b'9' => {
                let digit = (b - b'0') as i32;
                let old = params[index];
                let value = if old < 0 { digit } else { old * 10 + digit };
                params[index] = value.min(9999);
            }
            b';' => {
                if index + 1 < 32 {
                    index += 1;
                    params.push(-1);
                }
            }
            b':' => {
                if index + 1 < 32 {
                    index += 1;
                    params.push(-1);
                    subparam_mask |= 1 << index;
                }
            }
            b'?' | b'>' | b'<' | b'=' => {
                if private != 0 {
                    return None;
                }
                private = b;
            }
            _ => return None,
        }
    }
    Some(ParsedCsi {
        final_byte,
        private,
        params,
        subparam_mask,
    })
}

/// Java's `getArg(index, default, true)`: the stored argument, or `default`
/// when it is omitted (`-1`) or explicitly 0.
fn arg_or_default(params: &[i32], index: usize, default: i32) -> i32 {
    let value = params.get(index).copied().unwrap_or(-1);
    if value <= 0 {
        default
    } else {
        value
    }
}

/// Maps a parsed CSI to the operation the native applier reproduces, mirroring
/// `doCsi`'s argument defaults: cursor motions default 0/omitted to 1, erases
/// default to 0. Any private marker, and every final byte outside
/// CUU/CUD/CUF/CUB/CUP/HVP/CHA/VPA/ED/EL/SGR, returns `None` (delegate).
pub fn csi_op(final_byte: u8, private: u8, params: &[i32]) -> Option<CsiOp> {
    if private != 0 {
        return None;
    }
    match final_byte {
        b'A' => Some(CsiOp::CursorUp(arg_or_default(params, 0, 1))),
        b'B' => Some(CsiOp::CursorDown(arg_or_default(params, 0, 1))),
        b'C' => Some(CsiOp::CursorForward(arg_or_default(params, 0, 1))),
        b'D' => Some(CsiOp::CursorBack(arg_or_default(params, 0, 1))),
        b'H' | b'f' => Some(CsiOp::CursorPosition(
            arg_or_default(params, 0, 1) - 1,
            arg_or_default(params, 1, 1) - 1,
        )),
        b'G' => Some(CsiOp::CursorPosition(
            CURSOR_KEEP,
            arg_or_default(params, 0, 1) - 1,
        )),
        b'd' => Some(CsiOp::CursorPosition(
            arg_or_default(params, 0, 1) - 1,
            CURSOR_KEEP,
        )),
        b'J' => Some(CsiOp::EraseInDisplay(arg_or_default(params, 0, 0))),
        b'K' => Some(CsiOp::EraseInLine(arg_or_default(params, 0, 0))),
        b'm' => Some(CsiOp::Sgr(if params.is_empty() {
            vec![-1]
        } else {
            params.to_vec()
        })),
        _ => None,
    }
}

/// The style state `selectGraphicRendition` mutates (`mForeColor`, `mBackColor`,
/// `mUnderlineColor`, `mEffect` in Java).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SgrState {
    pub fore: i32,
    pub back: i32,
    pub underline: i32,
    pub effect: i32,
}

/// `TextStyle.COLOR_INDEX_FOREGROUND`.
const COLOR_INDEX_FOREGROUND: i32 = 256;
/// `TextStyle.COLOR_INDEX_BACKGROUND`.
const COLOR_INDEX_BACKGROUND: i32 = 257;
/// `TextStyle.NUM_INDEXED_COLORS`.
const NUM_INDEXED_COLORS: i32 = 259;

const EFFECT_BOLD: i32 = 1;
const EFFECT_ITALIC: i32 = 1 << 1;
const EFFECT_UNDERLINE: i32 = 1 << 2;
const EFFECT_BLINK: i32 = 1 << 3;
const EFFECT_INVERSE: i32 = 1 << 4;
const EFFECT_INVISIBLE: i32 = 1 << 5;
const EFFECT_STRIKETHROUGH: i32 = 1 << 6;
const EFFECT_DIM: i32 = 1 << 8;

/// Applies one semicolon-form SGR parameter list to the style state, mirroring
/// `selectGraphicRendition` exactly — including its truncated-extended-color
/// quirks (an unconsumed `2`/`5`/bogus first argument is re-read as a code,
/// an out-of-range RGB still consumes its slots, omitted arguments read as
/// code 0 via `getArg(i, 0, false)`).
///
/// Precondition: the list carries no sub-parameters (`:` forms are delegated
/// whole to Java by the caller), so the loop never skips a sub-parameter and
/// code 4 is always the plain underline set.
pub fn apply_sgr(params: &[i32], st: &mut SgrState) {
    // Java: mArgIndex starts at 0 with mArgs[0] = -1 for an empty list.
    let m_arg_index = if params.is_empty() {
        0
    } else {
        (params.len() - 1).min(31)
    };
    let raw = |i: usize| params.get(i).copied().unwrap_or(-1);
    // getArg(i, 0, false): -1 (omitted) reads as 0, everything else as stored.
    let code_of = |i: usize| {
        let v = raw(i);
        if v < 0 {
            0
        } else {
            v
        }
    };
    let mut i = 0usize;
    while i <= m_arg_index {
        let code = code_of(i);
        match code {
            0 => {
                st.fore = COLOR_INDEX_FOREGROUND;
                st.back = COLOR_INDEX_BACKGROUND;
                st.effect = 0;
            }
            1 => st.effect |= EFFECT_BOLD,
            2 => st.effect |= EFFECT_DIM,
            3 => st.effect |= EFFECT_ITALIC,
            4 => st.effect |= EFFECT_UNDERLINE,
            5 => st.effect |= EFFECT_BLINK,
            7 => st.effect |= EFFECT_INVERSE,
            8 => st.effect |= EFFECT_INVISIBLE,
            9 => st.effect |= EFFECT_STRIKETHROUGH,
            22 => st.effect &= !(EFFECT_BOLD | EFFECT_DIM),
            23 => st.effect &= !EFFECT_ITALIC,
            24 => st.effect &= !EFFECT_UNDERLINE,
            25 => st.effect &= !EFFECT_BLINK,
            27 => st.effect &= !EFFECT_INVERSE,
            28 => st.effect &= !EFFECT_INVISIBLE,
            29 => st.effect &= !EFFECT_STRIKETHROUGH,
            30..=37 => st.fore = code - 30,
            38 | 48 | 58 => {
                if i + 2 <= m_arg_index {
                    let first_arg = raw(i + 1);
                    if first_arg == 2 {
                        if i + 4 <= m_arg_index {
                            let (r, g, b) = (code_of(i + 2), code_of(i + 3), code_of(i + 4));
                            if r <= 255 && g <= 255 && b <= 255 {
                                let argb = 0xFF00_0000u32 as i32 | (r << 16) | (g << 8) | b;
                                match code {
                                    38 => st.fore = argb,
                                    48 => st.back = argb,
                                    _ => st.underline = argb,
                                }
                            }
                            // Out-of-range components: Java finishes+logs only;
                            // the slots are still consumed either way.
                            i += 4;
                        }
                        // Too few RGB arguments: warn-only in Java, no consume.
                    } else if first_arg == 5 {
                        let color = code_of(i + 2);
                        i += 2;
                        if (0..NUM_INDEXED_COLORS).contains(&color) {
                            match code {
                                38 => st.fore = color,
                                48 => st.back = color,
                                _ => st.underline = color,
                            }
                        }
                    }
                    // Any other first argument: finish+log in Java, no consume.
                }
                // code 38/48/58 with fewer than 2 following args: skipped.
            }
            39 => st.fore = COLOR_INDEX_FOREGROUND,
            40..=47 => st.back = code - 40,
            49 => st.back = COLOR_INDEX_BACKGROUND,
            59 => st.underline = COLOR_INDEX_FOREGROUND,
            90..=97 => st.fore = code - 90 + 8,
            100..=107 => st.back = code - 100 + 8,
            _ => {}
        }
        i += 1;
    }
}

/// `TextStyle.encode(fore, back, effect)`: packs colors/effects into a cell
/// style long (9 effect bits; indexed colors in 9 bits at shifts 40/16, or
/// truecolor with the `1<<9`/`1<<10` flags when the top byte is `0xFF`).
pub fn encode_style(fore: i32, back: i32, effect: i32) -> i64 {
    let mut result: i64 = (effect as i64) & 0x1FF;
    if fore as u32 & 0xFF00_0000 == 0xFF00_0000 {
        result |= (1 << 9) | (((fore as i64) & 0x00FF_FFFF) << 40);
    } else {
        result |= ((fore as i64) & 0x1FF) << 40;
    }
    if back as u32 & 0xFF00_0000 == 0xFF00_0000 {
        result |= (1 << 10) | (((back as i64) & 0x00FF_FFFF) << 16);
    } else {
        result |= ((back as i64) & 0x1FF) << 16;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use Feed::{Ground, InSequence, SequenceAborted, SequenceComplete};

    /// Feeds `bytes` byte-by-byte on one parser, and again split at every position into two
    /// chunks (fresh parser for the second chunk, `sync` carry-over between chunks). Both runs
    /// must produce `expected` and end grounded (`ESC_NONE`, no UTF-8 pending), matching where
    /// Java's `processCodePoint` ends for these streams.
    fn run(name: &str, bytes: &[u8], expected: &[Feed]) {
        let mut whole = EscapeParser::new();
        let whole_feeds: Vec<Feed> = bytes.iter().map(|&b| whole.feed(b)).collect();
        assert_eq!(whole_feeds, expected, "{name}: byte-by-byte feeds");
        assert_eq!(whole.state, ESC_NONE, "{name}: final state");
        assert_eq!(whole.utf8_to_follow, 0, "{name}: final utf8_to_follow");

        for split in 0..=bytes.len() {
            let mut first = EscapeParser::new();
            let mut feeds: Vec<Feed> = bytes[..split].iter().map(|&b| first.feed(b)).collect();
            let (state, utf8) = (first.state, first.utf8_to_follow);
            let mut second = EscapeParser::new();
            second.sync(state, utf8);
            feeds.extend(bytes[split..].iter().map(|&b| second.feed(b)));
            assert_eq!(feeds, expected, "{name}: split at {split}");
            assert_eq!(
                second.state, ESC_NONE,
                "{name}: split at {split} final state"
            );
            assert_eq!(
                second.utf8_to_follow, 0,
                "{name}: split at {split} final utf8_to_follow"
            );
        }
    }

    #[test]
    fn java_constant_values() {
        // Copied verbatim from TerminalEmulator.java (ESC_* constants).
        assert_eq!(ESC_NONE, 0);
        assert_eq!(ESC, 1);
        assert_eq!(ESC_POUND, 2);
        assert_eq!(ESC_SELECT_LEFT_PAREN, 3);
        assert_eq!(ESC_SELECT_RIGHT_PAREN, 4);
        assert_eq!(ESC_CSI, 6);
        assert_eq!(ESC_CSI_QUESTIONMARK, 7);
        assert_eq!(ESC_CSI_DOLLAR, 8);
        assert_eq!(ESC_PERCENT, 9);
        assert_eq!(ESC_OSC, 10);
        assert_eq!(ESC_OSC__ESC, 11);
        assert_eq!(ESC_CSI_BIGGERTHAN, 12);
        assert_eq!(ESC_DCS, 13);
        assert_eq!(ESC_CSI_QUESTIONMARK_ARG_DOLLAR, 14);
        assert_eq!(ESC_CSI_ARGS_SPACE, 15);
        assert_eq!(ESC_CSI_ARGS_ASTERIX, 16);
        assert_eq!(ESC_CSI_DOUBLE_QUOTE, 17);
        assert_eq!(ESC_CSI_SINGLE_QUOTE, 18);
        assert_eq!(ESC_CSI_EXCLAMATION, 19);
        assert_eq!(ESC_APC, 20);
        assert_eq!(ESC_APC__ESC, 21);
        assert_eq!(ESC_CSI_UNSUPPORTED_PARAMETER_BYTE, 22);
        assert_eq!(ESC_CSI_UNSUPPORTED_INTERMEDIATE_BYTE, 23);
    }

    #[test]
    fn ground_ascii_fast_path() {
        // Every non-ESC ASCII byte from the ground state (no UTF-8 pending) is
        // `Ground` with both fields unchanged; ESC still starts a sequence.
        for b in 0u8..0x80 {
            let mut p = EscapeParser::new();
            let feed = p.feed(b);
            if b == 0x1B {
                assert_eq!(feed, InSequence, "ESC must leave the ground state");
                assert_eq!(p.state, ESC);
            } else {
                assert_eq!(feed, Ground, "byte {b:#04x} must feed as Ground");
                assert_eq!(
                    (p.state, p.utf8_to_follow),
                    (ESC_NONE, 0),
                    "byte {b:#04x} must not change state"
                );
            }
        }
        // The fast path also holds after a sync into the ground state, and
        // must not fire while a UTF-8 character is pending or a sequence is
        // open (both stay on the ordinary dispatch).
        let mut p = EscapeParser::new();
        p.sync(ESC_NONE, 0);
        assert_eq!(p.feed(b'a'), Ground);
        p.sync(ESC_NONE, 1);
        assert_eq!(
            p.feed(b'a'),
            Ground,
            "dropped partial char reprocesses grounded"
        );
        assert_eq!(p.utf8_to_follow, 0);
        let mut p = EscapeParser::new();
        for &bb in b"\x1b[" {
            p.feed(bb);
        }
        assert_eq!(
            p.feed(b'3'),
            InSequence,
            "CSI bytes must not take the fast path"
        );
    }

    #[test]
    fn new_and_sync() {
        let mut p = EscapeParser::new();
        assert_eq!((p.state, p.utf8_to_follow), (ESC_NONE, 0));
        p.sync(ESC_CSI_QUESTIONMARK, 2);
        assert_eq!((p.state, p.utf8_to_follow), (ESC_CSI_QUESTIONMARK, 2));
        p.sync(ESC_NONE, 0);
        assert_eq!((p.state, p.utf8_to_follow), (ESC_NONE, 0));
    }

    #[test]
    fn streams() {
        // (name, bytes, expected feeds). Expected values hand-derived from
        // TerminalEmulator.processCodePoint / processByte.
        let cases: &[(&str, &[u8], &[Feed])] = &[
            // CSI final byte between ground text.
            (
                "csi final",
                b"a\x1b[31mb",
                &[
                    Ground,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                    Ground,
                ],
            ),
            // CSI ? private marker, digits continue, 'h' completes.
            (
                "csi ?",
                b"\x1b[?25h",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // CSI > private marker; ';' and digits continue via parseArg.
            (
                "csi >",
                b"\x1b[>41;320c",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // CSI $ intermediate (via doCsi '$'), then final 'r'.
            (
                "csi $",
                b"\x1b[12$r",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // CSI space intermediate, then final 'q'.
            (
                "csi space",
                b"\x1b[5 q",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // CSI * intermediate, then final 'x'.
            (
                "csi *",
                b"\x1b[3*x",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // CSI " intermediate, then final 'q'.
            (
                "csi double quote",
                b"\x1b[1\"q",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // CSI ' intermediate, then final '}'.
            (
                "csi single quote",
                b"\x1b[2'}",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // OSC terminated by BEL.
            (
                "osc bel",
                b"\x1b]0;title\x07",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // OSC terminated by ST (ESC \).
            (
                "osc st",
                b"\x1b]0;x\x1b\\",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // OSC containing a stray ESC not followed by '\': string continues.
            (
                "osc stray esc",
                b"\x1b]0;a\x1bZb\x07",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // DCS terminated by ST.
            (
                "dcs st",
                b"\x1bP1$q\x1b\\",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // Backslash inside DCS without a preceding ESC is payload.
            (
                "dcs payload backslash",
                b"\x1bP\\x\x1b\\",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // BEL inside DCS (pending ESC) neither terminates nor clears the ESC.
            (
                "dcs bel keeps esc",
                b"\x1bPq\x1b\x07\\",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // APC terminated by ST.
            (
                "apc st",
                b"\x1b_gh\x1b\\",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // APC containing a stray ESC not followed by '\': string continues.
            (
                "apc stray esc",
                b"\x1b_a\x1bZb\x1b\\",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // CAN/SUB inside APC are payload (early APC path), not aborts.
            (
                "apc sub payload",
                b"\x1b_a\x1a\x1b\\",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // Two-byte ESC sequence.
            (
                "two-byte esc",
                b"a\x1bcb",
                &[Ground, InSequence, SequenceComplete, Ground],
            ),
            // Charset designations take one more byte.
            (
                "charset left",
                b"\x1b(Bx",
                &[InSequence, InSequence, SequenceComplete, Ground],
            ),
            (
                "charset right",
                b"\x1b)0",
                &[InSequence, InSequence, SequenceComplete],
            ),
            // ESC %: Java's doEsc has no '%' case (ESC_PERCENT is never entered), so
            // '%' finishes an unknown sequence and 'G' is ground text.
            (
                "esc percent",
                b"\x1b%G",
                &[InSequence, SequenceComplete, Ground],
            ),
            // ESC # 8 pound sequence.
            (
                "esc pound",
                b"\x1b#8",
                &[InSequence, InSequence, SequenceComplete],
            ),
            // CAN aborts a CSI.
            (
                "can aborts csi",
                b"\x1b[3\x18x",
                &[InSequence, InSequence, InSequence, SequenceAborted, Ground],
            ),
            // SUB aborts an OSC.
            (
                "sub aborts osc",
                b"\x1b]0\x1ay",
                &[InSequence, InSequence, InSequence, SequenceAborted, Ground],
            ),
            // CAN in the ground state is a no-op.
            ("can ground", b"a\x18b", &[Ground, Ground, Ground]),
            // Unsupported CSI parameter byte '<', then digits, then final.
            (
                "csi unsupported param",
                b"\x1b[<12m",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // Unsupported CSI parameter byte '=', digits, intermediate '"', final.
            (
                "csi unsupported inter",
                b"\x1b[=1\"p",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // ESC inside CSI restarts the escape sequence.
            (
                "csi esc restart",
                b"\x1b[3\x1b[4m",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // ESC ESC inside OSC: the second ESC restarts (state ESC_OSC__ESC != ESC_OSC).
            (
                "osc esc esc restart",
                b"\x1b]0\x1b\x1b[31m",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // LF inside CSI executes but does not end the sequence.
            (
                "csi lf inside",
                b"\x1b[3\nm",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // UTF-8 lead + continuation in the ground state.
            (
                "utf8 ground",
                b"a\xc3\xa9b",
                &[Ground, InSequence, Ground, Ground],
            ),
            // Three-byte UTF-8 character.
            (
                "utf8 three-byte",
                b"\xe2\x82\xac",
                &[InSequence, InSequence, Ground],
            ),
            // Non-continuation after a lead byte: replacement char, byte reprocessed.
            ("utf8 bad continuation", b"\xc3(", &[InSequence, Ground]),
            // Stray continuation byte dispatches the replacement char.
            ("utf8 stray continuation", b"\x80x", &[Ground, Ground]),
            // Lead byte inside CSI, then 'm' (not a continuation): reprocessed as CSI final.
            (
                "utf8 in csi",
                b"\x1b[\xc3m",
                &[InSequence, InSequence, InSequence, SequenceComplete],
            ),
            // UTF-8 payload inside OSC, terminated by BEL.
            (
                "utf8 in osc",
                b"\x1b]\xc3\xa9\x07",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // Decoded C1 controls (U+0080, U+009F) are ignored by Java: grounded stays
            // grounded, escape states are retained.
            ("c1 ground 80", b"\xc2\x80", &[InSequence, Ground]),
            ("c1 ground 9f", b"\xc2\x9f", &[InSequence, Ground]),
            // C1 inside CSI is ignored; the sequence completes only at the final byte.
            (
                "c1 in csi",
                b"\x1b[3\xc2\x801m",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // C1 inside the one-byte ESC state is ignored; 'c' then completes.
            (
                "c1 in esc",
                b"\x1b\xc2\x9fc",
                &[InSequence, InSequence, InSequence, SequenceComplete],
            ),
            // C1 inside OSC__ESC retains the pending substate; '\' still terminates.
            (
                "c1 in osc esc",
                b"\x1b]0\x1b\xc2\x80\\",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
            // C1 inside DCS with ESC pending retains the pending substate likewise.
            (
                "c1 in dcs pending",
                b"\x1bPq\x1b\xc2\x80\\",
                &[
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    InSequence,
                    SequenceComplete,
                ],
            ),
        ];
        for &(name, bytes, expected) in cases {
            run(name, bytes, expected);
        }
    }

    #[test]
    fn c1_inside_csi_retains_state_until_final() {
        let mut p = EscapeParser::new();
        for &b in b"\x1b[3" {
            assert_eq!(p.feed(b), InSequence);
        }
        assert_eq!(p.state, ESC_CSI);
        assert_eq!(p.feed(0xC2), InSequence);
        assert_eq!(p.feed(0x80), InSequence, "C1 completion must not dispatch");
        assert_eq!(p.state, ESC_CSI, "C1 must leave the CSI state untouched");
        assert_eq!(p.utf8_to_follow, 0);
        assert_eq!(p.feed(b'1'), InSequence);
        assert_eq!(p.feed(b'm'), SequenceComplete);
        assert_eq!(p.state, ESC_NONE);
    }

    #[test]
    fn overlong_in_csi_dispatches_as_generic() {
        // C0 80 decodes overlong to U+0000; Java replaces it with U+FFFD, which finishes
        // the CSI as an unknown sequence (the generic high-code-point path).
        let mut p = EscapeParser::new();
        let feeds: Vec<Feed> = b"\x1b[\xc0\x80".iter().map(|&b| p.feed(b)).collect();
        assert_eq!(
            feeds,
            [InSequence, InSequence, InSequence, SequenceComplete]
        );
        assert_eq!(p.state, ESC_NONE);
    }

    #[test]
    fn four_byte_in_csi_dispatches_as_generic() {
        // U+1F600 inside CSI: a generic character >= 0x80, finishing the sequence.
        let mut p = EscapeParser::new();
        let feeds: Vec<Feed> = b"\x1b[\xf0\x9f\x98\x80"
            .iter()
            .map(|&b| p.feed(b))
            .collect();
        assert_eq!(
            feeds,
            [
                InSequence,
                InSequence,
                InSequence,
                InSequence,
                InSequence,
                SequenceComplete
            ]
        );
        assert_eq!(p.state, ESC_NONE);
    }

    #[test]
    fn synced_mid_utf8_completion_is_not_dispatched() {
        // Prefix unknown after sync: completion stays in-sequence, state untouched.
        let mut p = EscapeParser::new();
        p.sync(ESC_CSI, 1);
        assert_eq!(p.feed(0x80), InSequence);
        assert_eq!(p.state, ESC_CSI);
        assert_eq!(p.utf8_to_follow, 0);

        let mut p = EscapeParser::new();
        p.sync(ESC_CSI, 2);
        assert_eq!(p.feed(0x80), InSequence);
        assert_eq!(p.feed(0x80), InSequence);
        assert_eq!(p.state, ESC_CSI);
        assert_eq!(p.utf8_to_follow, 0);

        // Grounded unknown completion reports Ground (nothing pending, state untouched).
        let mut p = EscapeParser::new();
        p.sync(ESC_NONE, 1);
        assert_eq!(p.feed(0x80), Ground);
        assert_eq!(p.state, ESC_NONE);
    }

    // --- CSI op decoding (Task 3) ---
    // Expected values hand-derived from TerminalEmulator.getArg/doCsi and
    // selectGraphicRendition: getArg(idx, default, treatZeroAsDefault=true)
    // returns default when the stored arg is -1 (omitted) or 0.

    #[test]
    fn csi_op_cursor_defaults() {
        // Missing params and explicit 0 both default to 1 for cursor movements.
        assert_eq!(csi_op(b'A', 0, &[]), Some(CsiOp::CursorUp(1)));
        assert_eq!(csi_op(b'A', 0, &[-1]), Some(CsiOp::CursorUp(1)));
        assert_eq!(csi_op(b'A', 0, &[0]), Some(CsiOp::CursorUp(1)));
        assert_eq!(csi_op(b'A', 0, &[3]), Some(CsiOp::CursorUp(3)));
        assert_eq!(csi_op(b'B', 0, &[]), Some(CsiOp::CursorDown(1)));
        assert_eq!(csi_op(b'B', 0, &[0]), Some(CsiOp::CursorDown(1)));
        assert_eq!(csi_op(b'C', 0, &[2]), Some(CsiOp::CursorForward(2)));
        assert_eq!(csi_op(b'D', 0, &[-1]), Some(CsiOp::CursorBack(1)));
        assert_eq!(csi_op(b'D', 0, &[0]), Some(CsiOp::CursorBack(1)));
    }

    #[test]
    fn csi_op_cursor_position() {
        // CUP/HVP: CursorPosition(row_arg - 1, col_arg - 1), each defaulting to 1.
        assert_eq!(csi_op(b'H', 0, &[]), Some(CsiOp::CursorPosition(0, 0)));
        assert_eq!(csi_op(b'H', 0, &[0, 0]), Some(CsiOp::CursorPosition(0, 0)));
        assert_eq!(csi_op(b'H', 0, &[3]), Some(CsiOp::CursorPosition(2, 0)));
        assert_eq!(csi_op(b'H', 0, &[3, 5]), Some(CsiOp::CursorPosition(2, 4)));
        assert_eq!(csi_op(b'f', 0, &[2, 4]), Some(CsiOp::CursorPosition(1, 3)));
        // CHA ('G') keeps the row; VPA ('d') keeps the column (CURSOR_KEEP).
        assert_eq!(
            csi_op(b'G', 0, &[]),
            Some(CsiOp::CursorPosition(CURSOR_KEEP, 0))
        );
        assert_eq!(
            csi_op(b'G', 0, &[7]),
            Some(CsiOp::CursorPosition(CURSOR_KEEP, 6))
        );
        assert_eq!(
            csi_op(b'd', 0, &[5]),
            Some(CsiOp::CursorPosition(4, CURSOR_KEEP))
        );
        assert_eq!(
            csi_op(b'd', 0, &[0]),
            Some(CsiOp::CursorPosition(0, CURSOR_KEEP))
        );
    }

    #[test]
    fn csi_op_erase_defaults() {
        // Erase args use getArg0(0): omitted and explicit 0 both mean 0.
        assert_eq!(csi_op(b'J', 0, &[]), Some(CsiOp::EraseInDisplay(0)));
        assert_eq!(csi_op(b'J', 0, &[0]), Some(CsiOp::EraseInDisplay(0)));
        assert_eq!(csi_op(b'J', 0, &[-1]), Some(CsiOp::EraseInDisplay(0)));
        assert_eq!(csi_op(b'J', 0, &[2]), Some(CsiOp::EraseInDisplay(2)));
        assert_eq!(csi_op(b'K', 0, &[]), Some(CsiOp::EraseInLine(0)));
        assert_eq!(csi_op(b'K', 0, &[1]), Some(CsiOp::EraseInLine(1)));
        assert_eq!(csi_op(b'K', 0, &[2]), Some(CsiOp::EraseInLine(2)));
    }

    #[test]
    fn csi_op_private_and_unknown_delegate() {
        // Any private marker delegates the whole sequence to Java.
        assert_eq!(csi_op(b'h', b'?', &[25]), None);
        assert_eq!(csi_op(b'A', b'?', &[1]), None);
        assert_eq!(csi_op(b'm', b'?', &[31]), None);
        assert_eq!(csi_op(b'c', b'>', &[0]), None);
        assert_eq!(csi_op(b'm', b'<', &[1]), None);
        assert_eq!(csi_op(b'm', b'=', &[1]), None);
        // Unknown / uncovered final bytes delegate (insert/delete lines and chars,
        // scroll regions, mode setting, tabulation, HPR/HPA, CNL/CPL, ...).
        for &f in b"@EFILMPSTXZ`abceghlnrstupq" {
            assert_eq!(csi_op(f, 0, &[1]), None, "final byte {}", f as char);
        }
    }

    #[test]
    fn csi_op_sgr_params() {
        assert_eq!(csi_op(b'm', 0, &[0]), Some(CsiOp::Sgr(vec![0])));
        assert_eq!(csi_op(b'm', 0, &[1, 34]), Some(CsiOp::Sgr(vec![1, 34])));
        assert_eq!(
            csi_op(b'm', 0, &[38, 5, 208]),
            Some(CsiOp::Sgr(vec![38, 5, 208]))
        );
        // Empty (ESC[m in Java: one omitted arg) normalizes to a single -1.
        assert_eq!(csi_op(b'm', 0, &[]), Some(CsiOp::Sgr(vec![-1])));
        assert_eq!(csi_op(b'm', 0, &[-1]), Some(CsiOp::Sgr(vec![-1])));
    }

    #[test]
    fn parse_csi_splits_completed_sequences() {
        let p = parse_csi(b"\x1b[1;34m").expect("sgr");
        assert_eq!(p.final_byte, b'm');
        assert_eq!(p.private, 0);
        assert_eq!(p.params, vec![1, 34]);
        assert_eq!(p.subparam_mask, 0);

        let p = parse_csi(b"\x1b[m").expect("empty sgr");
        assert_eq!(p.final_byte, b'm');
        assert_eq!(p.params, vec![-1]);

        let p = parse_csi(b"\x1b[;31m").expect("leading omitted");
        assert_eq!(p.params, vec![-1, 31]);

        let p = parse_csi(b"\x1b[2;5H").expect("cup");
        assert_eq!(p.final_byte, b'H');
        assert_eq!(p.params, vec![2, 5]);

        // Private markers are reported (csi_op then delegates).
        let p = parse_csi(b"\x1b[?25h").expect("private");
        assert_eq!(p.final_byte, b'h');
        assert_eq!(p.private, b'?');
        assert_eq!(p.params, vec![25]);

        let p = parse_csi(b"\x1b[>41;320c").expect("bigger-than");
        assert_eq!(p.private, b'>');
        assert_eq!(p.params, vec![41, 320]);

        // Colon separators mark sub-parameters, indices as in Java's mArgs.
        let p = parse_csi(b"\x1b[38:2::255:0:0m").expect("colon rgb");
        assert_eq!(p.params, vec![38, 2, -1, 255, 0, 0]);
        assert_ne!(p.subparam_mask, 0);

        let p = parse_csi(b"\x1b[4:3m").expect("colon underline");
        assert_eq!(p.params, vec![4, 3]);
        assert_eq!(p.subparam_mask, 1 << 1);
    }

    #[test]
    fn parse_csi_caps_params_like_java() {
        // parseArg caps every value at 9999.
        let p = parse_csi(b"\x1b[12345A").expect("cap");
        assert_eq!(p.params, vec![9999]);
        // More than 32 slots: separators stop advancing at index 31 and the
        // remaining digits fold into the last slot, exactly as parseArg does.
        let mut seq = b"\x1b[".to_vec();
        for _ in 0..40 {
            seq.extend_from_slice(b"1;");
        }
        seq.push(b'A');
        let p = parse_csi(&seq).expect("many params");
        assert_eq!(p.params.len(), 32);
        assert_eq!(
            csi_op(p.final_byte, p.private, &p.params),
            Some(CsiOp::CursorUp(1))
        );
    }

    #[test]
    fn parse_csi_rejects_intermediate_and_unsupported_bytes() {
        // Intermediate bytes (0x20..=0x2F) before the final byte: Java enters an
        // intermediate sub-state, so the slice is not a plain parameter list.
        assert_eq!(parse_csi(b"\x1b[12$r"), None);
        assert_eq!(parse_csi(b"\x1b[5 q"), None);
        assert_eq!(parse_csi(b"\x1b[1!p"), None);
        assert_eq!(parse_csi(b"\x1b[2'q"), None);
        assert_eq!(parse_csi(b"\x1b[3*x"), None);
        // An executed control byte inside the sequence (LF) leaves state untouched
        // in Java but has a side effect Rust must not skip: delegate.
        assert_eq!(parse_csi(b"\x1b[3\n1m"), None);
        // Not a completed CSI slice at all.
        assert_eq!(parse_csi(b"\x1b[31"), None);
        assert_eq!(parse_csi(b"[31m"), None);
        assert_eq!(parse_csi(b"\x1b[31\xc3\xa9"), None);
        assert_eq!(parse_csi(b""), None);
    }

    // --- SGR application (mirrors selectGraphicRendition, semicolon forms) ---

    fn sgr_state() -> SgrState {
        SgrState {
            fore: 256,
            back: 257,
            underline: 256,
            effect: 0,
        }
    }

    #[test]
    fn csi_sgr_basic_codes() {
        // ESC[m (omitted arg) and ESC[0m both reset via getArg(i, 0, false).
        let mut st = SgrState {
            fore: 1,
            back: 2,
            underline: 3,
            effect: 0x1FF,
        };
        apply_sgr(&[-1], &mut st);
        assert_eq!((st.fore, st.back, st.effect), (256, 257, 0));
        // Reset does not touch the underline color in Java.
        assert_eq!(st.underline, 3);

        let mut st = sgr_state();
        apply_sgr(&[1, 3, 4, 9], &mut st);
        assert_eq!(st.effect, 1 | 2 | 4 | 64);
        apply_sgr(&[22, 24], &mut st);
        assert_eq!(st.effect, 2 | 64);
        apply_sgr(&[23, 29], &mut st);
        assert_eq!(st.effect, 0);
        apply_sgr(&[2, 5, 7, 8], &mut st);
        assert_eq!(st.effect, 256 | 8 | 16 | 32);
        apply_sgr(&[25, 27, 28], &mut st);
        assert_eq!(st.effect, 256);

        // Standard and bright colors, defaults.
        apply_sgr(&[31, 42], &mut st);
        assert_eq!((st.fore, st.back), (1, 2));
        apply_sgr(&[91, 103], &mut st);
        assert_eq!((st.fore, st.back), (9, 11));
        apply_sgr(&[39, 49], &mut st);
        assert_eq!((st.fore, st.back), (256, 257));
        apply_sgr(&[58, 5, 9, 59], &mut st);
        assert_eq!(st.underline, 256);
    }

    #[test]
    fn csi_sgr_extended_colors() {
        let mut st = sgr_state();
        apply_sgr(&[38, 5, 208], &mut st);
        assert_eq!(st.fore, 208);
        apply_sgr(&[48, 5, 0], &mut st);
        assert_eq!(st.back, 0);
        // Out-of-range index is warn-only in Java: color unchanged.
        apply_sgr(&[38, 5, 259], &mut st);
        assert_eq!(st.fore, 208);
        // 24-bit form.
        apply_sgr(&[38, 2, 255, 16, 0], &mut st);
        assert_eq!(st.fore, 0xFF00_0000u32 as i32 | (255 << 16) | (16 << 8));
        apply_sgr(&[48, 2, 1, 2, 3], &mut st);
        assert_eq!(st.back, 0xFF00_0000u32 as i32 | (1 << 16) | (2 << 8) | 3);
        // Out-of-range RGB: Java logs/finishes the sequence but still consumes
        // the five slots; the color is unchanged and parsing continues.
        apply_sgr(&[38, 2, 256, 0, 0, 1], &mut st);
        assert_eq!(st.fore, 0xFF00_0000u32 as i32 | (255 << 16) | (16 << 8));
        assert_ne!(st.effect & 1, 0, "trailing bold must still apply");
    }

    #[test]
    fn csi_sgr_quirky_truncated_forms() {
        let mut st = sgr_state();
        // Too few RGB args: Java warns and does NOT consume the "2", so the
        // following iterations read 2 as DIM and 255 as an unknown code.
        apply_sgr(&[38, 2, 255], &mut st);
        assert_eq!(st.fore, 256);
        assert_ne!(st.effect & 256, 0, "the unconsumed 2 sets DIM");
        // 38 at the very end: i+2 > mArgIndex, skipped entirely.
        let mut st = sgr_state();
        apply_sgr(&[1, 38], &mut st);
        assert_eq!((st.fore, st.effect), (256, 1));
        // Invalid first extended argument: Java finishes the sequence (no color
        // set) and keeps looping, so the bogus argument is read as a code next.
        let mut st = sgr_state();
        apply_sgr(&[38, 1], &mut st);
        assert_eq!(st.fore, 256);
        assert_ne!(st.effect & 1, 0, "the unconsumed 1 sets BOLD");
        // An omitted extended index reads as 0 via getArg(i, 0, false).
        let mut st = sgr_state();
        apply_sgr(&[38, 5, -1], &mut st);
        assert_eq!(st.fore, 0);
    }

    #[test]
    fn csi_style_encode_matches_textstyle() {
        // TextStyle.NORMAL: indexed default fg/bg, no effects.
        assert_eq!(encode_style(256, 257, 0), (256i64 << 40) | (257i64 << 16));
        // Indexed colors and effect bits (effect masked to 9 bits as in Java).
        assert_eq!(
            encode_style(1, 2, 1 | 256 | (1 << 12)),
            (1i64 << 40) | (2i64 << 16) | 1 | 256
        );
        // Truecolor: 0xFF000000 top byte sets the truecolor flags.
        let fore = 0xFF00_0000u32 as i32 | (255 << 16) | (16 << 8);
        let back = 0xFF00_0000u32 as i32 | 7;
        assert_eq!(
            encode_style(fore, back, 0),
            (1i64 << 9) | (0xFF1000i64 << 40) | (1i64 << 10) | (7i64 << 16)
        );
    }
}
