"""Run a command with stdout on a pseudo-terminal: the harness's "colour forced".

    ptyrun.py --cols N --stderr FILE -- cmd [args…]

Python Standup has no environment switch that forces colour while piped: its
plain views ask `sys.stdout.isatty()` and nothing else (`termout.style`), so
the only honest way to see their coloured output is to give them a terminal.
Stdout goes to a pty sized `N` columns; the bytes the program wrote are copied
to our stdout untouched (output post-processing is switched off, so no `\\r\\n`
translation). Stdin is `/dev/null`; stderr goes to FILE, so it stays separable.
Exits with the child's exit code.
"""

from __future__ import annotations

import argparse
import fcntl
import os
import pty
import struct
import subprocess
import sys
import termios


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--cols", type=int, required=True)
    ap.add_argument("--rows", type=int, default=50)
    ap.add_argument("--stderr", required=True)
    ap.add_argument("cmd", nargs=argparse.REMAINDER)
    args = ap.parse_args()
    cmd = args.cmd[1:] if args.cmd[:1] == ["--"] else args.cmd

    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", args.rows, args.cols, 0, 0))
    attrs = termios.tcgetattr(slave)
    attrs[1] &= ~termios.OPOST          # no output processing: bytes pass as written
    attrs[3] &= ~termios.ECHO
    termios.tcsetattr(slave, termios.TCSANOW, attrs)

    with open(args.stderr, "wb") as err, open(os.devnull, "rb") as devnull:
        proc = subprocess.Popen(cmd, stdin=devnull, stdout=slave, stderr=err,
                                start_new_session=True)
    os.close(slave)

    out = sys.stdout.buffer
    while True:
        try:
            chunk = os.read(master, 65536)
        except OSError:                 # EIO: every writer has closed the slave
            break
        if not chunk:
            break
        out.write(chunk)
    out.flush()
    os.close(master)
    return proc.wait()


if __name__ == "__main__":
    sys.exit(main())
