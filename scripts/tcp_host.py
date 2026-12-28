#!/usr/bin/env python3
"""Host side of the guest TCP test (scripts/test.sh).

tcp_host.py ports N
    Print N free TCP ports on 127.0.0.1 (bound briefly with SO_REUSEADDR).

tcp_host.py echo PORT SECS
    Listen on 127.0.0.1:PORT, print "host: tcp listening", accept one
    connection, require the guest's "basalt-tcp\\n", echo it back and close.

tcp_host.py http PORT SECS
    Listen, accept one small HTTP GET (with a Host header), reply with
    "HTTP/1.0 200 OK ... hello-tcp" and close.

tcp_host.py connect-echo PORT TEXT SECS
    Connect to 127.0.0.1:PORT (QEMU hostfwd to the guest listener), send
    TEXT + "\\n", require the same bytes back and close.

tcp_host.py close-race PORT COUNT SECS
    Serve COUNT connections: accept, immediately send FIN (shutdown SHUT_WR)
    before reading the guest's data, then read/drain it (ACKing it after the
    FIN) and close. Exercises the guest's FIN_WAIT_1 -> CLOSING path when a
    close has pending TX data.

Success prints "host: tcp ok"; failure prints "host: FAIL ..." and exits 1.
"""
import socket
import sys


def fail(msg):
    print("host: FAIL " + msg, flush=True)
    sys.exit(1)


def ports(n):
    socks = []
    for _ in range(n):
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("127.0.0.1", 0))
        socks.append(s)
    print(" ".join(str(s.getsockname()[1]) for s in socks), flush=True)
    for s in socks:
        s.close()


def listen_socket(port, secs):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(1)
    s.settimeout(secs)
    print("host: tcp listening", flush=True)
    try:
        conn, _ = s.accept()
    except socket.timeout:
        s.close()
        fail("no TCP connection from the guest")
    conn.settimeout(secs)
    return s, conn


def echo(port, secs):
    s, conn = listen_socket(port, secs)
    try:
        data = conn.recv(4096)
        if data != b"basalt-tcp\n":
            fail("unexpected echo payload %r" % (data,))
        conn.sendall(data)
    except socket.timeout:
        fail("timeout in echo")
    finally:
        conn.close()
        s.close()
    print("host: tcp ok", flush=True)


def http(port, secs):
    s, conn = listen_socket(port, secs)
    try:
        req = b""
        while b"\r\n\r\n" not in req and len(req) < 4096:
            chunk = conn.recv(4096)
            if not chunk:
                break
            req += chunk
        if not req.startswith(b"GET ") or b"Host:" not in req:
            fail("unexpected HTTP request %r" % (req,))
        body = b"hello-tcp"
        resp = (
            b"HTTP/1.0 200 OK\r\nContent-Length: "
            + str(len(body)).encode()
            + b"\r\nConnection: close\r\n\r\n"
            + body
        )
        conn.sendall(resp)
    except socket.timeout:
        fail("timeout in http")
    finally:
        conn.close()
        s.close()
    print("host: tcp ok", flush=True)


def connect_echo(port, text, secs):
    try:
        conn = socket.create_connection(("127.0.0.1", port), timeout=secs)
        conn.settimeout(secs)
        want = text.encode() + b"\n"
        conn.sendall(want)
        got = b""
        while len(got) < len(want):
            chunk = conn.recv(4096)
            if not chunk:
                break
            got += chunk
        conn.close()
    except socket.timeout:
        fail("timeout in connect-echo")
    except OSError as e:
        fail("connect-echo error: %s" % (e,))
    if got != want:
        fail("unexpected connect-echo reply %r" % (got,))
    print("host: tcp ok", flush=True)


def close_race(port, count, secs):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(8)
    s.settimeout(secs)
    print("host: tcp listening", flush=True)
    try:
        for i in range(count):
            try:
                conn, _ = s.accept()
            except socket.timeout:
                fail("timeout in close-race waiting for connection %d" % i)
            conn.settimeout(1.0)
            try:
                try:
                    conn.shutdown(socket.SHUT_WR)
                except OSError:
                    pass
                try:
                    conn.recv(4096)
                except (socket.timeout, OSError):
                    pass
            finally:
                conn.close()
    except OSError as e:
        fail("close-race error: %s" % (e,))
    finally:
        s.close()
    print("host: tcp ok", flush=True)


def main():
    a = sys.argv[1:]
    if len(a) == 2 and a[0] == "ports":
        ports(int(a[1]))
    elif len(a) == 3 and a[0] == "echo":
        echo(int(a[1]), float(a[2]))
    elif len(a) == 3 and a[0] == "http":
        http(int(a[1]), float(a[2]))
    elif len(a) == 4 and a[0] == "connect-echo":
        connect_echo(int(a[1]), a[2], float(a[3]))
    elif len(a) == 4 and a[0] == "close-race":
        close_race(int(a[1]), int(a[2]), float(a[3]))
    else:
        print(__doc__)
        sys.exit(2)


main()
