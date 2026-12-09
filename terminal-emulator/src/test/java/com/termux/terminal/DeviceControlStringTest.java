package com.termux.terminal;

import java.nio.charset.StandardCharsets;

/**
 * "\033P" is a device control string.
 */
public class DeviceControlStringTest extends TerminalTestCase {

	private static String hexEncode(String s) {
		StringBuilder result = new StringBuilder();
		for (int i = 0; i < s.length(); i++)
			result.append(String.format("%02X", (int) s.charAt(i)));
		return result.toString();
	}

	private void assertCapabilityResponse(String cap, String expectedResponse) {
		String input = "\033P+q" + hexEncode(cap) + "\033\\";
		assertEnteringStringGivesResponse(input, "\033P1+r" + hexEncode(cap) + "=" + hexEncode(expectedResponse) + "\033\\");
	}

	public void testReportColorsAndName() {
		// Request Termcap/Terminfo String. The string following the "q" is a list of names encoded in
		// hexadecimal (2 digits per character) separated by ; which correspond to termcap or terminfo key
		// names.
		// Two special features are also recognized, which are not key names: Co for termcap colors (or colors
		// for terminfo colors), and TN for termcap name (or name for terminfo name).
		// xterm responds with DCS 1 + r P t ST for valid requests, adding to P t an = , and the value of the
		// corresponding string that xterm would send, or DCS 0 + r P t ST for invalid requests. The strings are
		// encoded in hexadecimal (2 digits per character).
		withTerminalSized(3, 3).enterString("A");
		assertCapabilityResponse("Co", "256");
		assertCapabilityResponse("colors", "256");
		assertCapabilityResponse("TN", "xterm");
		assertCapabilityResponse("name", "xterm");
		enterString("B").assertLinesAre("AB ", "   ", "   ");
	}

	public void testReportKeys() {
		withTerminalSized(3, 3);
		assertCapabilityResponse("kB", "\033[Z");
	}

	public void testDcsPayloadEntryMatchesPerCodepoint() {
		// One whole-sequence entry call (payload + ST) must answer exactly like
		// the per-codepoint path and leave the emulator grounded.
		withTerminalSized(3, 3).enterString("A");
		byte[] payload = ("+q" + hexEncode("Co") + "\033\\").getBytes(StandardCharsets.UTF_8);
		byte[] padded = new byte[payload.length + 2];
		System.arraycopy(payload, 0, padded, 1, payload.length);
		mTerminal.applyDcsPayload(padded, 1, payload.length);
		assertEquals("\033P1+r" + hexEncode("Co") + "=" + hexEncode("256") + "\033\\",
			mOutput.getOutputAndClear());
		enterString("B").assertLinesAre("AB ", "   ", "   ");
	}

	public void testDcsPayloadEntryDecrqss() {
		// DECRQSS `$q"p` (conformance level) through the entry must answer
		// exactly like the per-codepoint `doDcs` terminator branch.
		withTerminalSized(3, 3);
		byte[] payload = "$q\"p\033\\".getBytes(StandardCharsets.UTF_8);
		mTerminal.applyDcsPayload(payload, 0, payload.length);
		assertEquals("\033P1$r64;1\"p\033\\", mOutput.getOutputAndClear());
		enterString("Z").assertLineIs(0, "Z  ");
	}

	public void testDcsSplitMidStringEqualsUnsplit() {
		// Split delivery across append() chunks at every position (mid-string
		// and between the ST bytes) must equal the unsplit result.
		String input = "\033P+q" + hexEncode("colors") + "\033\\";
		String expected = "\033P1+r" + hexEncode("colors") + "=" + hexEncode("256") + "\033\\";
		byte[] bytes = input.getBytes(StandardCharsets.UTF_8);
		for (int split = 0; split <= bytes.length; split++) {
			withTerminalSized(3, 3);
			enterString(new String(bytes, 0, split, StandardCharsets.UTF_8));
			enterString(new String(bytes, split, bytes.length - split, StandardCharsets.UTF_8));
			assertEquals("split=" + split, expected, mOutput.getOutputAndClear());
			enterString("Z").assertLineIs(0, "Z  ");
		}
	}

	public void testReallyLongDeviceControlString() {
		withTerminalSized(3, 3).enterString("\033P");
		for (int i = 0; i < 10000; i++) {
			enterString("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
		}
		// The terminal should ignore the overlong DCS sequence and continue printing "aaa." and fill at least the first two lines with
		// them:
		assertLineIs(0, "aaa");
		assertLineIs(1, "aaa");
	}

}
