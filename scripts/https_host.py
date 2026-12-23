#!/usr/bin/env python3
"""Host side of the guest HTTPS (TLS 1.3) client test (scripts/test.sh).

Usage:
  https_host.py serve PORT EXPECT SECS [HOST [UPLOAD_PATH [CERT [KEY [MODE [ERR_EXPECT]]]]]]

MODE is "tls13" (default) or "tls12" (TLS 1.2 only, to test client rejection).
ERR_EXPECT is the number of TLS handshake failures the client is expected to
trigger (for untrusted/expired/wrong-host/TLS1.2 tests). EXPECT is the number
of HTTPS HTTP requests to serve. The server serves requests sequentially with
one connection each and reuses http_host.py's HTTP endpoint behavior; markers
are `host: https listening`, `host: https <method> <path> <status>`,
`host: https upload <METHOD> <N>`, `host: https handshake-error`,
`host: https ok` or `host: FAIL ...`.
"""
import socket
import ssl
import sys
import time

import http_host


def fail(msg):
    print("host: FAIL " + msg, flush=True)
    sys.exit(1)


def serve(port, expect_requests, secs, host, upload_path, cert, key, mode, err_expect):
    deadline = time.monotonic() + secs
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(certfile=cert, keyfile=key)
    if mode == "tls12":
        ctx.minimum_version = ssl.TLSVersion.TLSv1_2
        ctx.maximum_version = ssl.TLSVersion.TLSv1_2
    else:
        ctx.minimum_version = ssl.TLSVersion.TLSv1_3
        ctx.maximum_version = ssl.TLSVersion.TLSv1_3
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(8)
    print("host: https listening", flush=True)
    served = 0
    errors = 0
    try:
        while served < expect_requests or errors < err_expect:
            left = deadline - time.monotonic()
            if left <= 0:
                fail(
                    "timeout after %d/%d requests and %d/%d handshake errors"
                    % (served, expect_requests, errors, err_expect)
                )
            s.settimeout(left)
            try:
                raw, _ = s.accept()
            except socket.timeout:
                fail("timeout waiting for guest connection")
            tls_conn = None
            try:
                raw.settimeout(max(0.001, deadline - time.monotonic()))
                try:
                    tls_conn = ctx.wrap_socket(raw, server_side=True)
                except (ssl.SSLError, OSError):
                    errors += 1
                    print("host: https handshake-error", flush=True)
                    raw.close()
                    if errors > err_expect:
                        fail("unexpected TLS handshake failure")
                    continue
                if served >= expect_requests:
                    fail("unexpected successful TLS handshake")
                tls_conn.settimeout(max(0.001, deadline - time.monotonic()))
                method, target, headers, rest = http_host.read_request(
                    tls_conn, deadline
                )
                http_host.handle_request(
                    tls_conn,
                    method,
                    target,
                    headers,
                    rest,
                    deadline,
                    host,
                    port,
                    upload_path,
                    proto="https",
                )
                served += 1
            except (ssl.SSLError, OSError):
                if served < expect_requests:
                    fail("TLS socket error while serving request")
            finally:
                if tls_conn is not None:
                    tls_conn.close()
                else:
                    raw.close()
    except OSError as e:
        fail("socket error: %s" % (e,))
    finally:
        s.close()
    print("host: https ok", flush=True)


def main():
    a = sys.argv[1:]
    if len(a) >= 4 and a[0] == "serve":
        port = int(a[1])
        expect = int(a[2])
        secs = float(a[3])
        host = a[4] if len(a) >= 5 else "10.0.2.2"
        upload = a[5] if len(a) >= 6 else "build/https_upload.bin"
        cert = a[6] if len(a) >= 7 else "scripts/t/tls/rsa_leaf.pem"
        key = a[7] if len(a) >= 8 else "scripts/t/tls/rsa_leaf.key"
        mode = a[8] if len(a) >= 9 else "tls13"
        err_expect = int(a[9]) if len(a) >= 10 else 0
        serve(port, expect, secs, host, upload, cert, key, mode, err_expect)
    else:
        print(__doc__)
        sys.exit(2)


if __name__ == "__main__":
    main()
