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

// Nothing consumes this module until the JNI dispatch task wires `EscapeParser` into
// `nativeAppend`; until then every item is used only by the tests below.
#![allow(dead_code)]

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
/// substate is tracked there; it is private because it is not a Java `mEscapeState` value.
/// `sync` with `ESC_DCS` therefore means "no ESC pending", matching a resync at a delegation
/// boundary, while a `sync` carrying this value (only produced by this parser) preserves it.
const DCS_ESC_PENDING: u8 = 5;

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
}
