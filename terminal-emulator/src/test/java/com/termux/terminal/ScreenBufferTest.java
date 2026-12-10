package com.termux.terminal;

public class ScreenBufferTest extends TerminalTestCase {

	public void testBasics() {
		TerminalBuffer screen = new TerminalBuffer(5, 3, 3);
		assertEquals("", screen.getTranscriptText());
		screen.setChar(0, 0, 'a', 0);
		assertEquals("a", screen.getTranscriptText());
		screen.setChar(0, 0, 'b', 0);
		assertEquals("b", screen.getTranscriptText());
		screen.setChar(2, 0, 'c', 0);
		assertEquals("b c", screen.getTranscriptText());
		screen.setChar(2, 2, 'f', 0);
		assertEquals("b c\n\n  f", screen.getTranscriptText());
		screen.blockSet(0, 0, 2, 2, 'X', 0);
	}

	public void testBlockSet() {
		TerminalBuffer screen = new TerminalBuffer(5, 3, 3);
		screen.blockSet(0, 0, 2, 2, 'X', 0);
		assertEquals("XX\nXX", screen.getTranscriptText());
		screen.blockSet(1, 1, 2, 2, 'Y', 0);
		assertEquals("XX\nXYY\n YY", screen.getTranscriptText());
	}

	public void testGetSelectedText() {
		withTerminalSized(5, 3).enterString("ABCDEFGHIJ").assertLinesAre("ABCDE", "FGHIJ", "     ");
		assertEquals("AB", mTerminal.getSelectedText(0, 0, 1, 0));
		assertEquals("BC", mTerminal.getSelectedText(1, 0, 2, 0));
		assertEquals("CDE", mTerminal.getSelectedText(2, 0, 4, 0));
		assertEquals("FG", mTerminal.getSelectedText(0, 1, 1, 1));
		assertEquals("GH", mTerminal.getSelectedText(1, 1, 2, 1));
		assertEquals("HIJ", mTerminal.getSelectedText(2, 1, 4, 1));

		assertEquals("ABCDEFG", mTerminal.getSelectedText(0, 0, 1, 1));
		withTerminalSized(5, 3).enterString("ABCDE\r\nFGHIJ").assertLinesAre("ABCDE", "FGHIJ", "     ");
		assertEquals("ABCDE\nFG", mTerminal.getSelectedText(0, 0, 1, 1));
	}

	public void testGetSelectedTextJoinFullLines() {
		withTerminalSized(5, 3).enterString("ABCDE\r\nFG");
		assertEquals("ABCDEFG", mTerminal.getScreen().getSelectedText(0, 0, 1, 1, true, true));

		withTerminalSized(5, 3).enterString("ABC\r\nFG");
		assertEquals("ABC\nFG", mTerminal.getScreen().getSelectedText(0, 0, 1, 1, true, true));
	}

	public void testPrepareDisplayRowsMatchesDirectFieldReads() {
		// Recorded mixed stream: SGR styles, a wide CJK char, a surrogate-pair
		// emoji, a combining char, and a second styled line.
		withTerminalSized(10, 4).enterString(
				"\033[31;1mA\u4e2d\uD83D\uDE00e\u0301Z\033[0m\r\n\033[34mFG\033[0m");
		TerminalBuffer screen = mTerminal.getScreen();
		// A screen row that was never allocated: prepareDisplayRows must
		// allocate it (the renderer's old per-row side effect) before filling.
		screen.mLines[screen.externalToInternalRow(3)] = null;

		screen.prepareDisplayRows();
		assertPreparedRowsMatchFields(screen);

		// Combining inserts grow TerminalRow.mText past its initial array:
		// the prepared text array for that row must be reallocated to match.
		StringBuilder combining = new StringBuilder("\033[1;1Ha");
		for (int i = 0; i < 14; i++) combining.append('\u0301');
		enterString(combining.toString());
		screen.prepareDisplayRows();
		assertPreparedRowsMatchFields(screen);
		assertEquals(screen.mLines[screen.externalToInternalRow(0)].mText.length,
				screen.mPreparedRowTexts[0].length);
	}

	private void assertPreparedRowsMatchFields(TerminalBuffer screen) {
		assertNotNull(screen.mPreparedRowTexts);
		assertNotNull(screen.mPreparedRowStyles);
		assertNotNull(screen.mPreparedRowUsed);
		assertEquals(screen.mScreenRows, screen.mPreparedRowTexts.length);
		assertEquals(screen.mScreenRows, screen.mPreparedRowStyles.length);
		assertEquals(screen.mScreenRows, screen.mPreparedRowUsed.length);
		for (int r = 0; r < screen.mScreenRows; r++) {
			TerminalRow row = screen.mLines[screen.externalToInternalRow(r)];
			assertNotNull("prepareDisplayRows allocates screen row " + r, row);
			int used = row.getSpaceUsed();
			assertEquals("used row " + r, used, screen.mPreparedRowUsed[r]);
			assertTrue("prepared text row " + r + " holds used chars",
					screen.mPreparedRowTexts[r].length >= used);
			for (int i = 0; i < used; i++)
				assertEquals("text row " + r + " char " + i, row.mText[i],
						screen.mPreparedRowTexts[r][i]);
			assertEquals("prepared styles row " + r + " length", screen.mColumns,
					screen.mPreparedRowStyles[r].length);
			for (int c = 0; c < screen.mColumns; c++)
				assertEquals("style row " + r + " col " + c, row.mStyle[c],
						screen.mPreparedRowStyles[r][c]);
		}
	}

	public void testGetWordAtLocation() {
		withTerminalSized(5, 3).enterString("ABCDEFGHIJ\r\nKLMNO");
		assertEquals("ABCDEFGHIJKLMNO", mTerminal.getScreen().getWordAtLocation(0, 0));
		assertEquals("ABCDEFGHIJKLMNO", mTerminal.getScreen().getWordAtLocation(4, 1));
		assertEquals("ABCDEFGHIJKLMNO", mTerminal.getScreen().getWordAtLocation(4, 2));

		withTerminalSized(5, 3).enterString("ABC DEF GHI ");
		assertEquals("ABC", mTerminal.getScreen().getWordAtLocation(0, 0));
		assertEquals("", mTerminal.getScreen().getWordAtLocation(3, 0));
		assertEquals("DEF", mTerminal.getScreen().getWordAtLocation(4, 0));
		assertEquals("DEF", mTerminal.getScreen().getWordAtLocation(0, 1));
		assertEquals("DEF", mTerminal.getScreen().getWordAtLocation(1, 1));
		assertEquals("GHI", mTerminal.getScreen().getWordAtLocation(0, 2));
		assertEquals("", mTerminal.getScreen().getWordAtLocation(1, 2));
		assertEquals("", mTerminal.getScreen().getWordAtLocation(2, 2));
	}
}
