//! Rust fast path for the Termux terminal emulator.
//!
//! Java owns the screen buffer, the escape-sequence state machine and the pty. This crate only
//! takes the common case: a chunk of output in the ground state is scanned in Rust and split into
//! "printable ASCII run" and "everything else" segments, handed back to Java in one call
//! (`applySegments`). Runs are emitted directly, and every other byte (control, escape, non-ASCII,
//! invalid UTF-8) goes through Java's existing `processByte`, so the original state machine stays
//! the single source of truth and the byte order is exactly the original loop's.
//!
//! The escape tracker below only decides when it is safe to fast-path; it must never report
//! "ground state" while Java's `mEscapeState` is not `ESC_NONE`. When in doubt it stays unsafe.

use jni::objects::{JByteArray, JCharArray, JClass, JFieldID, JLongArray, JMethodID, JObject, JObjectArray, JValue};
use jni::signature::{Primitive, ReturnType};
use jni::sys::{jboolean, jchar, jint, jlong};
use jni::JNIEnv;

/// Java is in the ground state and no UTF-8 sequence is pending: the fast path may start.
const GROUND: u8 = 0;
/// An ESC (or an ESC with intermediate bytes) was just seen.
const AFTER_ESC: u8 = 1;
/// Inside a CSI sequence (`ESC [`), until a final byte 0x40..=0x7E.
const CSI: u8 = 2;
/// Inside an OSC string (`ESC ]`), terminated by BEL or ST.
const OSC: u8 = 3;
/// An ESC was seen inside an OSC string.
const OSC_ESC: u8 = 4;
/// Inside a DCS string (`ESC P`), terminated by ST.
const DCS: u8 = 5;
/// An ESC was seen inside a DCS string.
const DCS_ESC: u8 = 6;
/// Inside an APC/PM/SOS string (`ESC _ ^ X`), terminated by ST.
const APC: u8 = 7;
/// An ESC was seen inside an APC string.
const APC_ESC: u8 = 8;

/// One step of the conservative escape tracker. Returns the next state.
///
/// It mirrors Java's terminators (BEL for OSC, ST for strings, CAN/SUB abort, CSI final byte) and
/// otherwise stays unsafe. A wrong guess here can only ever cost speed, never correctness: it
/// never returns `GROUND` while Java could still be inside a sequence.
#[inline]
fn track(state: u8, b: u8) -> u8 {
    match state {
        GROUND => {
            if b == 0x1B {
                AFTER_ESC
            } else {
                GROUND
            }
        }
        AFTER_ESC => match b {
            0x20..=0x2F => AFTER_ESC, // Intermediate bytes: the sequence continues.
            b'[' => CSI,
            b']' => OSC,
            b'P' => DCS,
            b'_' | b'^' | b'X' => APC,
            0x1B => AFTER_ESC,
            _ => GROUND, // Final byte of a two-byte sequence.
        },
        CSI => match b {
            0x1B => AFTER_ESC,
            0x18 | 0x1A => GROUND, // CAN/SUB abort the sequence.
            0x40..=0x7E => GROUND, // Final byte.
            _ => CSI,
        },
        OSC => match b {
            0x07 => GROUND, // BEL terminates OSC.
            0x1B => OSC_ESC,
            0x18 | 0x1A => GROUND,
            _ => OSC,
        },
        OSC_ESC => match b {
            b'\\' => GROUND,
            0x1B => OSC_ESC,
            0x18 | 0x1A => GROUND,
            _ => OSC, // Not ST: the string continues.
        },
        DCS => match b {
            0x1B => DCS_ESC,
            0x18 | 0x1A => GROUND,
            _ => DCS,
        },
        DCS_ESC => match b {
            b'\\' => GROUND,
            0x1B => DCS_ESC,
            0x18 | 0x1A => GROUND,
            _ => DCS,
        },
        APC => match b {
            0x1B => APC_ESC,
            0x18 | 0x1A => GROUND,
            _ => APC,
        },
        APC_ESC => match b {
            b'\\' => GROUND,
            0x1B => APC_ESC,
            0x18 | 0x1A => GROUND,
            _ => APC,
        },
        _ => AFTER_ESC,
    }
}

/// Whether `b` is a printable byte in the ground state: Java's `processCodePoint` sends every
/// `b >= 32` to `emitCodePoint`. DEL (0x7F) is left out: its display width is not 1, so the row
/// writer cannot take its fast path.
#[inline]
fn is_printable(b: u8) -> bool {
    (0x20..=0x7E).contains(&b)
}

/// UTF-8 continuation bytes still expected after `b` is processed as a fresh byte, exactly as
/// Java's `processByte` would set `mUtf8ToFollow`.
#[inline]
fn utf8_follow(b: u8) -> u8 {
    match b {
        0xC0..=0xDF => 1,
        0xE0..=0xEF => 2,
        0xF0..=0xF7 => 3,
        _ => 0,
    }
}

/// Appends `buffer[0..length]` to the emulator.
///
/// `clean` is true when Java is in `ESC_NONE` with no pending UTF-8 sequence; otherwise this
/// returns `false` and Java runs its own byte loop. Returns `true` when the whole chunk was
/// processed here.
#[no_mangle]
pub extern "system" fn Java_com_termux_terminal_TerminalCore_nativeAppend<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    emulator: JObject<'local>,
    buffer: JByteArray<'local>,
    length: jint,
    clean: jboolean,
) -> jboolean {
    let len = length.max(0) as usize;
    if len == 0 {
        return 1;
    }
    if clean != 1 {
        return 0;
    }

    let class = match env.get_object_class(&emulator) {
        Ok(c) => c,
        Err(_) => return 0,
    };
    let apply_id = match env.get_method_id(&class, "applySegments", "([B[I)V") {
        Ok(id) => id,
        Err(_) => return 0,
    };
    let _ = env.delete_local_ref(class);

    // SAFETY: the array is only read and released without copying back when `elements` drops.
    let elements =
        match unsafe { env.get_array_elements(&buffer, jni::objects::ReleaseMode::NoCopyBack) } {
            Ok(e) => e,
            Err(_) => return 0,
        };
    // SAFETY: `elements` pins the Java byte array for as long as it lives, the VM guarantees at
    // least `len` bytes (Java passes the array's length), and the slice is only read.
    let data: &[u8] = unsafe { std::slice::from_raw_parts(elements.as_ptr() as *const u8, len) };

    // Split the chunk: positive segment = printable ASCII run, negative = bytes for processByte.
    let mut segments: Vec<i32> = Vec::new();
    let mut run: i32 = 0;
    let mut state = GROUND;
    let mut pending: u8 = 0;
    for &b in data {
        let fast = state == GROUND && pending == 0 && is_printable(b);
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
        state = track(state, b);
        if pending > 0 {
            if b & 0xC0 == 0x80 {
                pending -= 1;
            } else {
                // Java resets the sequence and reprocesses this byte from scratch.
                pending = utf8_follow(b);
            }
        } else if b >= 0x80 {
            pending = utf8_follow(b);
        }
    }
    if run > 0 {
        segments.push(run);
    }

    let seg_array = match env.new_int_array(segments.len() as i32) {
        Ok(a) => a,
        Err(_) => return 1,
    };
    if env.set_int_array_region(&seg_array, 0, &segments).is_err() {
        let _ = env.delete_local_ref(seg_array);
        return 1;
    }
    // SAFETY: `apply_id` is applySegments(byte[], int[]) of this class, and the arguments match
    // its signature.
    let r = unsafe {
        env.call_method_unchecked(
            &emulator,
            apply_id,
            ReturnType::Primitive(Primitive::Void),
            &[
                JValue::Object(&buffer).as_jni(),
                JValue::Object(&seg_array).as_jni(),
            ],
        )
    };
    let _ = env.delete_local_ref(seg_array);
    if r.is_err() {
        return 1;
    }
    1
}

/// Reads an int field through a cached field id.
fn get_i(env: &mut JNIEnv, obj: &JObject, id: JFieldID) -> Option<i32> {
    // `id` belongs to obj's class and is an int field.
    env.get_field_unchecked(obj, id, ReturnType::Primitive(Primitive::Int))
        .ok()
        .and_then(|v| v.i().ok())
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
    about: JFieldID,
    screen: JFieldID,
    last_emitted: JFieldID,
    lines: JFieldID,
    total_rows: JFieldID,
    first_row: JFieldID,
    text: JFieldID,
    style: JFieldID,
    wide: JFieldID,
    emit: JMethodID,
    slow: JMethodID,
}

static IDS: std::sync::OnceLock<Ids> = std::sync::OnceLock::new();

/// Looks the ids up (once) inside a JNI call.
fn init_ids(env: &mut JNIEnv) -> Option<Ids> {
    if let Some(ids) = IDS.get() {
        return Some(*ids);
    }
    let emu_class = env.find_class("com/termux/terminal/TerminalEmulator").ok()?;
    let screen_class = env.find_class("com/termux/terminal/TerminalBuffer").ok()?;
    let row_class = env.find_class("com/termux/terminal/TerminalRow").ok()?;
    let found = Ids {
        cursor_row: env.get_field_id(&emu_class, "mCursorRow", "I").ok()?,
        cursor_col: env.get_field_id(&emu_class, "mCursorCol", "I").ok()?,
        right: env.get_field_id(&emu_class, "mRightMargin", "I").ok()?,
        about: env.get_field_id(&emu_class, "mAboutToAutoWrap", "Z").ok()?,
        screen: env
            .get_field_id(&emu_class, "mScreen", "Lcom/termux/terminal/TerminalBuffer;")
            .ok()?,
        last_emitted: env.get_field_id(&emu_class, "mLastEmittedCodePoint", "I").ok()?,
        lines: env
            .get_field_id(&screen_class, "mLines", "[Lcom/termux/terminal/TerminalRow;")
            .ok()?,
        total_rows: env.get_field_id(&screen_class, "mTotalRows", "I").ok()?,
        first_row: env.get_field_id(&screen_class, "mScreenFirstRow", "I").ok()?,
        text: env.get_field_id(&row_class, "mText", "[C").ok()?,
        style: env.get_field_id(&row_class, "mStyle", "[J").ok()?,
        wide: env
            .get_field_id(&row_class, "mHasNonOneWidthOrSurrogateChars", "Z")
            .ok()?,
        emit: env.get_method_id(&emu_class, "emitCodePoint", "(I)V").ok()?,
        slow: env.get_method_id(&emu_class, "emitAsciiRunSlow", "([BII)V").ok()?,
    };
    let _ = IDS.set(found);
    IDS.get().copied()
}

/// Writes a run of printable ASCII (0x20..=0x7E) straight into the Java row arrays.
///
/// The Java fields stay authoritative: cursor, row objects and the wrap flag are read from Java,
/// and every case the fast path cannot reproduce exactly (the last column, a pending autowrap, an
/// unallocated row, a row with wide characters, any JNI error) is handed back to Java's own
/// `emitCodePoint`, after which the local state is re-read. Returns the number of bytes processed;
/// Java finishes the rest with `emitCodePoint`.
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
                let all = unsafe { std::slice::from_raw_parts(elements.as_ptr() as *const u8, off + len) };
                all[off..off + len].to_vec()
            }
            Err(_) => return 0,
        }
    };

    let screen = match get_o(&mut env, &emulator, ids.screen) {
        Some(s) => s,
        None => return 0,
    };
    let lines = match get_o(&mut env, &screen, ids.lines) {
        Some(l) => JObjectArray::from(l),
        None => return 0,
    };
    let total_rows = get_i(&mut env, &screen, ids.total_rows).unwrap_or(0);
    let mut first_row = get_i(&mut env, &screen, ids.first_row).unwrap_or(0);
    if total_rows <= 0 {
        return 0;
    }
    let mut col = get_i(&mut env, &emulator, ids.cursor_col).unwrap_or(0);
    let mut row = get_i(&mut env, &emulator, ids.cursor_row).unwrap_or(0);
    let mut right = get_i(&mut env, &emulator, ids.right).unwrap_or(0);
    let mut about = get_z(&mut env, &emulator, ids.about).unwrap_or(false);
    if right <= 1 {
        return 0;
    }

    let mut row_obj: Option<JObject<'local>> = None;
    let mut row_index: i32 = -1;
    let mut i = 0usize;
    let mut last_written: Option<u8> = None;
    let mut dirty_cursor = false;

    while i < len {
        let b = data[i];
        if col >= right - 1 || about {
            // Last column or pending wrap: Java owns this character (and any scroll). Flush the
            // cursor first so emitCodePoint sees the position this run reached.
            if dirty_cursor {
                set_i(&mut env, &emulator, ids.cursor_col, col);
                set_z(&mut env, &emulator, ids.about, false);
                dirty_cursor = false;
            }
            // SAFETY: `ids.emit` is emitCodePoint(int) of this class, called with one code point.
            let r = unsafe {
                env.call_method_unchecked(
                    &emulator,
                    ids.emit,
                    ReturnType::Primitive(Primitive::Void),
                    &[JValue::Int(b as i32).as_jni()],
                )
            };
            if r.is_err() {
                return i as jint;
            }
            col = get_i(&mut env, &emulator, ids.cursor_col).unwrap_or(col);
            row = get_i(&mut env, &emulator, ids.cursor_row).unwrap_or(row);
            right = get_i(&mut env, &emulator, ids.right).unwrap_or(right);
            about = get_z(&mut env, &emulator, ids.about).unwrap_or(false);
            // A wrap at the bottom scrolls the ring buffer: the row mapping changed.
            first_row = get_i(&mut env, &screen, ids.first_row).unwrap_or(first_row);
            row_obj = None;
            row_index = -1;
            last_written = None;
            i += 1;
            continue;
        }
        if row_index != row {
            let internal = {
                let x = first_row + row;
                if x < 0 {
                    total_rows + x
                } else {
                    x % total_rows
                }
            };
            let fetched = match env.get_object_array_element(&lines, internal) {
                Ok(o) => o,
                Err(_) => return i as jint,
            };
            if fetched.is_null() {
                // Not allocated yet: let Java allocate through setChar, then retry.
                if dirty_cursor {
                    set_i(&mut env, &emulator, ids.cursor_col, col);
                    set_z(&mut env, &emulator, ids.about, false);
                    dirty_cursor = false;
                }
                // SAFETY: as above, emitCodePoint(int).
                if unsafe {
                    env.call_method_unchecked(
                        &emulator,
                        ids.emit,
                        ReturnType::Primitive(Primitive::Void),
                        &[JValue::Int(b as i32).as_jni()],
                    )
                }
                .is_err()
                {
                    return i as jint;
                }
                col = get_i(&mut env, &emulator, ids.cursor_col).unwrap_or(col);
                row = get_i(&mut env, &emulator, ids.cursor_row).unwrap_or(row);
                about = get_z(&mut env, &emulator, ids.about).unwrap_or(false);
                first_row = get_i(&mut env, &screen, ids.first_row).unwrap_or(first_row);
                last_written = None;
                i += 1;
                continue;
            }
            if get_z(&mut env, &fetched, ids.wide).unwrap_or(true) {
                // The row takes the slow setChar path: hand the rest of the run to Java.
                // SAFETY: `ids.slow` is emitAsciiRunSlow(byte[], int, int) of this class, and the
                // range is inside the array.
                let _ = unsafe {
                    env.call_method_unchecked(
                        &emulator,
                        ids.slow,
                        ReturnType::Primitive(Primitive::Void),
                        &[
                            JValue::Object(&buffer).as_jni(),
                            JValue::Int((off + i) as i32).as_jni(),
                            JValue::Int((len - i) as i32).as_jni(),
                        ],
                    )
                };
                return len as jint;
            }
            row_obj = Some(fetched);
            row_index = row;
        }
        let n = std::cmp::min(len - i, (right - 1 - col) as usize);
        let text = match row_obj.as_ref().and_then(|r| get_o(&mut env, r, ids.text)) {
            Some(t) => JCharArray::from(t),
            None => return i as jint,
        };
        // SAFETY: the array is pinned only for the writes; on drop the changes are copied back.
        if let Ok(elements) = unsafe { env.get_array_elements(&text, jni::objects::ReleaseMode::CopyBack) } {
            // SAFETY: the array has at least `col + n` slots (col < right - 1 <= mColumns and the
            // row text array is at least mColumns long), and it is only written while pinned.
            let dst = unsafe { std::slice::from_raw_parts_mut(elements.as_ptr(), col as usize + n) };
            for k in 0..n {
                dst[col as usize + k] = data[i + k] as jchar;
            }
        }
        let styles = match row_obj.as_ref().and_then(|r| get_o(&mut env, r, ids.style)) {
            Some(st) => JLongArray::from(st),
            None => return i as jint,
        };
        // SAFETY: as for mText: pinned for the writes only, indices inside the array.
        if let Ok(elements) = unsafe { env.get_array_elements(&styles, jni::objects::ReleaseMode::CopyBack) } {
            // SAFETY: mStyle is at least mColumns long, and col + n <= right - 1 < mColumns.
            let dst = unsafe { std::slice::from_raw_parts_mut(elements.as_ptr(), col as usize + n) };
            for k in 0..n {
                dst[col as usize + k] = style;
            }
        }
        last_written = Some(data[i + n - 1]);
        dirty_cursor = true;
        col += n as i32;
        i += n;
    }
    if dirty_cursor {
        set_i(&mut env, &emulator, ids.cursor_col, col);
        set_z(&mut env, &emulator, ids.about, false);
        if let Some(last) = last_written {
            set_i(&mut env, &emulator, ids.last_emitted, last as i32);
        }
    }
    len as jint
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(data: &[u8]) -> (Vec<u8>, Vec<i32>) {
        let mut out = Vec::new();
        let mut segments = Vec::new();
        let mut run = 0i32;
        let mut state = GROUND;
        let mut pending = 0u8;
        for &b in data {
            let fast = state == GROUND && pending == 0 && is_printable(b);
            if fast {
                out.push(b);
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
            out.push(b);
            state = track(state, b);
            if pending > 0 {
                if b & 0xC0 == 0x80 {
                    pending -= 1;
                } else {
                    pending = utf8_follow(b);
                }
            } else if b >= 0x80 {
                pending = utf8_follow(b);
            }
        }
        if run > 0 {
            segments.push(run);
        }
        (out, segments)
    }

    #[test]
    fn plain_text_is_one_run() {
        let (out, segs) = scan(b"hello");
        assert_eq!(out, b"hello");
        assert_eq!(segs, vec![5]);
    }

    #[test]
    fn csi_is_slow_between_runs() {
        let (out, segs) = scan(b"a\x1b[31mb");
        assert_eq!(out, b"a\x1b[31mb");
        assert_eq!(segs, vec![1, -5, 1]);
    }

    #[test]
    fn plain_text_is_ground() {
        assert_eq!(track(GROUND, b'a'), GROUND);
        assert_eq!(track(GROUND, b'\n'), GROUND);
    }

    #[test]
    fn csi_ends_at_final_byte() {
        let mut s = GROUND;
        for &b in b"\x1b[31m" {
            s = track(s, b);
        }
        assert_eq!(s, GROUND);
        s = track(GROUND, 0x1B);
        s = track(s, b'[');
        s = track(s, b'3');
        assert_eq!(s, CSI);
    }

    #[test]
    fn charset_designator_keeps_sequence_open() {
        // ESC ) 0 is a three-byte sequence: the '0' is not text.
        let mut s = GROUND;
        for &b in b"\x1b)0" {
            s = track(s, b);
        }
        assert_eq!(s, GROUND);
        assert_eq!(track(track(GROUND, 0x1B), b')'), AFTER_ESC);
    }

    #[test]
    fn osc_bel_and_st() {
        let mut s = GROUND;
        for &b in b"\x1b]0;title\x07" {
            s = track(s, b);
        }
        assert_eq!(s, GROUND);
        let mut s = GROUND;
        for &b in b"\x1b]0;title\x1b\\" {
            s = track(s, b);
        }
        assert_eq!(s, GROUND);
    }

    #[test]
    fn dcs_bel_is_not_a_terminator() {
        // BEL inside DCS is payload, not a terminator.
        let mut s = GROUND;
        for &b in b"\x1bPq\x07" {
            s = track(s, b);
        }
        assert_ne!(s, GROUND);
    }

    #[test]
    fn stray_backslash_inside_string_is_payload() {
        // ESC _ some ESC _ \ apc ESC \ : only the last ESC \ terminates.
        let mut s = GROUND;
        for &b in b"\x1b_some\x13\x1b_\\apc#end\x1b\\" {
            s = track(s, b);
        }
        assert_eq!(s, GROUND);
        let mut s = GROUND;
        for &b in b"\x1b_some\x1b_\\apc" {
            s = track(s, b);
        }
        assert_eq!(s, APC);
    }

    #[test]
    fn two_byte_escape() {
        let mut s = GROUND;
        s = track(s, 0x1B);
        s = track(s, b'c');
        assert_eq!(s, GROUND);
    }

    #[test]
    fn utf8_bytes_stay_slow_until_complete() {
        // "é" is C3 A9, then "a" is fast again.
        let (out, segs) = scan(b"\xc3\xa9a");
        assert_eq!(out, b"\xc3\xa9a");
        assert_eq!(segs, vec![-2, 1]);
    }
}
