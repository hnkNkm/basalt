#!/usr/bin/env python3
"""Host side of the guest networking test (scripts/test.sh).

  udp_host.py ports N                 print N free UDP ports on 127.0.0.1
  udp_host.py echo PORT COUNT         send COUNT datagrams of different sizes to
                                      127.0.0.1:PORT (QEMU forwards it to the
                                      guest's udpecho) and require each back
                                      byte for byte -> "host: udp echo ok"
  udp_host.py listen PORT TEXT SECS   bind 127.0.0.1:PORT, print "host: listening",
                                      wait up to SECS for a datagram that is
                                      exactly TEXT (sent by the guest to
                                      10.0.2.2:PORT) -> "host: udp recv ok"

Exit status 0 on success; a failure prints "host: FAIL ..." and exits 1.
"""
import socket
import sys
import time


def fail(msg):
    print("host: FAIL " + msg, flush=True)
    sys.exit(1)


def ports(n):
    socks = []
    for _ in range(n):
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.bind(("127.0.0.1", 0))
        socks.append(s)
    print(" ".join(str(s.getsockname()[1]) for s in socks))


def echo(port, count):
    # Every datagram is sent exactly ONCE: the guest's `udpecho 7 <count>` stops
    # after `count` datagrams, so a resend (even after a slow reply) could use
    # up one of its counted receives and end it before the last datagram. The
    # caller starts this only after the guest printed "listening on 7".
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    for i in range(count):
        # Different lengths, the first tiny, the last close to the MTU.
        size = [14, 200, 1400][i % 3]
        payload = (b"basalt-echo-%d-" % i).ljust(size, b"#")
        s.sendto(payload, ("127.0.0.1", port))
        deadline = time.time() + 30.0
        got = False
        while not got:
            left = deadline - time.time()
            if left <= 0:
                fail("no echo for datagram %d" % i)
            s.settimeout(left)
            try:
                data, _ = s.recvfrom(4096)
            except socket.timeout:
                fail("no echo for datagram %d" % i)
            got = data == payload
    print("host: udp echo ok", flush=True)


def listen(port, text, secs):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("127.0.0.1", port))
    s.settimeout(secs)
    print("host: listening", flush=True)
    try:
        data, _ = s.recvfrom(4096)
    except socket.timeout:
        fail("no datagram from the guest")
    if data != text.encode():
        fail("unexpected datagram %r" % (data,))
    print("host: udp recv ok", flush=True)


def main():
    a = sys.argv[1:]
    if len(a) == 2 and a[0] == "ports":
        ports(int(a[1]))
    elif len(a) == 3 and a[0] == "echo":
        echo(int(a[1]), int(a[2]))
    elif len(a) == 4 and a[0] == "listen":
        listen(int(a[1]), a[2], float(a[3]))
    else:
        print(__doc__)
        sys.exit(2)


main()
