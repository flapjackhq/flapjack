"""The protocol driver must discover its child's listener, never a neighbour's."""
import concurrent.futures
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import sys
import tempfile
import textwrap
import threading
import time
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'ha_slice1'))
from step1_probe import Engine, api


class EngineStartupTests(unittest.TestCase):
    def test_healthy_neighbour_cannot_finish_an_unbound_child_startup(self):
        class Neighbour(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass
            def do_GET(self):
                wire = b'{"owner":"neighbour"}'
                self.send_response(200)
                self.send_header('Content-Length', str(len(wire)))
                self.end_headers()
                self.wfile.write(wire)
        neighbour = ThreadingHTTPServer(('127.0.0.1', 0), Neighbour)
        thread = threading.Thread(target=neighbour.serve_forever, daemon=True)
        thread.start()
        created = []
        try:
            with tempfile.TemporaryDirectory(prefix='owned-engine-listener-') as folder:
                root = Path(folder)
                ready, release = root / 'child.ready', root / 'release'
                binary = root / 'delayed-engine'
                binary.write_text('#!' + sys.executable + '\n' + textwrap.dedent('''\
                    from http.server import BaseHTTPRequestHandler, HTTPServer
                    import json, os, pathlib, sys, time
                    pathlib.Path(os.environ['CHILD_READY']).write_text('child started')
                    deadline = time.monotonic() + 5
                    while not pathlib.Path(os.environ['CHILD_RELEASE']).exists():
                        if time.monotonic() >= deadline:
                            raise RuntimeError('fixture was not released')
                        time.sleep(.01)
                    class Handler(BaseHTTPRequestHandler):
                        def log_message(self, *args):
                            pass
                        def do_GET(self):
                            wire = json.dumps({'owner': os.getpid()}).encode()
                            self.send_response(200)
                            self.send_header('Content-Length', str(len(wire)))
                            self.end_headers()
                            self.wfile.write(wire)
                    host, port = sys.argv[sys.argv.index('--bind-addr') + 1].rsplit(':', 1)
                    server = HTTPServer((host, int(port)), Handler)
                    print('Local: http://127.0.0.1:' + str(server.server_port), flush=True)
                    server.serve_forever()
                '''))
                binary.chmod(0o755)
                env = {'CHILD_READY': str(ready), 'CHILD_RELEASE': str(release)}
                # Reproduce a selected port occupied by a healthy neighbour
                # while this child is still behind its positive startup gate.
                with patch('step1_probe.free_port', return_value=neighbour.server_port):
                    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                        future = pool.submit(Engine, binary, root / 'data', env, startup_timeout=5)
                        try:
                            deadline = time.monotonic() + 3
                            while not ready.exists():
                                self.assertLess(time.monotonic(), deadline, 'child did not reach startup gate')
                                time.sleep(.01)
                        finally:
                            release.touch()
                        engine = future.result(timeout=8)
                        created.append(engine)
                        self.assertEqual(api(engine.base, '/owner'), {'owner': engine.process.pid})
                        self.assertNotEqual(engine.base, f'http://127.0.0.1:{neighbour.server_port}')
        finally:
            for engine in created:
                engine.close()
                self.assertIsNotNone(engine.process.returncode)
            neighbour.shutdown()
            neighbour.server_close()
            thread.join()


if __name__ == '__main__':
    unittest.main()
