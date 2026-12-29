#!/usr/bin/env python3
"""Sends traffic through oproxy with the clients that people use.

    python tests/client_tests.py              # all of them
    python tests/client_tests.py curl go      # only these

Every client finds the proxy and the certificate to trust in the way that its own
documentation tells users to, posts a text over HTTP and HTTPS, and has to get it
back. The session must show the same text. The server's name exists only as a DNS
override in oproxy, so a client that goes around the proxy fails.

Needs Linux, where all of them read these settings from the environment, a debug
build of oproxy, and tests/requirements.txt. The browsers come from Playwright.
"""

from concurrent.futures import ThreadPoolExecutor
import gzip
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import ssl
import subprocess
import sys
import tempfile
import threading
import time

import trustme

from fixtures.isolated_proxy import IsolatedProxy

CLIENTS = Path(__file__).parent / "clients"
HOST = "origin.test"
TEXT = "Grüße, 世界 🌍\n" * 5_000


class Echo(BaseHTTPRequestHandler):
    """Returns what is posted, compressed for clients that accept it."""

    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        self.reply(b"<!doctype html><title>page</title>", "text/html")

    def do_POST(self):
        if "chunked" in self.headers.get("Transfer-Encoding", ""):
            body = b""
            while size := int(self.rfile.readline(), 16):
                body += self.rfile.read(size)
                self.rfile.readline()
            self.rfile.readline()
        else:
            body = self.rfile.read(int(self.headers["Content-Length"]))
        self.reply(body, "text/plain; charset=utf-8")

    def reply(self, body, mime):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        if "gzip" in self.headers.get("Accept-Encoding", ""):
            body = gzip.compress(body)
            self.send_header("Content-Encoding", "gzip")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def start_origin(context=None):
    server = ThreadingHTTPServer(("127.0.0.1", 0), Echo)
    server.daemon_threads = True
    if context:
        server.socket = context.wrap_socket(server.socket, server_side=True)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server.server_address[1]


def java(proxy, directory):
    store = directory / "java.p12"
    subprocess.run(["keytool", "-importcert", "-noprompt", "-alias", "oproxy", "-file",
                    proxy.ca_path, "-keystore", store, "-storepass", "changeit"],
                   check=True, capture_output=True)
    address, port = proxy.url.removeprefix("http://").split(":")
    return ["java", f"-Djavax.net.ssl.trustStore={store}",
            "-Djavax.net.ssl.trustStorePassword=changeit",
            f"-Dhttp.proxyHost={address}", f"-Dhttp.proxyPort={port}",
            f"-Dhttps.proxyHost={address}", f"-Dhttps.proxyPort={port}",
            CLIENTS / "Client.java"]


def commands(proxy, directory):
    """How to start each client. The URL is added at the end."""
    python = sys.executable
    return {
        "curl": lambda: ["curl", "-sS", "--compressed", "--data-binary", "@-"],
        "python-requests": lambda: [python, CLIENTS / "client_requests.py"],
        "python-httpx": lambda: [python, CLIENTS / "client_httpx.py"],
        "node": lambda: ["node", CLIENTS / "client.mjs"],
        "java": lambda: java(proxy, directory),
        "go": lambda: ["go", "run", CLIENTS / "client.go"],
        **{browser: lambda browser=browser: ["node", CLIENTS / "browser.mjs", browser]
           for browser in ("chromium", "firefox", "webkit")},
    }


def recorded(proxy, url):
    """The posted and the returned text in the session, once it is complete."""
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        answer = proxy.client.get(proxy.url + "/admin/sessions",
                                  params={"include_bodies": "true"}, timeout=5).json()
        for session in answer["sessions"]:
            request = session["request"]
            if (request["uri"], request["method"]) == (url, "POST") and session["response"]:
                return request["body"], session["response"]["body"]
        time.sleep(0.05)
    raise AssertionError("no complete session")


def check(name, command, proxy, ports):
    environment = {
        **os.environ,
        # Some clients read one spelling, and Go prefers the upper case.
        **dict.fromkeys(("http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"), proxy.url),
        # The shell may have hosts that go around proxies.
        "no_proxy": "", "NO_PROXY": "", "NODE_USE_ENV_PROXY": "1",
        "CURL_CA_BUNDLE": str(proxy.ca_path), "REQUESTS_CA_BUNDLE": str(proxy.ca_path),
        "SSL_CERT_FILE": str(proxy.ca_path), "NODE_EXTRA_CA_CERTS": str(proxy.ca_path),
    }
    try:
        command = command()
        for scheme, port in ports.items():
            url = f"{scheme}://{HOST}:{port}/{name}"
            done = subprocess.run([*command, url], input=TEXT.encode(), env=environment,
                                  capture_output=True, timeout=120)
            assert done.returncode == 0, f"{scheme}: {done.stderr.decode(errors='replace')}"
            assert done.stdout.decode() == TEXT, f"{scheme}: got {done.stdout[:200]}"
            assert recorded(proxy, url) == (TEXT, TEXT), f"{scheme}: the session differs"
    except (AssertionError, OSError, subprocess.SubprocessError) as error:
        print(f"[FAIL] {name}: {error}")
        return False
    print(f"[PASS] {name}")
    return True


def main():
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    trustme.CA().issue_cert(HOST).configure_cert(context)
    ports = {"http": start_origin(), "https": start_origin(context)}
    with tempfile.TemporaryDirectory() as directory, IsolatedProxy("true") as proxy:
        override = {HOST: "127.0.0.1"}
        proxy.client.post(proxy.url + "/admin/dns", json=override, timeout=5).raise_for_status()
        known = commands(proxy, Path(directory))
        names = sys.argv[1:] or known
        with ThreadPoolExecutor(4) as pool:
            passed = list(pool.map(lambda name: check(name, known[name], proxy, ports), names))
    return 0 if all(passed) else 1


if __name__ == "__main__":
    sys.exit(main())
