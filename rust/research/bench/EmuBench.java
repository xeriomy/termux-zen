import com.termux.terminal.TerminalEmulator;
import com.termux.terminal.TerminalOutput;

import java.nio.charset.StandardCharsets;

/** Synthetic workload for profiling the terminal emulator on a plain JVM. */
public class EmuBench {

    static final class NullOutput extends TerminalOutput {
        @Override public void write(byte[] data, int offset, int count) {}
        @Override public void titleChanged(String oldTitle, String newTitle) {}
        @Override public void onCopyTextToClipboard(String text) {}
        @Override public void onPasteTextFromClipboard() {}
        @Override public void onBell() {}
        @Override public void onColorsChanged() {}
    }

    /** Builds a realistic mixed terminal stream: text, SGR colors, cursor moves, scrolling, wide chars. */
    static byte[] workload(int repeats) {
        return workload(repeats, false);
    }

    static byte[] workload(int repeats, boolean plain) {
        StringBuilder sb = new StringBuilder(1 << 20);
        if (plain) {
            for (int i = 0; i < repeats * 20; i++)
                sb.append("some ordinary terminal output line ").append(i).append(" with words and numbers 12345\r\n");
            return sb.toString().getBytes(StandardCharsets.UTF_8);
        }
        String[] colors = {"\u001b[31m", "\u001b[32m", "\u001b[33m", "\u001b[1;34m", "\u001b[0;38;5;208m", "\u001b[0m"};
        for (int i = 0; i < repeats; i++) {
            sb.append("\u001b[0m$ ls -la /data/data/com.termux/files/usr/bin\r\n");
            for (int line = 0; line < 40; line++) {
                sb.append(colors[line % colors.length]);
                sb.append("-rwxr-xr-x 1 u0_a314 u0_a314 ").append(1000 + line).append(" Dec 07 12:00 ");
                sb.append("file-").append(i).append('-').append(line).append(".so");
                sb.append("\u001b[0m\r\n");
            }
            // cursor movement + screen updates, like a TUI refreshing
            sb.append("\u001b[10;10H\u001b[2K");
            sb.append("progress ").append(i % 100).append("%");
            sb.append("\u001b[?25l\u001b[5A\u001b[3C");
            // wide chars and emoji
            sb.append("日本語テキスト 😀 🚀 ");
            // scrolling burst
            for (int k = 0; k < 30; k++) sb.append("scroll line ").append(k).append("\r\n");
            // clear + home every so often
            if (i % 7 == 0) sb.append("\u001b[2J\u001b[H");
            // OSC title change
            sb.append("\u001b]0;termux-zen bench\u0007");
        }
        return sb.toString().getBytes(StandardCharsets.UTF_8);
    }

    public static void main(String[] args) throws Exception {
        int repeats = args.length > 0 ? Integer.parseInt(args[0]) : 300;
        boolean plain = args.length > 1 && "plain".equals(args[1]);
        byte[] data = workload(repeats, plain);
        TerminalEmulator emu = new TerminalEmulator(new NullOutput(), 80, 24, 10, 20, 2000, null);
        // warmup
        for (int i = 0; i < 3; i++) emu.append(data, Math.min(data.length, 200_000));
        TerminalEmulator emu2 = new TerminalEmulator(new NullOutput(), 80, 24, 10, 20, 2000, null);
        long start = System.nanoTime();
        int chunk = 8192;
        byte[] buf = new byte[chunk];
        for (int off = 0; off < data.length; off += chunk) {
            int len = Math.min(chunk, data.length - off);
            System.arraycopy(data, off, buf, 0, len);
            emu2.append(buf, len);
        }
        long ms = (System.nanoTime() - start) / 1_000_000;
        System.out.println("bytes=" + data.length + " ms=" + ms + " MBps=" + String.format("%.2f", data.length / 1048576.0 / (ms / 1000.0)));
    }
}
