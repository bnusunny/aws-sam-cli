#!/usr/bin/env python3
"""Redirecting HTTPS, plain HTTP and FTP servers for tests/installer/https-cases.sh.

  servers.py <www dir> <evil dir> <cert.pem> <key.pem> <ports file>

All three listen on 127.0.0.1 only, on ports the kernel picks (bind to 0); the bound ports are
written to <ports file> as "<https> <http> <ftp>" once every socket is listening, so there is
no window in which another process can take a port.

HTTPS (<cert.pem>), by path prefix:
  /real/<p>     serves <www dir>/<p>
  /two/<p>      302 -> https://127.0.0.1:<https>/one/<p>  (two hops, like GitHub's
  /one/<p>      302 -> https://127.0.0.1:<https>/real/<p>  latest -> tag -> asset host)
  /rel/<p>      302 -> /real/<p>  (a relative Location)
  /to-http/<p>  302 -> http://127.0.0.1:<http>/<basename of p>
  /to-ftp/<p>   302 -> ftp://127.0.0.1:<ftp>/<basename of p>
  /loop/<p>     302 -> /loop/<p>
The plain HTTP and FTP servers serve <evil dir> by basename and log every file they serve to
stderr ("PLAIN-HTTP served ...", "PLAIN-FTP served ..."), so a test can show that nothing was
fetched over plaintext. Adapted from the r17 review's repro (analysis/r17-review-repro).
"""
import http.server
import os
import socket
import ssl
import sys
import threading

WWW, EVIL, CERT, KEY, PORTS = sys.argv[1:6]


def listener():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    s.listen(8)
    return s


class Https(http.server.BaseHTTPRequestHandler):
    def redirect(self, loc):
        self.send_response(302)
        self.send_header("Location", loc)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_GET(self):
        prefix, _, rest = self.path.lstrip("/").partition("/")
        name = rest.rsplit("/", 1)[-1]
        if prefix == "real":
            path = os.path.normpath(os.path.join(WWW, rest))
            if not path.startswith(WWW + os.sep) or not os.path.isfile(path):
                self.send_error(404)
                return
            with open(path, "rb") as fh:
                body = fh.read()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif prefix == "two":
            self.redirect(f"https://127.0.0.1:{P1}/one/{rest}")
        elif prefix == "one":
            self.redirect(f"https://127.0.0.1:{P1}/real/{rest}")
        elif prefix == "rel":
            self.redirect(f"/real/{rest}")
        elif prefix == "to-http":
            self.redirect(f"http://127.0.0.1:{P2}/{name}")
        elif prefix == "to-ftp":
            self.redirect(f"ftp://127.0.0.1:{P3}/{name}")
        elif prefix == "loop":
            self.redirect(f"/loop/{rest}")
        else:
            self.send_error(404)

    def log_message(self, *a):
        sys.stderr.write("https: " + (a[0] % a[1:]) + "\n")


class Plain(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **k):
        super().__init__(*a, directory=EVIL, **k)

    def log_message(self, *a):
        sys.stderr.write("PLAIN-HTTP served: " + (a[0] % a[1:]) + "\n")


def ftp_session(c):
    f = c.makefile("rwb", buffering=0)

    def say(line):
        f.write((line + "\r\n").encode())

    say("220 test")
    data_l = None
    while True:
        line = f.readline()
        if not line:
            return
        cmd, _, arg = line.decode().strip().partition(" ")
        cmd = cmd.upper()
        p = os.path.join(EVIL, os.path.basename(arg))
        if cmd == "USER":
            say("331 ok")
        elif cmd == "PASS":
            say("230 ok")
        elif cmd == "SYST":
            say("215 UNIX Type: L8")
        elif cmd == "PWD":
            say('257 "/"')
        elif cmd in ("TYPE", "CWD"):
            say("200 ok")
        elif cmd == "SIZE":
            say(f"213 {os.path.getsize(p)}" if os.path.isfile(p) else "550 no")
        elif cmd == "EPSV":
            data_l = listener()
            say(f"229 Entering Extended Passive Mode (|||{data_l.getsockname()[1]}|)")
        elif cmd == "PASV":
            data_l = listener()
            dp = data_l.getsockname()[1]
            say(f"227 Entering Passive Mode (127,0,0,1,{dp // 256},{dp % 256})")
        elif cmd == "RETR" and data_l is not None and os.path.isfile(p):
            say("150 sending")
            dc, _ = data_l.accept()
            with open(p, "rb") as fh:
                dc.sendall(fh.read())
            dc.close()
            sys.stderr.write(f"PLAIN-FTP served: {arg}\n")
            say("226 done")
        elif cmd == "QUIT":
            say("221 bye")
            return
        else:
            say("550 no")


def ftp_server(s):
    while True:
        c, _ = s.accept()
        threading.Thread(target=ftp_session, args=(c,), daemon=True).start()


s1 = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Https)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(CERT, KEY)
s1.socket = ctx.wrap_socket(s1.socket, server_side=True)
s2 = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Plain)
s3 = listener()
P1, P2, P3 = s1.server_address[1], s2.server_address[1], s3.getsockname()[1]
threading.Thread(target=s2.serve_forever, daemon=True).start()
threading.Thread(target=ftp_server, args=(s3,), daemon=True).start()
tmp = PORTS + ".tmp"
with open(tmp, "w") as fh:
    fh.write(f"{P1} {P2} {P3}\n")
os.replace(tmp, PORTS)
s1.serve_forever()
