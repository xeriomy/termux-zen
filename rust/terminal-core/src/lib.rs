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
//!
//! A fast run may also carry CR / LF / VT / FF: in the ground state those are cursor motion and
//! scrolling only, which `nativeRunCells` reproduces inline (see ADR-011) and otherwise hands to
//! Java's `processCodePoint`. Every other byte still goes through Java's `processByte`.

mod parser;

use jni::objects::{
    JByteArray, JCharArray, JClass, JFieldID, JLongArray, JMethodID, JObject, JObjectArray, JValue,
};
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

/// Bytes the run writer handles itself in the ground state: printable ASCII plus CR, LF, VT and
/// FF. In the ground state CR is "cursor to left margin" and LF/VT/FF are `doLinefeed` (cursor
/// down, scrolling at the bottom margin); both are reproduced in `nativeRunCells`.
#[inline]
fn is_fast_byte(b: u8) -> bool {
    is_printable(b) || b == b'\r' || (0x0A..=0x0C).contains(&b)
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

    // Split the chunk: positive segment = fast run (printable ASCII + CR/LF/VT/FF), negative =
    // bytes for processByte.
    let mut segments: Vec<i32> = Vec::new();
    let mut run: i32 = 0;
    let mut state = GROUND;
    let mut pending: u8 = 0;
    for &b in data {
        let fast = state == GROUND && pending == 0 && is_fast_byte(b);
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
    row_clear: JMethodID,
    emit: JMethodID,
    process_cp: JMethodID,
    slow: JMethodID,
}

/// `DECSET_BIT_AUTOWRAP` in TerminalEmulator (`1 << 3`): pending-wrap behaviour is on.
const DECSET_BIT_AUTOWRAP: i32 = 1 << 3;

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
        row_clear: env.get_method_id(&row_class, "clear", "(J)V").ok()?,
        emit: env
            .get_method_id(&emu_class, "emitCodePoint", "(I)V")
            .ok()?,
        process_cp: env
            .get_method_id(&emu_class, "processCodePoint", "(I)V")
            .ok()?,
        slow: env
            .get_method_id(&emu_class, "emitAsciiRunSlow", "([BII)V")
            .ok()?,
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
    /// Lazy-load flags: most segments never scroll or wrap, so the margin/scroll fields are
    /// only read when a CR, LF or boundary actually needs them (see the `ensure_*` helpers).
    margins_loaded: bool,
    autowrap_loaded: bool,
    buf_dims_loaded: bool,
    counters_loaded: bool,
}

/// Entry read: only the fields every run needs. Margin, autowrap, buffer-dimension and
/// scroll-counter fields are loaded lazily by the `ensure_*` helpers when a CR, LF, boundary
/// or scroll actually needs them, so a plain text segment costs the same reads as before.
fn read_state<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject,
    ids: &Ids,
    screen: &JObject,
    st: &mut RunState,
) {
    st.row = get_i(env, emu, ids.cursor_row).unwrap_or(st.row);
    st.col = get_i(env, emu, ids.cursor_col).unwrap_or(st.col);
    st.right = get_i(env, emu, ids.right).unwrap_or(st.right);
    st.about = get_z(env, emu, ids.about).unwrap_or(st.about);
    st.total_rows = get_i(env, screen, ids.total_rows).unwrap_or(st.total_rows);
    st.first_row = get_i(env, screen, ids.first_row).unwrap_or(st.first_row);
}

fn ensure_margins(env: &mut JNIEnv, emu: &JObject, ids: &Ids, st: &mut RunState) {
    if st.margins_loaded {
        return;
    }
    st.left = get_i(env, emu, ids.left).unwrap_or(st.left);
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
    st.autowrap = get_i(env, emu, ids.dec_flags)
        .map(|f| f & DECSET_BIT_AUTOWRAP != 0)
        .unwrap_or(st.autowrap);
    st.autowrap_loaded = true;
}

fn ensure_buf_dims(env: &mut JNIEnv, screen: &JObject, ids: &Ids, st: &mut RunState) {
    if st.buf_dims_loaded {
        return;
    }
    st.buf_rows = get_i(env, screen, ids.buf_rows).unwrap_or(st.buf_rows);
    st.buf_cols = get_i(env, screen, ids.buf_cols).unwrap_or(st.buf_cols);
    st.buf_dims_loaded = true;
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

/// Writes the mirrored cursor (and any pending inline-scroll fields) back to Java so a
/// delegate call sees the position and ring state this run reached.
fn flush_cursor(
    env: &mut JNIEnv,
    emu: &JObject,
    screen: &JObject,
    ids: &Ids,
    st: &mut RunState,
    last_written: Option<u8>,
) {
    set_i(env, emu, ids.cursor_col, st.col);
    set_i(env, emu, ids.cursor_row, st.row);
    set_z(env, emu, ids.about, st.about);
    if let Some(last) = last_written {
        set_i(env, emu, ids.last_emitted, last as i32);
    }
    if st.scroll_dirty {
        set_i(env, emu, ids.scroll_counter, st.scroll_counter);
        set_i(env, screen, ids.first_row, st.first_row);
        set_i(env, screen, ids.active_transcript, st.active_transcript);
        st.scroll_dirty = false;
    }
}

/// Re-reads after a Java delegate only the fields a ground-state delegate can change: cursor,
/// pending-wrap flag, scroll counter and the ring. Margins, decset flags, dimensions and the
/// screen identity cannot change without an escape sequence, and escapes never reach a
/// delegate from here (they are slow segments handled by Java between runs).
fn read_state_after_delegate<'local>(
    env: &mut JNIEnv<'local>,
    emu: &JObject,
    ids: &Ids,
    screen: &JObject,
    st: &mut RunState,
) {
    st.row = get_i(env, emu, ids.cursor_row).unwrap_or(st.row);
    st.col = get_i(env, emu, ids.cursor_col).unwrap_or(st.col);
    st.about = get_z(env, emu, ids.about).unwrap_or(st.about);
    st.first_row = get_i(env, screen, ids.first_row).unwrap_or(st.first_row);
    if st.counters_loaded {
        st.scroll_counter = get_i(env, emu, ids.scroll_counter).unwrap_or(st.scroll_counter);
        st.active_transcript =
            get_i(env, screen, ids.active_transcript).unwrap_or(st.active_transcript);
    }
}

/// The currently fetched row and its arrays, with their local refs owned until invalidated.
struct RowCache<'local> {
    obj: Option<JObject<'local>>,
    text: Option<JCharArray<'local>>,
    style: Option<JLongArray<'local>>,
    index: i32,
}

impl<'local> RowCache<'local> {
    fn empty() -> Self {
        Self {
            obj: None,
            text: None,
            style: None,
            index: -1,
        }
    }

    fn invalidate(&mut self, env: &JNIEnv) {
        if let Some(o) = self.obj.take() {
            let _ = env.delete_local_ref(o);
        }
        if let Some(t) = self.text.take() {
            let _ = env.delete_local_ref(t);
        }
        if let Some(s) = self.style.take() {
            let _ = env.delete_local_ref(s);
        }
        self.index = -1;
    }
}

/// Seeds the row cache with a just-cleared blank row (its wide flag is known false after
/// `clear`), saving a ring fetch for the next write. Consumes the row reference either way.
fn seed_row_cache<'local>(
    env: &mut JNIEnv<'local>,
    blank: JObject<'local>,
    ids: &Ids,
    st: &RunState,
    cache: &mut RowCache<'local>,
) {
    let text = get_o(env, &blank, ids.text);
    let styles = get_o(env, &blank, ids.style);
    match (text, styles) {
        (Some(t), Some(s)) => {
            cache.obj = Some(blank);
            cache.text = Some(JCharArray::from(t));
            cache.style = Some(JLongArray::from(s));
            cache.index = st.row;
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
    lines: &JObjectArray<'local>,
    ids: &Ids,
    st: &RunState,
    cache: &mut RowCache<'local>,
) -> Fetch {
    if cache.index == st.row && cache.obj.is_some() {
        return if cache.text.is_some() {
            Fetch::Ready
        } else {
            Fetch::Wide
        };
    }
    cache.invalidate(env);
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
    cache.obj = Some(obj);
    cache.text = Some(JCharArray::from(t));
    cache.style = Some(JLongArray::from(s));
    cache.index = st.row;
    Fetch::Ready
}

/// Writes `bytes` at `col` of the cached row: chars into mText, `style` into mStyle.
fn write_cells(env: &mut JNIEnv, cache: &RowCache, col: i32, bytes: &[u8], style: jlong) -> bool {
    let n = bytes.len();
    if n == 0 {
        return true;
    }
    let Some(text) = cache.text.as_ref() else {
        return false;
    };
    // SAFETY: the array is pinned only for the writes; on drop the changes are copied back.
    let pinned = unsafe { env.get_array_elements(text, jni::objects::ReleaseMode::CopyBack) };
    let Ok(elements) = pinned else {
        return false;
    };
    {
        // SAFETY: col + n is inside the row (the caller bounds it by the right margin, and the
        // text array is at least mColumns long), and it is only written while pinned.
        let dst = unsafe { std::slice::from_raw_parts_mut(elements.as_ptr(), col as usize + n) };
        for k in 0..n {
            dst[col as usize + k] = bytes[k] as jchar;
        }
    }
    drop(elements);
    let Some(styles) = cache.style.as_ref() else {
        return false;
    };
    // SAFETY: as for mText: pinned for the writes only, indices inside the array.
    let pinned = unsafe { env.get_array_elements(styles, jni::objects::ReleaseMode::CopyBack) };
    let Ok(elements) = pinned else {
        return false;
    };
    // SAFETY: mStyle is at least mColumns long, and col + n <= right margin <= mColumns.
    let dst = unsafe { std::slice::from_raw_parts_mut(elements.as_ptr(), col as usize + n) };
    for k in 0..n {
        dst[col as usize + k] = style;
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

/// Whether the whole-screen scroll can be done by the ring bump alone: no margins anywhere, so
/// both `blockCopyLinesDown` calls are empty and the emulator takes its `scrollDownOneLine`
/// branch instead of the horizontal-margin block copy.
fn scroll_safe(st: &RunState) -> bool {
    st.left == 0
        && st.right == st.emu_cols
        && st.top == 0
        && st.bottom == st.emu_rows
        && st.buf_cols == st.emu_cols
        && st.buf_rows == st.emu_rows
        && st.total_rows > 0
        && st.emu_rows > 0
}

/// Pre-checks an inline scroll without mutating anything: the blank row that the scroll would
/// clear must already exist (Java would allocate it) and must not carry a terminal bitmap
/// (Java would first remove scrolled-out bitmaps). Returns the blank row and the new first row.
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
    let blank_internal = internal_row(new_first, st.bottom - 1, st.total_rows);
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

/// Applies the inline scroll pre-checked by `scroll_precheck`: updates the mirrored scroll
/// counter, ring position and transcript count (written back by the next flush), then blanks
/// the newly exposed bottom row by calling Java's own `TerminalRow.clear`, whose
/// `Arrays.fill` needs no array pinning from here. The blank row reference stays with the
/// caller, which seeds the row cache with it.
fn apply_scroll(
    env: &mut JNIEnv,
    ids: &Ids,
    st: &mut RunState,
    blank_obj: &JObject,
    new_first: i32,
    style: jlong,
) -> bool {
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

/// Writes a fast run (printable ASCII plus CR/LF/VT/FF in the ground state) straight into the
/// Java row arrays, doing linefeeds, pending wraps and whole-screen scrolls inline.
///
/// The Java fields stay authoritative: cursor, margins, row objects and flags are read from
/// Java, and every case the fast path cannot reproduce exactly (scroll regions, horizontal
/// margins, a bitmap row, an unallocated blank row, a row with wide characters, any JNI error)
/// is handed back to Java (`emitCodePoint` / `processCodePoint` / `emitAsciiRunSlow`), after
/// which the local state is re-read. Returns the number of bytes processed; Java finishes the
/// rest with `processCodePoint`.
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

    let Some(screen) = get_o(&mut env, &emulator, ids.screen) else {
        return 0;
    };
    let Some(lines_obj) = get_o(&mut env, &screen, ids.lines) else {
        let _ = env.delete_local_ref(screen);
        return 0;
    };
    let lines = JObjectArray::from(lines_obj);
    let mut st = RunState::default();
    read_state(&mut env, &emulator, &ids, &screen, &mut st);
    if st.total_rows <= 0 || st.right <= 1 {
        let _ = env.delete_local_ref(screen);
        let _ = env.delete_local_ref(lines);
        return 0;
    }

    let mut cache = RowCache::empty();
    let mut i = 0usize;
    let mut last_written: Option<u8> = None;
    let mut dirty = false;

    'outer: while i < len {
        let b = data[i];
        if b == b'\r' {
            // Ground-state CR: setCursorCol(mLeftMargin), which also clears the wrap flag.
            ensure_margins(&mut env, &emulator, &ids, &mut st);
            st.col = st.left;
            st.about = false;
            dirty = true;
            i += 1;
            continue;
        }
        if b == b'\n' || b == 0x0B || b == 0x0C {
            ensure_margins(&mut env, &emulator, &ids, &mut st);
            match linefeed_action(st.row, st.emu_rows, st.bottom) {
                Linefeed::MoveRow(new_row) => {
                    st.row = new_row;
                    st.about = false;
                    dirty = true;
                }
                Linefeed::Nothing => {}
                Linefeed::ScrollThenRow(new_row) => {
                    match scroll_precheck(&mut env, &emulator, &screen, &lines, &ids, &mut st) {
                        Some((blank_obj, new_first)) => {
                            let ok =
                                apply_scroll(&mut env, &ids, &mut st, &blank_obj, new_first, style);
                            cache.invalidate(&env);
                            st.row = new_row;
                            st.about = false;
                            dirty = true;
                            if ok {
                                seed_row_cache(&mut env, blank_obj, &ids, &st, &mut cache);
                            } else {
                                let _ = env.delete_local_ref(blank_obj);
                                // The scroll is applied; consume this byte rather than redo it.
                                i += 1;
                                break 'outer;
                            }
                        }
                        None => {
                            flush_cursor(&mut env, &emulator, &screen, &ids, &mut st, last_written);
                            // SAFETY: `ids.process_cp` is processCodePoint(int) of this class.
                            let r = unsafe {
                                env.call_method_unchecked(
                                    &emulator,
                                    ids.process_cp,
                                    ReturnType::Primitive(Primitive::Void),
                                    &[JValue::Int(b as i32).as_jni()],
                                )
                            };
                            if r.is_err() {
                                break 'outer;
                            }
                            read_state_after_delegate(&mut env, &emulator, &ids, &screen, &mut st);
                            cache.invalidate(&env);
                            dirty = false;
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
        if st.col < 0 || st.col > st.right - 1 {
            flush_cursor(&mut env, &emulator, &screen, &ids, &mut st, last_written);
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
                break 'outer;
            }
            read_state_after_delegate(&mut env, &emulator, &ids, &screen, &mut st);
            cache.invalidate(&env);
            last_written = None;
            dirty = false;
            i += 1;
            continue;
        }
        if st.col == st.right - 1 {
            ensure_autowrap(&mut env, &emulator, &ids, &mut st);
        }
        if st.autowrap && st.about && st.col == st.right - 1 {
            // Pending wrap: setLineWrap, back to the left margin, down one row or a scroll,
            // exactly as emitCodePoint does before writing this character.
            ensure_margins(&mut env, &emulator, &ids, &mut st);
            let needs_scroll = !(st.row + 1 < st.bottom);
            let mut pending_blank = None;
            if needs_scroll {
                pending_blank =
                    scroll_precheck(&mut env, &emulator, &screen, &lines, &ids, &mut st);
                if pending_blank.is_none() {
                    flush_cursor(&mut env, &emulator, &screen, &ids, &mut st, last_written);
                    // SAFETY: `ids.emit` is emitCodePoint(int) of this class.
                    let r = unsafe {
                        env.call_method_unchecked(
                            &emulator,
                            ids.emit,
                            ReturnType::Primitive(Primitive::Void),
                            &[JValue::Int(b as i32).as_jni()],
                        )
                    };
                    if r.is_err() {
                        break 'outer;
                    }
                    read_state_after_delegate(&mut env, &emulator, &ids, &screen, &mut st);
                    cache.invalidate(&env);
                    last_written = None;
                    dirty = false;
                    i += 1;
                    continue;
                }
            }
            match fetch_row(&mut env, &lines, &ids, &st, &mut cache) {
                Fetch::Ready | Fetch::Wide => {
                    if let Some(row_obj) = cache.obj.as_ref() {
                        set_z(&mut env, row_obj, ids.line_wrap, true);
                    }
                }
                Fetch::Null | Fetch::Error => {
                    if let Some((blank_obj, _)) = pending_blank.take() {
                        let _ = env.delete_local_ref(blank_obj);
                    }
                    flush_cursor(&mut env, &emulator, &screen, &ids, &mut st, last_written);
                    // SAFETY: `ids.emit` is emitCodePoint(int) of this class.
                    let r = unsafe {
                        env.call_method_unchecked(
                            &emulator,
                            ids.emit,
                            ReturnType::Primitive(Primitive::Void),
                            &[JValue::Int(b as i32).as_jni()],
                        )
                    };
                    if r.is_err() {
                        break 'outer;
                    }
                    read_state_after_delegate(&mut env, &emulator, &ids, &screen, &mut st);
                    cache.invalidate(&env);
                    last_written = None;
                    dirty = false;
                    i += 1;
                    continue;
                }
            }
            st.col = st.left;
            st.about = false;
            dirty = true;
            if needs_scroll {
                let (blank_obj, new_first) = pending_blank.take().unwrap();
                let ok = apply_scroll(&mut env, &ids, &mut st, &blank_obj, new_first, style);
                cache.invalidate(&env);
                if ok {
                    seed_row_cache(&mut env, blank_obj, &ids, &st, &mut cache);
                } else {
                    let _ = env.delete_local_ref(blank_obj);
                    // Scroll applied but the blanking failed: Java writes this character at
                    // the flushed post-wrap cursor.
                    break 'outer;
                }
            } else {
                st.row += 1;
                cache.invalidate(&env);
            }
            // Fall through and write the character at the new cursor position, unless the
            // wrap landed outside the writable range (only possible with exotic margins):
            // Java's emitCodePoint then writes (or throws) from the flushed position.
            if st.col < 0 || st.col > st.right - 1 || st.row < 0 || st.row >= st.emu_rows {
                flush_cursor(&mut env, &emulator, &screen, &ids, &mut st, last_written);
                // SAFETY: `ids.emit` is emitCodePoint(int) of this class.
                let r = unsafe {
                    env.call_method_unchecked(
                        &emulator,
                        ids.emit,
                        ReturnType::Primitive(Primitive::Void),
                        &[JValue::Int(b as i32).as_jni()],
                    )
                };
                if r.is_err() {
                    break 'outer;
                }
                read_state_after_delegate(&mut env, &emulator, &ids, &screen, &mut st);
                cache.invalidate(&env);
                last_written = None;
                dirty = false;
                i += 1;
                continue;
            }
        } else if st.about && st.col == st.right - 1 && !st.autowrap {
            // Pending wrap with autowrap off: Java writes over the last column and keeps the
            // flag. Hand the character over rather than guess at the invariant.
            flush_cursor(&mut env, &emulator, &screen, &ids, &mut st, last_written);
            // SAFETY: `ids.emit` is emitCodePoint(int) of this class.
            let r = unsafe {
                env.call_method_unchecked(
                    &emulator,
                    ids.emit,
                    ReturnType::Primitive(Primitive::Void),
                    &[JValue::Int(b as i32).as_jni()],
                )
            };
            if r.is_err() {
                break 'outer;
            }
            read_state_after_delegate(&mut env, &emulator, &ids, &screen, &mut st);
            cache.invalidate(&env);
            last_written = None;
            dirty = false;
            i += 1;
            continue;
        }
        match fetch_row(&mut env, &lines, &ids, &st, &mut cache) {
            Fetch::Ready => {}
            Fetch::Wide => {
                // The row takes the slow setChar path: hand the printable sub-run (up to the
                // next control byte) to Java in one call, then carry on.
                let mut j = i;
                while j < len && is_printable(data[j]) {
                    j += 1;
                }
                flush_cursor(&mut env, &emulator, &screen, &ids, &mut st, last_written);
                // SAFETY: `ids.slow` is emitAsciiRunSlow(byte[], int, int) of this class, and
                // the range is inside the array.
                let r = unsafe {
                    env.call_method_unchecked(
                        &emulator,
                        ids.slow,
                        ReturnType::Primitive(Primitive::Void),
                        &[
                            JValue::Object(&buffer).as_jni(),
                            JValue::Int((off + i) as i32).as_jni(),
                            JValue::Int((j - i) as i32).as_jni(),
                        ],
                    )
                };
                if r.is_err() {
                    break 'outer;
                }
                read_state_after_delegate(&mut env, &emulator, &ids, &screen, &mut st);
                cache.invalidate(&env);
                last_written = None;
                dirty = false;
                i = j;
                continue;
            }
            Fetch::Null => {
                // Not allocated yet: let Java allocate through setChar.
                flush_cursor(&mut env, &emulator, &screen, &ids, &mut st, last_written);
                // SAFETY: `ids.emit` is emitCodePoint(int) of this class.
                let r = unsafe {
                    env.call_method_unchecked(
                        &emulator,
                        ids.emit,
                        ReturnType::Primitive(Primitive::Void),
                        &[JValue::Int(b as i32).as_jni()],
                    )
                };
                if r.is_err() {
                    break 'outer;
                }
                read_state_after_delegate(&mut env, &emulator, &ids, &screen, &mut st);
                cache.invalidate(&env);
                last_written = None;
                dirty = false;
                i += 1;
                continue;
            }
            Fetch::Error => break,
        }
        if st.col == st.right - 1 {
            // The last column: write it and arm (or keep cleared) the pending-wrap flag,
            // exactly as emitCodePoint leaves it for a width-1 character.
            if !write_cells(&mut env, &cache, st.col, &[b], style) {
                break;
            }
            st.about = st.autowrap;
            last_written = Some(b);
            dirty = true;
            i += 1;
            continue;
        }
        // Batch: write up to (not including) the last column, stopping at a control byte.
        let max_n = (st.right - 1 - st.col) as usize;
        let mut n = max_n.min(len - i);
        let mut k = 0usize;
        while k < n && is_printable(data[i + k]) {
            k += 1;
        }
        n = k;
        if n == 0 {
            break;
        }
        if !write_cells(&mut env, &cache, st.col, &data[i..i + n], style) {
            break;
        }
        st.about = false;
        last_written = Some(data[i + n - 1]);
        dirty = true;
        st.col += n as i32;
        i += n;
    }
    if dirty {
        flush_cursor(&mut env, &emulator, &screen, &ids, &mut st, last_written);
    }
    cache.invalidate(&env);
    let _ = env.delete_local_ref(screen);
    let _ = env.delete_local_ref(lines);
    i as jint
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
            let fast = state == GROUND && pending == 0 && is_fast_byte(b);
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

    #[test]
    fn crlf_is_fast_and_keeps_the_run() {
        // Plain scrolling text is one fast run, line breaks included.
        let (out, segs) = scan(b"ab\r\ncd\nef");
        assert_eq!(out, b"ab\r\ncd\nef");
        assert_eq!(segs, vec![9]);
        // ...but only in the ground state: inside CSI the LF is sequence bytes.
        let (_, segs) = scan(b"a\x1b[31mb\r\n");
        assert_eq!(segs, vec![1, -5, 3]);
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
    fn inline_scroll_needs_full_screen_margins() {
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
        // A scroll region must go through Java.
        assert!(!scroll_safe(&RunState { bottom: 10, ..full }));
        // Horizontal margins must go through Java.
        assert!(!scroll_safe(&RunState { right: 40, ..full }));
        assert!(!scroll_safe(&RunState { left: 1, ..full }));
    }
}
