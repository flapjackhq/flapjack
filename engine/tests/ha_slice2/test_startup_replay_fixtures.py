"""Offline transport proof for large local replay fixtures."""
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import socket
import sys
import threading
from types import SimpleNamespace
import unittest
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'ha_slice1'))
from step1_probe import request
from startup_replay_cases import StartupReplayCases


class StartupReplayFixtureTest(unittest.TestCase):
    def test_bulk_fixture_reuses_connections_and_preserves_numbered_bytes(self):
        stored = {}
        lock = threading.Lock()
        class Handler(BaseHTTPRequestHandler):
            protocol_version = 'HTTP/1.1'
            def log_message(self, *args):
                pass
            def do_PUT(self):
                body = self.rfile.read(int(self.headers['Content-Length']))
                with lock:
                    status = 200 if self.headers.get('If-None-Match') == '*' and self.path not in stored else 412
                    if status == 200:
                        stored[self.path] = body
                self.send_response(status)
                self.send_header('Content-Length', '0')
                self.end_headers()
        class Server(ThreadingHTTPServer):
            daemon_threads = True
            connections = 0
            def get_request(self):
                connection, address = super().get_request()
                connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                self.connections += 1
                return connection, address
        server = Server(('127.0.0.1', 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        owner = self
        class Fixture(StartupReplayCases):
            store = SimpleNamespace(real_s3=False, endpoint=f'http://127.0.0.1:{server.server_port}')
            bucket, prefix = 'fixture', 'fixture'
            assertEqual = owner.assertEqual
            def engine(self, **kwargs):
                return SimpleNamespace(close=lambda: None)
            def remote(self, key, method='GET', body=None, headers=None):
                return request(self.store.endpoint + f'/{self.bucket}/{self.prefix}/' + key, method, body, headers)
        try:
            Fixture().startup_backlog(1, 512)
            self.assertEqual(len(stored), 513)
            previous = ''
            for number, (_, wire) in enumerate(sorted(stored.items())):
                obj = json.loads(wire)
                self.assertEqual(obj['slot'], number + 1)
                self.assertEqual(obj['previous_hash'], previous)
                previous = hashlib.sha256(wire).hexdigest()
            self.assertLess(server.connections, len(stored) / 10,
                            'bulk setup must not consume an ephemeral port per log object')
            print(f'Local fixture transport: {len(stored)} conditional PUTs, {server.connections} connections')
        finally:
            server.shutdown()
            server.server_close()
            thread.join()


if __name__ == '__main__':
    unittest.main()
