# Glossary - terminal core

Each domain term of the original, its meaning in TerminalEmulator, and the name it takes in Rust.
Add to it as units bring new terms.

| Term (Java) | Meaning | Rust name |
|---|---|---|
| `TerminalEmulator` | The screen state machine: processes output bytes, parses escape sequences, owns buffer, cursor, modes | `Emulator` (crate `terminal-emulator`, `port.rs`) |
| `TerminalBuffer` | Ring buffer of screen rows plus the scrollback history | `Buffer` |
| `TerminalRow` | One row of styled cells (text, style, width) | `Row` |
| `TerminalOutput` | Callback interface the emulator uses to report title, clipboard, bell, colors | `Output` (trait) |
| `ByteQueue` | Growable byte queue fed by the session, drained by `process()` | `ByteQueue` |
| `WcWidth` | Display width of a Unicode code point | `wc_width` |
| `TextStyle` | Bit-packed SGR attributes (bold, italic, colors, underline...) | `TextStyle` |
| `TerminalColors` | Default 256-color palette | `Colors` |
| `process(byte[])` | Feed output bytes into the emulator | `Emulator::process` |
| alternative screen | The full-screen buffer used by full-screen apps (vim, less) | `alt_screen` |
| scrollback / history | Rows scrolled off the top of the screen | `history` |
| OSC | Operating System Command escape sequence (`ESC ]`) | `osc` |
| CSI | Control Sequence Introducer (`ESC [`) | `csi` |
