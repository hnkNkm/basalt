#!/usr/bin/env python3
"""Filter one serial FIFO into a log file, dropping ESC[?25h cursor-show bytes.

The shell re-shows the hardware cursor after a foreground child. That control
sequence would otherwise prefix the next `$ ` prompt in serial.log. This filter
is byte-oriented (no line buffering) so live prompt polling sees prompts as
soon as they are written. Only a suffix that is a prefix of the escape sequence
is held back, so ordinary prompt bytes are never delayed; a sequence split
across reads is still removed.

Usage: serial_filter.py <serial.out fifo> <log file>
"""

import os
import sys

ESC = b"\x1b[?25h"


def split_partial(data):
    """Return (bytes safe to emit, suffix that may start ESC)."""
    for k in range(min(len(ESC) - 1, len(data)), 0, -1):
        if data.endswith(ESC[:k]):
            return data[:-k], data[-k:]
    return data, b""


def main():
    if len(sys.argv) != 3:
        raise SystemExit("usage: serial_filter.py <fifo> <log>")
    out = os.open(sys.argv[2], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    inp = os.open(sys.argv[1], os.O_RDONLY)
    tail = b""
    while True:
        chunk = os.read(inp, 4096)
        if not chunk:
            break
        data, tail = split_partial(tail + chunk)
        os.write(out, data.replace(ESC, b""))
    os.write(out, tail.replace(ESC, b""))
    os.close(inp)
    os.close(out)


if __name__ == "__main__":
    main()
