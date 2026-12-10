package com.termux.terminal;

/**
 * JNI bridge to the Rust terminal core (rust/terminal-core).
 *
 * <p>The Rust core is an accelerator only: it takes the printable-ASCII fast path and hands
 * everything else back to {@link TerminalEmulator}'s original state machine. When the native
 * library is missing (unsupported ABI) or disabled with
 * {@code -Dtermux.terminal.core=java}, the emulator runs entirely in Java as before.
 */
final class TerminalCore {

    private static final boolean AVAILABLE;
    private static final boolean ENABLED;

    static {
        boolean available = false;
        try {
            System.loadLibrary("terminal_core");
            available = true;
        } catch (Throwable t) {
            // Not packaged for this ABI, or a plain JVM without the library: stay in Java.
        }
        AVAILABLE = available;
        ENABLED = available && !"java".equals(System.getProperty("termux.terminal.core"));
    }

    private TerminalCore() {
    }

    static boolean enabled() {
        return ENABLED;
    }

    static boolean available() {
        return AVAILABLE;
    }

    /**
     * Feed bytes to the emulator from Rust.
     *
     * @param clean true when the emulator is in the ground state with no pending UTF-8 sequence
     * @return true when Rust processed the whole chunk; false when the caller must run the
     *     original byte loop
     */
    static native boolean nativeAppend(TerminalEmulator emulator, byte[] buffer, int length, boolean clean);

    /**
     * Write a run of printable ASCII straight into the row arrays.
     *
     * @return the number of bytes processed; the caller finishes the rest with emitCodePoint
     */
    static native int nativeRunCells(TerminalEmulator emulator, byte[] buffer, int offset, int length, long style);

    /**
     * Batch-prepare the render snapshot from the authoritative Java row fields.
     *
     * <p>This is its own JNI entry, called from Java's frame loop outside
     * {@link #nativeAppend}: the append chunk mirror ({@code ChunkCtx} row vecs)
     * is a write buffer for one append chunk, not a render snapshot, so there
     * is no sync-out here — the Java {@code mText}/{@code mStyle} fields (and
     * {@code getSpaceUsed()}) are the snapshot source. It fills the caller
     * arrays for screen rows {@code 0..mScreenRows-1}: {@code used[r]} is that
     * row's {@code getSpaceUsed()}, {@code texts[r][0..used[r])} is its text
     * and {@code styles[r][0..mColumns)} are its styles. Copy regions are
     * bounded by the target array lengths.
     *
     * <p>Reading the fields from the frame loop while the append thread may
     * be writing them matches the pre-existing renderer's race profile
     * against that thread; this entry does not change it.
     */
    static native void nativePrepareRows(TerminalEmulator emulator, char[][] texts, long[][] styles, int[] used);
}
