package com.termux.terminal;

import java.nio.charset.StandardCharsets;

public class Probe {
    public static void main(String[] args) throws Exception {
        TerminalEmulator emu = new TerminalEmulator(new TerminalOutput() {
            @Override public void write(byte[] data, int offset, int count) {}
            @Override public void titleChanged(String oldTitle, String newTitle) {}
            @Override public void onCopyTextToClipboard(String text) {}
            @Override public void onPasteTextFromClipboard() {}
            @Override public void onBell() {}
            @Override public void onColorsChanged() {}
        }, 3, 2, 10, 20, 4, null);
        for (String part : new String[]{"111222333444", "\033[2r\033[?3h\r\nABCDEFGHIJKL"}) {
            byte[] data = part.getBytes(StandardCharsets.UTF_8);
            emu.append(data, data.length);
            StringBuilder all = new StringBuilder();
            for (int rowIdx = 0; rowIdx < 4; rowIdx++) {
                TerminalRow r = emu.getScreen().allocateFullLineIfNecessary(rowIdx);
                all.append("row").append(rowIdx).append("=[" );
                for (int i = 0; i < 3; i++) all.append((int) r.mText[i]).append(' ');
                all.append("] ");
            }
            System.out.println("after '" + part + "': " + all + " cursor=" + emu.getCursorRow() + "," + emu.getCursorCol());
        }
        TerminalRow row = emu.getScreen().allocateFullLineIfNecessary(0);
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < row.getSpaceUsed(); i++) sb.append((int) row.mText[i]).append(' ');
        System.out.println("spaceUsed=" + row.getSpaceUsed() + " text=[" + sb + "] cursorCol=" + emu.getCursorCol() + " flag=" + row.mHasNonOneWidthOrSurrogateChars);
    }
}
