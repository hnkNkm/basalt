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
  udp_host.py ntp PORT SECS UNIX_SECS [COUNT]
                                      bind 127.0.0.1:PORT, print "host: ntp listening", validate COUNT
                                      (default 1) 48-byte NTP client requests
                                      (VN 3/4, mode 3), reply with a 48-byte
                                      server packet (VN 3, mode 4, stratum 1,
                                      transmit timestamp = UNIX_SECS +
                                      2208988800, originate copied), print
                                      "host: ntp request" per request and
                                      "host: ntp ok" after COUNT replies.
  udp_host.py dhcp PORT SECS EXPECTED_MAC LEASE T1 T2 [COUNT [MODE]]
                                      bind 127.0.0.1:PORT, print "host: dhcp
                                      listening", answer COUNT (default 1)
                                      DHCP DISCOVER/REQUEST messages (MODE
                                      "ack" default, or "nak" replies NAK to
                                      REQUEST) with our fixed 10.0.2.15 lease,
                                      mask/router 255.255.255.0/10.0.2.2 and DNS
                                      10.0.2.3, lease/t1/t2 from LEASE/T1/T2.
                                      Every request must carry EXPECTED_MAC
                                      in chaddr and option 61 = 01+MAC; prints
                                      "host: dhcp request chaddr <mac>" and
                                      "host: dhcp ok".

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


def dhcp_reply(data, mtype, lease, t1, t2, mode):
    if len(data) < 240 or data[0] != 1 or data[236:240] != b"\x63\x82\x53\x63":
        fail("bad DHCP request packet")
    chaddr = data[28:34]
    # option 53 must agree with the parsed message type.
    opts = {}
    i = 240
    while i < len(data):
        code = data[i]
        i += 1
        if code == 0:
            continue
        if code == 255:
            break
        if i >= len(data):
            fail("truncated DHCP option")
        ln = data[i]
        i += 1
        if i + ln > len(data):
            fail("truncated DHCP option data")
        opts[code] = data[i : i + ln]
        i += ln
    if opts.get(53, b"") != bytes([mtype]):
        fail("DHCP option 53 mismatch")
    if opts.get(61) != b"\x01" + chaddr:
        fail("DHCP option 61 client-id mismatch: %r" % (opts.get(61),))
    ciaddr = data[12:16]
    if mtype == 1:  # DISCOVER -> OFFER
        reply_type = 2
        yiaddr = socket.inet_aton("10.0.2.15")
    elif mtype == 3:  # REQUEST -> ACK (or NAK)
        if mode == "nak":
            reply_type = 6
            yiaddr = b"\x00\x00\x00\x00"
        else:
            reply_type = 5
            if ciaddr != b"\x00\x00\x00\x00":
                if socket.inet_ntoa(ciaddr) != "10.0.2.15":
                    fail("unexpected renew ciaddr %s" % socket.inet_ntoa(ciaddr))
                yiaddr = ciaddr
            else:
                req = opts.get(50, b"")
                if len(req) != 4:
                    fail("DHCP REQUEST missing option 50")
                if socket.inet_ntoa(req) != "10.0.2.15":
                    fail("unexpected requested IP %s" % socket.inet_ntoa(req))
                yiaddr = req
    else:
        fail("unexpected DHCP message type %d" % mtype)
    pkt = bytearray(300)
    pkt[0] = 2  # BOOTREPLY
    pkt[1] = 1
    pkt[2] = 6
    pkt[4:8] = data[4:8]  # xid
    pkt[12:16] = ciaddr if mtype == 3 else b"\x00\x00\x00\x00"
    pkt[16:20] = yiaddr
    pkt[28:34] = chaddr
    pkt[236:240] = b"\x63\x82\x53\x63"
    options = bytearray()
    options += bytes([53, 1, reply_type])
    options += bytes([54, 4]) + socket.inet_aton("10.0.2.2")
    if reply_type != 6:
        options += bytes([1, 4]) + socket.inet_aton("255.255.255.0")
        options += bytes([3, 4]) + socket.inet_aton("10.0.2.2")
        options += bytes([6, 4]) + socket.inet_aton("10.0.2.3")
        options += bytes([51, 4]) + struct.pack("!I", lease)
        options += bytes([58, 4]) + struct.pack("!I", t1)
        options += bytes([59, 4]) + struct.pack("!I", t2)
    options += b"\xff"
    pkt[240 : 240 + len(options)] = options
    return bytes(pkt), chaddr


def dhcp(port, secs, expected_mac, lease, t1, t2, count=1, mode="ack"):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("127.0.0.1", port))
    deadline = time.monotonic() + secs
    print("host: dhcp listening", flush=True)
    served = 0
    while served < count:
        left = deadline - time.monotonic()
        if left <= 0:
            break
        s.settimeout(left)
        try:
            data, addr = s.recvfrom(4096)
        except socket.timeout:
            break
        if len(data) < 240:
            fail("short DHCP packet")
        opts = {}
        i = 240
        while i < len(data):
            code = data[i]
            i += 1
            if code == 0:
                continue
            if code == 255:
                break
            if i >= len(data):
                break
            ln = data[i]
            i += 1
            if i + ln > len(data):
                break
            opts[code] = data[i : i + ln]
            i += ln
        mtype = opts.get(53, b"\x00")[0]
        chaddr = data[28:34].hex(":")
        if chaddr != expected_mac.lower():
            fail("DHCP chaddr %s != expected %s" % (chaddr, expected_mac))
        reply, _ch = dhcp_reply(data, mtype, lease, t1, t2, mode)
        s.sendto(reply, addr)
        print("host: dhcp request chaddr %s" % chaddr, flush=True)
        served += 1
    if served == 0:
        fail("no DHCP request from the guest")
    if served < count:
        fail("got %d of %d DHCP requests" % (served, count))
    print("host: dhcp ok", flush=True)


def ntp(port, secs, unix_secs, count=1):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("127.0.0.1", port))
    deadline = time.monotonic() + secs
    print("host: ntp listening", flush=True)
    served = 0
    while served < count:
        left = deadline - time.monotonic()
        if left <= 0:
            break
        s.settimeout(left)
        try:
            data, addr = s.recvfrom(4096)
        except socket.timeout:
            break
        if len(data) != 48:
            fail("NTP request length %d (expected 48)" % len(data))
        vn = (data[0] >> 3) & 7
        mode = data[0] & 7
        if vn not in (3, 4) or mode != 3:
            fail("bad NTP request (vn %d mode %d)" % (vn, mode))
        reply = bytearray(48)
        reply[0] = (0 << 6) | (3 << 3) | 4  # LI=0 VN=3 mode=4
        reply[1] = 1  # stratum 1
        reply[24:32] = data[40:48]  # originate = client transmit
        reply[40:44] = struct.pack("!I", (unix_secs + 2208988800) & 0xFFFFFFFF)
        s.sendto(bytes(reply), addr)
        print("host: ntp request", flush=True)
        served += 1
    if served < count:
        fail("got %d of %d NTP requests" % (served, count))
    print("host: ntp ok", flush=True)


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
    elif 4 <= len(a) <= 5 and a[0] == "ntp":
        count = int(a[4]) if len(a) == 5 else 1
        ntp(int(a[1]), float(a[2]), int(a[3]), count)
    elif 7 <= len(a) <= 9 and a[0] == "dhcp":
        count = int(a[7]) if len(a) >= 8 else 1
        mode = a[8] if len(a) == 9 else "ack"
        dhcp(int(a[1]), float(a[2]), a[3], int(a[4]), int(a[5]), int(a[6]), count, mode)
    else:
        print(__doc__)
        sys.exit(2)


main()
