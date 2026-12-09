package com.termux.terminal;

import java.nio.charset.StandardCharsets;

public class ApcTest extends TerminalTestCase {

    public void testApcPayloadEntryConsumed() {
        // One whole-sequence entry call (payload + ST) must be consumed
        // silently, exactly like the per-codepoint path, and stay grounded.
        withTerminalSized(12, 2);
        byte[] payload = "Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\033\\".getBytes(StandardCharsets.UTF_8);
        byte[] padded = new byte[payload.length + 2];
        System.arraycopy(payload, 0, padded, 1, payload.length);
        mTerminal.applyApcPayload(padded, 1, payload.length);
        assertLinesAre("            ", "            ");
        enterString("X").assertLineIs(0, "X           ");

        // Stray ESC pairs inside the payload are payload, not terminators.
        withTerminalSized(12, 2);
        byte[] stray = "some\023\033_\\apc#end\033\\".getBytes(StandardCharsets.UTF_8);
        mTerminal.applyApcPayload(stray, 0, stray.length);
        assertLinesAre("            ", "            ");
        enterString("Y").assertLineIs(0, "Y           ");
    }

    public void testApcPayloadEntryNonAsciiAfterStrayEsc() {
        // ESC followed by a lone UTF-8 lead byte (0xC3) and then 'X': the
        // per-codepoint path emits U+FFFD directly to the screen when 'X'
        // interrupts the character, then collects ESC + 'X' as APC payload.
        // The entry must land in the same screen/cursor/grounded state.
        byte[] payload = new byte[] {27, (byte) 0xC3, 'X', 27, '\\'};
        byte[] full = new byte[] {27, '_', 27, (byte) 0xC3, 'X', 27, '\\'};

        // Oracle: the same wire bytes through append() (per-codepoint path).
        withTerminalSized(4, 2);
        mTerminal.append(full, full.length);
        assertInvariants();
        assertLinesAre("\uFFFD   ", "    ");
        assertCursorAt(0, 1);

        // Direct entry with the payload+terminator slice.
        withTerminalSized(4, 2);
        mTerminal.applyApcPayload(payload, 0, payload.length);
        assertLinesAre("\uFFFD   ", "    ");
        assertCursorAt(0, 1);
        enterString("Y").assertLineIs(0, "\uFFFDY  ");
    }

    public void testApcSplitMidStringEqualsUnsplit() {
        // Split delivery across append() chunks at every position (mid-string
        // and between the ST bytes) must equal the unsplit result.
        String stream = "hello \033_some\023\033_\\apc#end\033\\ world";
        byte[] bytes = stream.getBytes(StandardCharsets.UTF_8);
        for (int split = 0; split <= bytes.length; split++) {
            withTerminalSized(12, 2);
            enterString(new String(bytes, 0, split, StandardCharsets.UTF_8));
            enterString(new String(bytes, split, bytes.length - split, StandardCharsets.UTF_8));
            assertLinesAre("hello  world", "            ");
        }
    }


    public void testApcConsumed() {
        // At time of writing this is part of what yazi sends for probing for kitty graphics protocol support:
        // https://github.com/sxyazi/yazi/blob/0cdaff98d0b3723caff63eebf1974e7907a43a2c/yazi-adapter/src/emulator.rs#L129
        // This should not result in anything being written to the screen: If kitty graphics protocol support
        // is implemented it should instead result in an error code on stdin, and if not it should be consumed
        // silently just as xterm does. See https://sw.kovidgoyal.net/kitty/graphics-protocol/.
        withTerminalSized(2, 2)
            .enterString("\033_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\033\\")
            .assertLinesAre("  ", "  ");

        // It is ok for the APC content to be non printable characters:
        withTerminalSized(12, 2)
            .enterString("hello \033_some\023\033_\\apc#end\033\\ world")
            .assertLinesAre("hello  world", "            ");
    }

}
