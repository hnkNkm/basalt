#!/usr/bin/env python3
"""Host side of the guest HTTP client test (scripts/test.sh).

Usage:
  http_host.py serve PORT EXPECT SECS [HOST [UPLOAD_PATH]]

Bind TCP 127.0.0.1:PORT (SO_REUSEADDR), print "host: http listening", and
serve EXPECT requests sequentially (one connection at a time, Connection:
close) until EXPECT requests have been served. SECS bounds the whole run
(accept, reads and writes); on success the script exits 0 after printing
"host: http ok" as its last line.

HOST defaults to 10.0.2.2 (the address the guest uses to reach this host) and
is used only to build the absolute Location for /redir-abs. UPLOAD_PATH
defaults to build/http_upload.bin and receives the body of each successful
/upload request.

Endpoints (matched on the path before any '?'; query strings ignored):
  /hello       200 text/plain, X-Test: basalt, Content-Length: 11
               body "hello-http\\n"
  /chunked     200 text/plain, Transfer-Encoding: chunked (no Content-Length)
               chunks "chunk-one\\n" (10) + "chunk-two\\n" (10) + 0-chunk
  /big         200, Content-Length: 32768, 512 x 64-byte line
  /upload      PUT or POST with Content-Length (<= 65536 bytes; a missing
               Content-Length or Transfer-Encoding: chunked gets 411, a
               larger body 413, other methods 405, malformed Content-Length
               400). The exact body is written to UPLOAD_PATH; response is
               200 text/plain Content-Length: 3 body "ok\\n". Also prints
               "host: http upload <METHOD> <bytes>".
  /redirect    302 Location: /hello, Content-Length: 0
  /redir-abs   302 Location: http://HOST:PORT/hello, Content-Length: 0
  /redir-loop  302 Location: /redir-loop, Content-Length: 0
  /redir-https 302 Location: https://example.test/hello, Content-Length: 0
  /notfound and any unknown path: 404 text/plain, body "not-found\\n"
HEAD gets the same status/headers as GET with no body. Content-Length request
bodies on other endpoints are consumed and ignored.

Each served request prints "host: http <method> <path> <status>" (path as
requested). A timeout before EXPECT requests or a malformed/empty request
prints "host: FAIL <reason>" and exits 1.
"""
import socket
import sys
import time

BIG_LINE = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!\n"
BIG_BODY = BIG_LINE * 512  # 32768 bytes
assert len(BIG_LINE) == 64 and len(BIG_BODY) == 32768
HELLO_BODY = b"hello-http\n"
NOTFOUND_BODY = b"not-found\n"
CHUNK_ONE = b"chunk-one\n"
CHUNK_TWO = b"chunk-two\n"
UPLOAD_OK_BODY = b"ok\n"
MAX_HEADER = 8192
MAX_UPLOAD = 64 * 1024


def fail(msg):
    print("host: FAIL " + msg, flush=True)
    sys.exit(1)


def reply_headers(status, headers):
    lines = ["HTTP/1.1 " + status, "Connection: close"] + headers
    return ("\r\n".join(lines) + "\r\n\r\n").encode()


def send_response(
    conn, method, target, path, host, port, deadline, upload_bytes=None,
    proto="http", https_port=None
):
    head_only = method == "HEAD"
    conn.settimeout(max(0.001, deadline - time.monotonic()))
    if path == "/hello":
        status = 200
        body = HELLO_BODY
        hdr = reply_headers(
            "200 OK",
            [
                "Content-Type: text/plain",
                "X-Test: basalt",
                "Content-Length: %d" % len(body),
            ],
        )
        conn.sendall(hdr if head_only else hdr + body)
    elif path == "/chunked":
        status = 200
        hdr = reply_headers(
            "200 OK",
            [
                "Transfer-Encoding: chunked",
                "Content-Type: text/plain",
            ],
        )
        if head_only:
            conn.sendall(hdr)
        else:
            body = (
                b"%x\r\n" % len(CHUNK_ONE) + CHUNK_ONE + b"\r\n"
                + b"%x\r\n" % len(CHUNK_TWO) + CHUNK_TWO + b"\r\n"
                + b"0\r\n\r\n"
            )
            conn.sendall(hdr + body)
    elif path == "/big":
        status = 200
        hdr = reply_headers(
            "200 OK",
            [
                "Content-Type: text/plain",
                "Content-Length: %d" % len(BIG_BODY),
            ],
        )
        conn.sendall(hdr)
        if not head_only:
            for off in range(0, len(BIG_BODY), 4096):
                if time.monotonic() >= deadline:
                    fail("timeout sending /big body")
                conn.sendall(BIG_BODY[off : off + 4096])
    elif path == "/upload":
        status = 200
        body = UPLOAD_OK_BODY
        hdr = reply_headers(
            "200 OK",
            [
                "Content-Type: text/plain",
                "Content-Length: %d" % len(body),
            ],
        )
        conn.sendall(hdr + body)
        if upload_bytes is not None:
            print("host: %s upload %s %d" % (proto, method, upload_bytes), flush=True)
    elif path == "/redirect":
        status = 302
        conn.sendall(reply_headers("302 Found", ["Location: /hello", "Content-Length: 0"]))
    elif path == "/redir-abs":
        status = 302
        conn.sendall(
            reply_headers(
                "302 Found",
                ["Location: %s://%s:%d/hello" % (proto, host, port), "Content-Length: 0"],
            )
        )
    elif path == "/redir-loop":
        status = 302
        conn.sendall(reply_headers("302 Found", ["Location: /redir-loop", "Content-Length: 0"]))
    elif path == "/redir-https":
        status = 302
        conn.sendall(
            reply_headers(
                "302 Found",
                [
                    "Location: https://%s:%d/hello"
                    % (host, https_port)
                    if https_port is not None
                    else "Location: https://example.test/hello",
                    "Content-Length: 0",
                ],
            )
        )
    else:
        status = 404
        hdr = reply_headers(
            "404 Not Found",
            ["Content-Type: text/plain", "Content-Length: %d" % len(NOTFOUND_BODY)],
        )
        conn.sendall(hdr if head_only else hdr + NOTFOUND_BODY)
    print("host: %s %s %s %d" % (proto, method, target, status), flush=True)


def read_request(conn, deadline):
    data = b""
    while True:
        # Stop at the first blank line, accepting CRLFCRLF or LFLF.
        sep = data.find(b"\r\n\r\n")
        if sep < 0:
            sep = data.find(b"\n\n")
            sep_len = 2
        else:
            sep_len = 4
        if sep >= 0:
            head = data[:sep]
            rest = data[sep + sep_len :]
            break
        if len(data) > MAX_HEADER:
            fail("malformed request: headers too large")
        left = deadline - time.monotonic()
        if left <= 0:
            fail("timeout reading request")
        conn.settimeout(left)
        try:
            chunk = conn.recv(4096)
        except socket.timeout:
            fail("timeout reading request")
        if not chunk:
            fail("empty request" if not data else "malformed request: incomplete headers")
        data += chunk
    lines = head.replace(b"\r\n", b"\n").split(b"\n")
    if not lines or not lines[0]:
        fail("malformed request: empty request line")
    parts = lines[0].split()
    if len(parts) != 3 or not parts[2].startswith(b"HTTP/"):
        fail("malformed request line %r" % (lines[0],))
    try:
        method = parts[0].decode("ascii")
        target = parts[1].decode("ascii")
        parts[2].decode("ascii")
    except UnicodeDecodeError:
        fail("malformed request line %r" % (lines[0],))
    if not method.isalpha():
        fail("malformed method %r" % (method,))
    return method, target, lines[1:], rest


def body_framing(headers):
    clen = None
    chunked = False
    for line in headers:
        if b":" in line:
            k, v = line.split(b":", 1)
            key = k.strip().lower()
            val = v.strip()
            if key == b"content-length":
                try:
                    n = int(val)
                except ValueError:
                    return None, False, "bad"
                if n < 0 or (clen is not None and clen != n):
                    return None, False, "bad"
                clen = n
            elif key == b"transfer-encoding":
                if b"chunked" in val.lower():
                    chunked = True
    return clen, chunked, None


def read_body_exact(conn, rest, clen, deadline):
    if clen <= 0:
        return b""
    got = bytearray(rest[:clen])
    while len(got) < clen:
        left = deadline - time.monotonic()
        if left <= 0:
            fail("timeout reading request body")
        conn.settimeout(left)
        try:
            chunk = conn.recv(min(4096, clen - len(got)))
        except socket.timeout:
            fail("timeout reading request body")
        if not chunk:
            fail("malformed request: truncated body")
        got.extend(chunk)
    return bytes(got)


def consume_body(conn, rest, headers, deadline):
    clen, chunked, bad = body_framing(headers)
    if bad is not None:
        fail("malformed Content-Length")
    if chunked:
        fail("chunked request body not supported")
    if clen is None or clen <= 0:
        return
    if clen > 1 << 20:
        fail("request body too large")
    read_body_exact(conn, rest, clen, deadline)


def handle_request(
    conn, method, target, headers, rest, deadline, host, port, upload_path,
    proto="http", https_port=None
):
    path = target.split("?", 1)[0]
    if path == "/upload":
        clen, chunked, bad = body_framing(headers)
        err = None
        if method not in ("PUT", "POST"):
            err = (405, "Method Not Allowed")
        elif bad is not None:
            err = (400, "Bad Request")
        elif chunked or clen is None:
            err = (411, "Length Required")
        elif clen > MAX_UPLOAD:
            err = (413, "Payload Too Large")
        if err is not None:
            status, text = err
            body = (text.lower().replace(" ", "-") + "\n").encode()
            hdr = reply_headers(
                "%d %s" % (status, text),
                [
                    "Content-Type: text/plain",
                    "Content-Length: %d" % len(body),
                ],
            )
            conn.sendall(hdr + body)
            print("host: %s %s %s %d" % (proto, method, target, status), flush=True)
        else:
            data = read_body_exact(conn, rest, clen, deadline)
            try:
                with open(upload_path, "wb") as f:
                    f.write(data)
            except OSError as e:
                fail("cannot write upload file: %s" % (e,))
            send_response(
                conn,
                method,
                target,
                path,
                host,
                port,
                deadline,
                upload_bytes=len(data),
                proto=proto,
                https_port=https_port,
            )
    else:
        consume_body(conn, rest, headers, deadline)
        send_response(
            conn, method, target, path, host, port, deadline,
            proto=proto, https_port=https_port
        )


def serve(port, expect_requests, secs, host, upload_path, https_port=None):
    deadline = time.monotonic() + secs
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(8)
    print("host: http listening", flush=True)
    served = 0
    try:
        while served < expect_requests:
            left = deadline - time.monotonic()
            if left <= 0:
                fail("timeout after %d of %d requests" % (served, expect_requests))
            s.settimeout(left)
            try:
                conn, _ = s.accept()
            except socket.timeout:
                fail("timeout after %d of %d requests" % (served, expect_requests))
            try:
                conn.settimeout(max(0.001, deadline - time.monotonic()))
                method, target, headers, rest = read_request(conn, deadline)
                handle_request(
                    conn, method, target, headers, rest, deadline,
                    host, port, upload_path, https_port=https_port
                )
                served += 1
                if served < expect_requests and time.monotonic() >= deadline:
                    fail("timeout after %d of %d requests" % (served, expect_requests))
            finally:
                conn.close()
    except OSError as e:
        fail("socket error: %s" % (e,))
    finally:
        s.close()
    print("host: http ok", flush=True)


def main():
    a = sys.argv[1:]
    if len(a) in (4, 5, 6, 7) and a[0] == "serve":
        host = a[4] if len(a) >= 5 else "10.0.2.2"
        upload_path = a[5] if len(a) >= 6 else "build/http_upload.bin"
        https_port = int(a[6]) if len(a) == 7 else None
        serve(int(a[1]), int(a[2]), float(a[3]), host, upload_path, https_port)
    else:
        print(__doc__)
        sys.exit(2)


if __name__ == "__main__":
    main()
