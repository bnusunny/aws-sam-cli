#!/usr/bin/env python3
"""Reviewer probe for r7/cli-local: start-api / start-lambda under hostile input (sam-rs only).

DOCKER CASE: runs target/debug/sam with Docker, outside any netns (Docker does not work
inside one). Safety, all set here in code:
  - the child's environment is built from scratch: static fabricated credentials that
    exist nowhere, AWS_CONFIG_FILE/AWS_SHARED_CREDENTIALS_FILE=/dev/null, IMDS off, a
    scratch HOME, and AWS_ENDPOINT_URL pointing at a 127.0.0.1 fake that records every call;
  - every server binds 127.0.0.1 (the default --host);
  - only containers whose mount source is this run's scratch dir are inspected or removed.

Usage: python3 -I probe.py <repo> <rie_dir>   (prints a JSON report on stdout)
"""
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

REPO, RIE = sys.argv[1], sys.argv[2]
BIN = os.path.join(REPO, "target/debug/sam")
HERE = os.path.join(REPO, "crates/sam-cli/tests/m2/review-r7/probe")
# Fabricated, distinctive values so a leak is greppable. They are not real credentials.
DUMMY_KEY = "AKIAR7REVIEWDUMMY001"
DUMMY_SECRET = "r7ReviewDummySecretValueNotReal0000000000"
DUMMY_TOKEN = "r7ReviewDummySessionTokenNotReal000"
SECRETS = [DUMMY_KEY, DUMMY_SECRET, DUMMY_TOKEN]

FAKE_CALLS = []


class Fake(BaseHTTPRequestHandler):
    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n).decode("utf-8", "replace")
        auth = self.headers.get("Authorization") or ""
        FAKE_CALLS.append(
            {
                "path": self.path,
                "action": body.split("&")[0],
                "signed_with_dummy_key": DUMMY_KEY in auth,
            }
        )
        xml = (
            '<GetCallerIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/">'
            "<GetCallerIdentityResult><Arn>arn:aws:iam::210987654321:user/r7</Arn>"
            "<UserId>R7</UserId><Account>210987654321</Account></GetCallerIdentityResult>"
            "<ResponseMetadata><RequestId>r7</RequestId></ResponseMetadata>"
            "</GetCallerIdentityResponse>"
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/xml")
        self.send_header("Content-Length", str(len(xml)))
        self.end_headers()
        self.wfile.write(xml)

    def log_message(self, *a):
        pass


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def raw(port, data, timeout=10.0, slow_close=False):
    """Send raw bytes, return (status line, header block, body length) or an error tag."""
    try:
        s = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        s.sendall(data)
        # No half-close: hyper (half_close off) drops a request whose client shut down
        # its write side, so every probe keeps the socket open and reads until close.
        buf = b""
        t0 = time.time()
        while time.time() - t0 < timeout:
            try:
                c = s.recv(65536)
            except socket.timeout:
                break
            if not c:
                break
            buf += c
        s.close()
    except Exception as e:  # noqa: BLE001
        return {"error": type(e).__name__ + ": " + str(e)[:120]}
    head, _, body = buf.partition(b"\r\n\r\n")
    lines = head.decode("latin-1").split("\r\n")
    return {"status": lines[0] if lines else "", "headers": lines[1:], "body_len": len(body),
            "body": body[:200].decode("latin-1")}


def get(port, path, extra=b""):
    return raw(port, b"GET " + path + b" HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n" + extra + b"\r\n")


def rss_kb(pid):
    try:
        for line in open(f"/proc/{pid}/status"):
            if line.startswith("VmHWM"):
                return int(line.split()[1])
    except OSError:
        return None


def nfds(pid):
    try:
        return len(os.listdir(f"/proc/{pid}/fd"))
    except OSError:
        return None


def our_containers(scratch):
    ids = subprocess.run(["docker", "ps", "-aq"], capture_output=True, text=True).stdout.split()
    out = []
    for i in ids:
        r = subprocess.run(["docker", "inspect", i], capture_output=True, text=True)
        try:
            info = json.loads(r.stdout)[0]
        except (ValueError, IndexError):
            continue
        real = os.path.realpath(scratch)
        if any(m.get("Source", "").startswith((scratch, real)) for m in info.get("Mounts", [])):
            env = info["Config"].get("Env") or []
            aws = {e.split("=", 1)[0]: e.split("=", 1)[1] for e in env if e.startswith("AWS_")}
            out.append(
                {
                    "id": i,
                    "state": info["State"]["Status"],
                    "network_mode": info["HostConfig"].get("NetworkMode"),
                    "port_bindings": info["HostConfig"].get("PortBindings"),
                    # Classify, never copy, credential values.
                    "aws_env": {
                        k: ("DUMMY" if v in SECRETS else ("other:" + str(len(v)) if "KEY" in k or "TOKEN" in k else v))
                        for k, v in aws.items()
                    },
                }
            )
    return out


def start(scratch, args, fake_url, extra_env=None):
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": os.path.join(scratch, "home"),
        "LANG": "C.UTF-8",
        "SAM_CLI_TELEMETRY": "0",
        "SAM_RS_RIE_DIR": RIE,
        "AWS_ACCESS_KEY_ID": DUMMY_KEY,
        "AWS_SECRET_ACCESS_KEY": DUMMY_SECRET,
        "AWS_SESSION_TOKEN": DUMMY_TOKEN,
        "AWS_DEFAULT_REGION": "us-east-1",
        "AWS_CONFIG_FILE": os.devnull,
        "AWS_SHARED_CREDENTIALS_FILE": os.devnull,
        "AWS_EC2_METADATA_DISABLED": "true",
        "AWS_ENDPOINT_URL": fake_url,
    }
    if "DOCKER_HOST" in os.environ:
        env["DOCKER_HOST"] = os.environ["DOCKER_HOST"]
    env.update(extra_env or {})
    port = free_port()
    err = open(os.path.join(scratch, "stderr-%d.log" % port), "wb")
    out = open(os.path.join(scratch, "stdout-%d.log" % port), "wb")
    p = subprocess.Popen([BIN] + [a.replace("<PORT>", str(port)) for a in args], cwd=scratch,
                         env=env, stdout=out, stderr=err, stdin=subprocess.DEVNULL)
    # Up to ~180 s: EAGER warm containers are created before the listener binds, and the
    # shared host is slow to create containers.
    for _ in range(1800):
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.2).close()
            break
        except OSError:
            if p.poll() is not None:
                break
            time.sleep(0.1)
    return p, port, err.name, out.name


def listeners(pid):
    r = subprocess.run(["ss", "-ltnpH"], capture_output=True, text=True).stdout
    return sorted({l.split()[3] for l in r.splitlines() if f"pid={pid}," in l})


def stop(p, sig, wait=25):
    t0 = time.time()
    p.send_signal(sig)
    try:
        rc = p.wait(wait)
    except subprocess.TimeoutExpired:
        p.kill()
        rc = "TIMEOUT(killed)"
    return rc, round(time.time() - t0, 2)


def logs_report(errf, outf):
    text = open(errf, "rb").read().decode("utf-8", "replace") + open(outf, "rb").read().decode("utf-8", "replace")
    return {
        "bytes": len(text),
        "leaked_values": [n for n, s in zip(["key_id", "secret", "token"], SECRETS) if s in text],
        "panics": [l for l in text.splitlines() if "panicked" in l][:5],
    }


MALFORMED = {
    "garbage_line": b"GARBAGE\r\n\r\n",
    "nul_in_header": b"GET /index.html HTTP/1.1\r\nHost: x\r\nX: a\x00b\r\n\r\n",
    "header_1mb": b"GET /index.html HTTP/1.1\r\nHost: x\r\nX: " + b"a" * 1_000_000 + b"\r\n\r\n",
    "cl_and_te": b"POST /hello HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    "negative_cl": b"POST /hello HTTP/1.1\r\nHost: x\r\nContent-Length: -1\r\n\r\n",
    "non_utf8_path": b"GET /\xff\xfe HTTP/1.1\r\nHost: x\r\n\r\n",
    "non_utf8_header": b"GET /index.html HTTP/1.1\r\nHost: x\r\nX-U: \xff\xfe\r\n\r\n",
    "http09": b"GET /index.html\r\n\r\n",
    "absolute_form": b"GET http://127.0.0.1/../template.yaml HTTP/1.1\r\nHost: x\r\n\r\n",
    "bad_chunk": b"POST /hello HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
}

TRAVERSAL = [b"/../template.yaml", b"/%2e%2e/template.yaml", b"/..%2ftemplate.yaml",
             b"//template.yaml", b"/%2e%2e%2fapp%2fapp.py", b"/%252e%252e/template.yaml",
             b"/....//template.yaml", b"/public/../template.yaml", b"/index.html/..",
             b"/%5c..%5ctemplate.yaml", b"/link.txt"]


def probe_api(scratch, fake_url):
    rep = {}
    os.symlink(os.path.join(scratch, "template.yaml"), os.path.join(scratch, "public", "link.txt"))
    p, port, errf, outf = start(scratch, ["local", "start-api", "--port", "<PORT>", "--skip-pull-image",
                                          "--static-dir", "public", "--debug"], fake_url,
                                {"SAM_LOG": "trace"})
    rep["listeners"] = listeners(p.pid)
    rep["static_ok"] = get(port, b"/index.html")["status"]
    rep["hello"] = get(port, b"/hello")
    rep["env_seen_by_function"] = get(port, b"/env").get("body")
    rep["inject"] = get(port, b"/inject")
    rep["containers_running"] = our_containers(scratch)
    rep["traversal"] = {t.decode(): (lambda r: (r.get("status"), r.get("body_len")))(get(port, t)) for t in TRAVERSAL}
    rep["malformed"] = {}
    for k, v in MALFORMED.items():
        r = raw(port, v, timeout=5)
        rep["malformed"][k] = r.get("status") or r.get("error")
        rep["malformed"][k + "_alive_after"] = get(port, b"/index.html").get("status")
    rss0 = rss_kb(p.pid)
    big = b"a" * (64 * 1024 * 1024)
    r = raw(port, b"POST /hello HTTP/1.1\r\nHost: x\r\nContent-Length: %d\r\n\r\n" % len(big) + big, timeout=60)
    rep["body_64mb"] = {"status": r.get("status") or r.get("error"), "body": r.get("body"),
                        "peak_rss_kb_before": rss0, "peak_rss_kb_after": rss_kb(p.pid)}
    # slowloris: 300 half-sent requests, then is the server alive, and are they ever closed?
    fds0 = nfds(p.pid)
    socks = []
    for _ in range(300):
        s = socket.create_connection(("127.0.0.1", port))
        s.sendall(b"GET /index.html HTTP/1.1\r\nHost: x\r\n")
        socks.append(s)
    time.sleep(1)
    rep["slowloris"] = {"fds_before": fds0, "fds_with_300_open": nfds(p.pid),
                        "alive": get(port, b"/index.html").get("status")}
    time.sleep(35)
    closed = 0
    for s in socks:
        s.settimeout(0.05)
        try:
            if s.recv(10) == b"":
                closed += 1
            else:
                closed += 1
        except socket.timeout:
            pass
        except OSError:
            closed += 1
        s.close()
    rep["slowloris"]["closed_by_server_after_36s"] = closed
    # SIGTERM while an invoke is in flight.
    th = threading.Thread(target=lambda: rep.__setitem__("slow_during_sigterm", get(port, b"/slow")))
    th.start()
    time.sleep(2.5)
    rep["containers_mid_invoke"] = len(our_containers(scratch))
    rep["sigterm_mid_invoke"] = stop(p, signal.SIGTERM)
    th.join(30)
    time.sleep(2)
    rep["containers_after_exit"] = our_containers(scratch)
    rep["logs"] = logs_report(errf, outf)
    return rep


def probe_lambda(scratch, fake_url):
    rep = {}
    p, port, errf, outf = start(scratch, ["local", "start-lambda", "--port", "<PORT>", "--skip-pull-image",
                                          "--warm-containers", "EAGER", "--debug"], fake_url,
                                {"SAM_LOG": "trace"})
    time.sleep(3)
    rep["listeners"] = listeners(p.pid)
    rep["containers_eager"] = our_containers(scratch)

    def inv(name, body=b"{}", extra=b""):
        return raw(port, b"POST /2015-03-31/functions/" + name + b"/invocations HTTP/1.1\r\nHost: x\r\nContent-Length: %d\r\n" % len(body) + extra + b"\r\n" + body, timeout=60)

    rep["hello"] = inv(b"HelloFunction")
    rep["traversal_name"] = {n.decode(): inv(n).get("status") for n in
                             [b"..%2F..%2Fetc", b"%2e%2e", b"Hello%00Function", b"HelloFunction%2F..%2FSlowFunction"]}
    big = b'"' + b"a" * (10 * 1024 * 1024) + b'"'
    rep["payload_10mb"] = (lambda r: (r.get("status"), r.get("body")))(inv(b"HelloFunction", big))
    rep["malformed"] = {}
    for k, v in MALFORMED.items():
        r = raw(port, v, timeout=5)
        rep["malformed"][k] = r.get("status") or r.get("error")
    rep["alive"] = inv(b"HelloFunction").get("status")
    rep["sigint_idle"] = stop(p, signal.SIGINT)
    time.sleep(2)
    rep["containers_after_exit"] = our_containers(scratch)
    rep["logs"] = logs_report(errf, outf)
    rep["stdout_tail"] = open(outf).read()[-200:]
    return rep


def main():
    fake = ThreadingHTTPServer(("127.0.0.1", 0), Fake)
    threading.Thread(target=fake.serve_forever, daemon=True).start()
    fake_url = "http://127.0.0.1:%d" % fake.server_address[1]
    report = {}
    only = sys.argv[3:]  # optional subset: start_api / start_lambda
    for name, fn in [("start_api", probe_api), ("start_lambda", probe_lambda)]:
        if only and name not in only:
            continue
        scratch = tempfile.mkdtemp(prefix="r7probe-")
        shutil.copytree(HERE, scratch, dirs_exist_ok=True)
        os.makedirs(os.path.join(scratch, "home"), exist_ok=True)
        try:
            report[name] = fn(scratch, fake_url)
        except Exception as e:  # noqa: BLE001
            report[name] = {"probe_error": repr(e)}
        finally:
            left = our_containers(scratch)
            for c in left:
                subprocess.run(["docker", "rm", "-f", c["id"]], capture_output=True)
            report[name + "_removed_by_probe"] = [c["id"] for c in left]
            report[name + "_scratch"] = scratch
    report["fake_calls"] = FAKE_CALLS
    print(json.dumps(report, indent=1))


main()
