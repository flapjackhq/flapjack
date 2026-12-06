import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location('baseline', Path(__file__).with_name('run.py'))
b = importlib.util.module_from_spec(spec)
spec.loader.exec_module(b)

class BaselineTest(unittest.TestCase):
    def test_false_and_zero_are_not_missing(self):
        r = b.answer('ours', {'nbHits': 0, 'processingTimeMS': 0,
                             'exhaustiveNbHits': False, 'hits': []})
        self.assertEqual(r['total'], 0)
        self.assertEqual(r['processing_ms'], 0)
        self.assertIs(r['exact'], False)

    def test_numerically_equal_meili_count_remains_estimate(self):
        r = b.answer('meilisearch', {'estimatedTotalHits': 3005333,
                                     'processingTimeMs': 0, 'hits': []})
        self.assertIs(r['exact'], False)
        self.assertIsNone(r['cutoff_observed'])
        self.assertEqual(r['semantics'], 'estimatedTotalHits; default cutoff')

    def test_typesense_cutoff_is_not_an_exact_count(self):
        r = b.answer('typesense', {'found': 4, 'search_time_ms': 5,
                                   'search_cutoff': True, 'hits': []})
        self.assertIs(r['exact'], False)
        # Even a non-cutoff default response has no independent exactness flag.
        r = b.answer('typesense', {'found': 4, 'search_time_ms': 5, 'hits': []})
        self.assertIsNone(r['exact'])

    def test_errors_never_enter_latency_percentiles(self):
        rows = [dict(status=200, header_ms=10, processing_ms=0),
                dict(status=503, header_ms=1), dict(status=None, elapsed_ms=300000)]
        s = b.summarize(rows)
        self.assertEqual(s['headers']['p50'], 10)
        self.assertEqual(s['answered'], 1)
        self.assertEqual(s['refused'], 1)
        self.assertEqual(s['unanswered'], 1)
        self.assertFalse(s['complete'])

    def test_no_observations_are_not_a_complete_measurement(self):
        summary=b.summarize([])
        self.assertFalse(summary['complete'])
        self.assertIsNone(summary['headers'])
        self.assertIsNone(summary['processing'])

    def test_cleanup_refuses_foreign_owned_data_and_preserves_it(self):
        import tempfile
        import os
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp); folder=root/'data';folder.mkdir()
            file=folder/'record';file.write_text('kept')
            actual=os.getuid()
            with patch.object(b.os,'getuid',return_value=actual+1):
                with self.assertRaisesRegex(PermissionError,'foreign owner'):
                    b.verify_data_ownership(root)
            self.assertEqual(file.read_text(),'kept')
            self.assertEqual(b.verify_data_ownership(root)['entries'],3)

    def test_unanswered_work_is_stopped_without_repeating_the_sample(self):
        from types import SimpleNamespace
        import copy
        restarts=[]
        server=SimpleNamespace(restart=lambda:restarts.append('isolated'))
        row={'alone':[{'status':None,'elapsed_ms':300000,'error':'TimeoutError'}],
             'at_20':[{'status':200,'header_ms':5}]}
        original=copy.deepcopy(row)
        self.assertTrue(b.isolate_unanswered(server,row))
        self.assertEqual(row,original)
        self.assertEqual(restarts,['isolated'])
        self.assertFalse(b.isolate_unanswered(server,{'alone':[{'status':503}], 'at_20':[]}))
        self.assertEqual(restarts,['isolated'])

    def test_timeout_stops_that_row_and_does_not_invent_missing_samples(self):
        from unittest.mock import patch
        server=object.__new__(b.Container)
        server.engine='ours';server.base='http://127.0.0.1:1';server.headers={}
        with patch.object(b,'request',return_value={'status':None,'elapsed_ms':300000,'error':'TimeoutError'}) as send:
            row=server.measure({'shape':'two-common','query':'reading lamp'},False,3)
        self.assertEqual(send.call_count,1)
        self.assertEqual(len(row['alone']),1)
        self.assertEqual(row['at_20'],[])
        self.assertFalse(row['alone_summary']['complete'])
        self.assertEqual(row['alone_summary']['expected'],3)
        self.assertEqual(row['at_20_summary']['expected'],20)

    def test_http_deadline_isolates_unfinished_work_before_the_next_row(self):
        from types import SimpleNamespace
        from unittest.mock import patch
        for status in (408,504):
            with self.subTest(status=status):
                server=object.__new__(b.Container)
                server.engine='ours';server.base='http://127.0.0.1:1';server.headers={}
                restarted=[];server.restart=lambda:restarted.append(status)
                with patch.object(b,'request',return_value={'status':status,'header_ms':300000,'elapsed_ms':300001,'body':{'message':'deadline'}}) as send:
                    row=server.measure({'shape':'two-common','query':'reading lamp'},False,3)
                self.assertEqual(send.call_count,1)
                self.assertEqual(row['at_20'],[])
                self.assertFalse(row['alone_summary']['complete'])
                self.assertTrue(b.isolate_unanswered(server,row))
                self.assertEqual(restarted,[status])
                self.assertEqual(row['alone'][0]['status'],status)
                self.assertEqual(row['alone'][0]['header_ms'],300000)

    def test_render_aggregates_the_complete_natural_sample_plan(self):
        rows=[]
        for case in [r for r in b.cases() if r['shape']=='natural-two-word']:
            alone=[dict(status=200,header_ms=1,processing_ms=0,total=5,exact=False)]*3
            burst=alone[:1]*20
            rows.append(dict(**case,mode='default',alone=alone,at_20=burst,
                             alone_summary=b.summarize(alone,3),at_20_summary=b.summarize(burst,20)))
        rendered=b.render({'engines':{'ours':{'rows':rows}}})
        self.assertIn('sent=90/90+600/600',rendered)

    def test_twenty_wave_has_twenty_ready_workers(self):
        import threading
        results=b.run_wave(lambda i:(i,threading.get_ident()))
        self.assertEqual(sorted(i for i,_ in results),list(range(20)))
        self.assertEqual(len({tid for _,tid in results}),20)

    def test_required_shapes_and_native_default_controls(self):
        rows = b.cases()
        for text in ['reading lamp', 'reading la', 'reading l', 'reading lamx',
                     'a', 'wo', 'reading lamp shade', 'lamp 2960001']:
            self.assertIn(text, [r['query'] for r in rows])
        self.assertEqual(len([r for r in rows if r['shape'] == 'natural-two-word']), 30)
        request = b.search_request('typesense', 'reading la', False)
        self.assertNotIn('exhaustive_search', request)
        self.assertEqual(b.search_request('typesense', 'reading la', True)['exhaustive_search'], True)
        self.assertNotIn('searchCutoffMs', b.search_request('meilisearch', 'reading la', False))

    def test_per_record_import_errors_are_not_http_success(self):
        with self.assertRaisesRegex(ValueError, 'import rejected'):
            b.check_import(b'{"success":true}\n{"success":false,"error":"bad"}', 2)
        with self.assertRaisesRegex(ValueError, 'count'):
            b.check_import(b'{"success":true}', 2)
        b.check_import(b'{"success":true}\n{"success":true}', 2)

    def test_header_status_survives_an_invalid_response_body(self):
        from unittest.mock import patch
        import io
        class Response(io.BytesIO):
            status = 500
        with patch.object(b.urllib.request, 'urlopen', return_value=Response(b'not json')):
            r = b.request('http://127.0.0.1:1', '/query')
        self.assertEqual(r['status'], 500)
        self.assertGreaterEqual(r['header_ms'], 0)
        self.assertEqual(r['error'], 'JSONDecodeError')

    def test_published_wait_accepts_task_zero_and_does_not_return_on_ack(self):
        from unittest.mock import patch
        server = object.__new__(b.Container)
        server.engine = 'meilisearch'
        answers = iter([{'status': 'enqueued'}, {'status': 'processing'}, {'status': 'succeeded'}])
        paths = []
        def call(path):
            paths.append(path)
            return next(answers)
        server.call = call
        with patch.object(b.time, 'sleep'):
            server.wait_task(0)
        self.assertEqual(paths, ['/tasks/0'] * 3)

    def test_ingest_requires_exact_metadata_after_publication(self):
        import tempfile
        server = object.__new__(b.Container)
        server.engine = 'ours'
        server.memory = {'rss_end_bytes': 1}
        calls = []
        def call(path, method='GET', body=None):
            calls.append((path, method))
            if method == 'POST': return {'taskID': 0}
            return {'items': [{'name': b.INDEX, 'entries': 1}]}
        server.call = call
        server.wait_task = lambda task: calls.append(('published', task))
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / 'records'
            source.write_text('{"objectID":"a"}\n{"objectID":"b"}\n')
            with self.assertRaisesRegex(b.AcknowledgedDataLost, 'acknowledged records'):
                server.ingest(source)
        self.assertEqual(calls, [(f'/1/indexes/{b.INDEX}/batch', 'POST'),
                                 ('published', 0), ('/1/indexes', 'GET')])

    def test_header_clock_precedes_body_read_without_a_scheduler_allowance(self):
        import io
        from unittest.mock import patch
        for status in (200,503):
            with self.subTest(status=status):
                state={'opened':False,'body':False}
                class Response(io.BytesIO):
                    status=200
                    def read(self,*args):
                        state['body']=True
                        return super().read(*args)
                def open_response(*args,**kwargs):
                    state['opened']=True
                    response=Response(b'{"nbHits":0}')
                    if status==503:
                        raise b.urllib.error.HTTPError(args[0].full_url,503,'busy',{},response)
                    return response
                def clock():
                    return 9000000 if state['body'] else 2000000 if state['opened'] else 0
                with patch.object(b.urllib.request,'urlopen',side_effect=open_response), patch.object(b.time,'perf_counter_ns',side_effect=clock):
                    r=b.request('http://127.0.0.1:1','/query')
                self.assertEqual(r['status'],status)
                self.assertEqual(r['header_ms'],2)
                self.assertEqual(r['elapsed_ms'],9)
                self.assertEqual(r['body']['nbHits'],0)

    def test_http_refusal_is_not_retried(self):
        import http.server
        import threading
        class Handler(http.server.BaseHTTPRequestHandler):
            calls = 0
            def do_POST(self):
                Handler.calls += 1
                self.rfile.read(int(self.headers['Content-Length']))
                self.send_response(503)
                self.end_headers()
                self.wfile.write(b'{"message":"busy"}')
            def log_message(self, *args): pass
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        thread = threading.Thread(target=server.serve_forever); thread.start()
        try:
            r = b.request(f'http://127.0.0.1:{server.server_port}', '/query', 'POST', {}, {})
            self.assertEqual(r['status'], 503)
            self.assertEqual(Handler.calls, 1)
        finally:
            server.shutdown(); thread.join(); server.server_close()

if __name__ == '__main__': unittest.main()
