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
  udp_host.py dns PORT NAME IP SECS [ANSWER_IP [COUNT]]
                                      bind 127.0.0.1:PORT, print
                                      "host: dns listening", answer A queries
                                      for NAME with ANSWER_IP (default: IP, so
                                      the existing invocation with IP=10.0.2.99
                                      answers 10.0.2.99) and print "host: dns
                                      ok". COUNT defaults to 1 (answer one query
                                      and exit, compatible with existing tests);
                                      COUNT=0 serves every query until SECS
                                      elapses (ok after at least one answer);
                                      COUNT=N>1 answers N sequential queries.

Exit status 0 on success; a failure prints "host: FAIL ..." and exits 1.
"""
import socket
import struct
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


def dns_reply(data, name, ip):
    if len(data) < 17:
        fail("short DNS query")
    qd = struct.unpack("!H", data[4:6])[0]
    if qd < 1:
        fail("DNS query has no question")
    i = 12
    labels = []
    while i < len(data) and data[i] != 0:
        if data[i] & 0xC0 or i + 1 + data[i] > len(data):
            fail("bad DNS query name")
        labels.append(data[i + 1 : i + 1 + data[i]])
        i += 1 + data[i]
    if i + 5 > len(data):
        fail("truncated DNS question")
    qtype, qclass = struct.unpack("!HH", data[i + 1 : i + 5])
    want = name.rstrip(".").encode()
    if b".".join(labels) != want or qtype != 1 or qclass != 1:
        fail("unexpected DNS query %r type %d class %d" % (b".".join(labels), qtype, qclass))
    question = data[12 : i + 5]
    header = data[:2] + b"\x81\x80" + b"\x00\x01\x00\x01\x00\x00\x00\x00"
    answer = b"\xc0\x0c" + struct.pack("!HHIH", 1, 1, 60, 4) + socket.inet_aton(ip)
    return header + question + answer


def dns(port, name, ip, secs, answer_ip=None, count=1):
    # answer_ip=None keeps the historical behavior of answering with `ip`
    # (existing tests pass 10.0.2.99). count=1 exits after one query; count=0
    # serves until the SECS deadline; count=N>1 answers N sequential queries.
    answer_ip = ip if answer_ip is None else answer_ip
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("127.0.0.1", port))
    deadline = time.monotonic() + secs
    print("host: dns listening", flush=True)
    served = 0
    while count == 0 or served < count:
        left = deadline - time.monotonic()
        if left <= 0:
            break
        s.settimeout(left)
        try:
            data, addr = s.recvfrom(4096)
        except socket.timeout:
            break
        s.sendto(dns_reply(data, name, answer_ip), addr)
        served += 1
    if served == 0:
        fail("no DNS query from the guest")
    if count > 0 and served < count:
        fail("got %d of %d DNS queries" % (served, count))
    print("host: dns ok", flush=True)


def main():
    a = sys.argv[1:]
    if len(a) == 2 and a[0] == "ports":
        ports(int(a[1]))
    elif len(a) == 3 and a[0] == "echo":
        echo(int(a[1]), int(a[2]))
    elif len(a) == 4 and a[0] == "listen":
        listen(int(a[1]), a[2], float(a[3]))
    elif 5 <= len(a) <= 7 and a[0] == "dns":
        answer_ip = a[5] if len(a) >= 6 and a[5] != "-" else None
        count = int(a[6]) if len(a) == 7 else 1
        dns(int(a[1]), a[2], a[3], float(a[4]), answer_ip, count)
    else:
        print(__doc__)
        sys.exit(2)


main()
