#!/usr/bin/env python3
"""Copy one serial FIFO into a filtered log and an authoritative raw log.

`serial.log` is the filtered view used for line-anchored assertions;
`serial.raw` receives every byte unchanged. The only bytes removed from the
filtered view are `ESC[?25h` cursor-show sequences from the shell's
restore_tty and from full-screen app renders. The filter is byte-oriented (no
line buffering) so live prompt polling sees prompts as soon as they are
written. Only a suffix that is a prefix of the escape sequence is held back,
so ordinary prompt bytes are never delayed; a sequence split across reads is
still removed.

Usage: serial_filter.py <serial.out fifo> <filtered log> <raw log>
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
    if len(sys.argv) != 4:
        raise SystemExit("usage: serial_filter.py <fifo> <filtered log> <raw log>")
    out = os.open(sys.argv[2], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    raw = os.open(sys.argv[3], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    inp = os.open(sys.argv[1], os.O_RDONLY)
    tail = b""
    while True:
        chunk = os.read(inp, 4096)
        if not chunk:
            break
        os.write(raw, chunk)
        data, tail = split_partial(tail + chunk)
        os.write(out, data.replace(ESC, b""))
    os.write(out, tail.replace(ESC, b""))
    os.close(inp)
    os.close(raw)
    os.close(out)


if __name__ == "__main__":
    main()
