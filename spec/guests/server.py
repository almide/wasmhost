# SPDX-License-Identifier: MIT OR Apache-2.0
"""The far end of spec/network_test.almd: an HTTP server on 127.0.0.1.

Prints the port it listens on, then answers every request 200 with the
x-secret header it was sent, both in an x-echo header and in the body:
"echo <body> secret=<x-secret> guest=<x-guest>". Runs until it is stopped,
or for two minutes at most, so a test that fails before it stops the server
leaves nothing running.
"""
import http.server
import os
import sys
import threading


class Echo(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_POST(self):
        length = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(length).decode("utf-8", "replace")
        secret = self.headers.get("x-secret", "-")
        guest = self.headers.get("x-guest", "-")
        out = f"echo {body} secret={secret} guest={guest}".encode()
        self.send_response(200)
        self.send_header("x-echo", secret)
        self.send_header("content-length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    do_GET = do_POST

    def log_message(self, *args):
        pass


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Echo)
print(server.server_address[1], flush=True)
sys.stdout.close()
threading.Timer(120, lambda: os._exit(0)).start()
server.serve_forever()
