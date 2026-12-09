"""Offline verdict and fixture contracts; live performance is checked by run.py."""
import json
from pathlib import Path
import sys
import unittest
import tempfile
import itertools
from unittest.mock import Mock, patch
sys.path.insert(0, str(Path(__file__).parent))
from run import queries, product, summarize, violations, row_failures
import run as runner
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from product_scorecard import collect
from nightly_verdict import evaluate


class GateTests(unittest.TestCase):
    def test_query_kinds_have_thirty_distinct_requests_and_real_hits(self):
        groups = queries()
        self.assertEqual(set(groups), {'prefix-1','prefix-2','word','two-words','typo','filtered-facet','empty-facet'})
        texts = []
        for kind, requests in groups.items():
            self.assertEqual(len(requests), 30)
            self.assertEqual(len({json.dumps(r, sort_keys=True) for r in requests}), 30)
            self.assertTrue(all(r['hitsPerPage'] == 20 for r in requests))
            if kind != 'empty-facet':
                texts.extend(r['query'] for r in requests)
        self.assertEqual(len(texts), len(set(texts)))
        self.assertTrue(all(len(r['query']) == 1 for r in groups['prefix-1']))
        self.assertTrue(all(len(r['query']) == 2 for r in groups['prefix-2']))
        self.assertTrue(all(r['query'] == '' and r['facets'] for r in groups['empty-facet']))
        # Every full word is deliberately present in this fixed product population.
        haystack = ' '.join(json.dumps(product(i), ensure_ascii=False) for i in range(60)).lower()
        self.assertTrue(all(r['query'] in haystack for r in groups['word']))

    def test_products_are_same_shape_with_unique_searchable_values(self):
        records = [product(i) for i in range(100)]
        self.assertTrue(all(set(r) == set(records[0]) for r in records))
        for field in ('name', 'description', 'collection'):
            self.assertEqual(len({r[field] for r in records}), 100)
        self.assertGreater(len(json.dumps(records).encode()), 80000)

    def test_growth_and_tail_both_fail_with_no_floor_or_retry(self):
        samples = [{'wall_ms': n, 'processing_ms': 0} for n in range(1, 31)]
        small = summarize(samples)
        self.assertEqual(small['wall_median_ms'], 15.5)
        self.assertEqual(small['wall_p95_ms'], 29)
        good = dict(small, wall_median_ms=46.5, wall_p95_ms=100)
        self.assertEqual(violations({'word': {'SMALL': small, 'LARGE': good}}), [])
        for bad in (dict(good, wall_median_ms=46.5001), dict(good, wall_p95_ms=100.001)):
            self.assertEqual(len(violations({'word': {'SMALL': small, 'LARGE': bad}})), 1)
        huge = dict(good, wall_median_ms=140)
        self.assertTrue(violations({'word': {'SMALL': small, 'LARGE': good, 'NIGHTLY': huge}}))

    def test_size_is_part_of_the_failure_identity(self):
        rows=row_failures({'word':{'SMALL':{'wall_median_ms':1,'wall_p95_ms':1},'LARGE':{'wall_median_ms':4,'wall_p95_ms':101},'NIGHTLY':{'wall_median_ms':13,'wall_p95_ms':102}}})
        self.assertEqual(rows,{'word@64MB':['growth','tail'],'word@3GB':['growth','tail']})

    def test_stale_build_is_refused_before_starting_an_engine(self):
        from unittest.mock import patch
        import run
        with patch.object(sys, 'argv', ['gate','/unused/flapjack','--expected-revision','a'*40,'--output','/unused/output']), \
             patch.object(run.subprocess, 'check_output', return_value=json.dumps({'profile':'release','revision':'b'*40})), \
             patch.object(run, 'Engine') as engine:
            with self.assertRaisesRegex(ValueError, 'revision differs'):
                run.main()
            engine.assert_not_called()

    def test_unmeasured_or_incomplete_samples_are_not_green(self):
        for rows in ([], [{'wall_ms': 1, 'processing_ms': 0}] * 29,
                     [{'wall_ms': 0, 'processing_ms': 0}] * 30):
            with self.assertRaises(ValueError):
                summarize(rows)

    def test_main_keeps_phase_deltas_separate_while_interleaving_sizes(self):
        with tempfile.TemporaryDirectory() as folder:
            root=Path(folder);binary=root/'engine';binary.write_bytes(b'fixture')
            log=root/'engine.log';log.write_text('')
            engine=Mock(base='http://fixture');engine.log.name=str(log)
            totals=dict(seconds=0., planning=0., count=0, facets=0)
            issued=[];scrapes=[]
            rates={'small':.001,'large':.01,'nightly':.1}
            def query(base,path,method,body):
                size=path.split('/')[-2].removeprefix('search_speed_')
                issued.append((size,body))
                totals['seconds']+=rates[size];totals['planning']+=rates[size]/4
                totals['count']+=1;totals['facets']+=bool(body.get('facets'))
                return dict(nbHits=1,processingTimeMS=1)
            def scrape(url,*args,**kwargs):
                self.assertEqual(url,'http://fixture/metrics')
                self.assertEqual(kwargs.get('method',args[0]if args else'GET'),'GET')
                scrapes.append(url)
                text=(f'flapjack_query_phase_seconds_sum{{phase="collect",execution_path="relevance"}} {totals["seconds"]}\n'
                      f'flapjack_query_phase_seconds_count{{phase="collect",execution_path="relevance"}} {totals["count"]}\n'
                      f'flapjack_search_pre_executor_seconds_sum{{phase="dictionary"}} {totals["planning"]}\n'
                      f'flapjack_search_pre_executor_seconds_count{{phase="dictionary"}} {totals["count"]}\n'
                      f'flapjack_search_stop{{reason="budget"}} {totals["count"]}\n'
                      f'flapjack_tagged_word_todays_path_searches{{reason="facets"}} {totals["facets"]}\n')
                return 200,text.encode(),{}
            groups={k:queries()[k]for k in ('word','empty-facet')}
            args=['gate',str(binary),'--nightly','--output',str(root/'out')]
            with patch.object(sys,'argv',args),patch.object(runner,'Engine',return_value=engine)as launch, \
                 patch.object(runner.subprocess,'check_output',return_value=json.dumps(dict(profile='release',revision='a'*40))), \
                 patch.object(runner,'seed',return_value={}),patch.object(runner,'queries',return_value=groups), \
                 patch.object(runner,'api',side_effect=query),patch.object(runner,'request',side_effect=scrape,create=True), \
                 patch.object(runner.time,'perf_counter_ns',side_effect=itertools.count(0,1_000_000)):
                runner.main()
            result=json.loads((root/'out/result.json').read_text())
            for kind in groups:
                for size in ('SMALL','LARGE','NIGHTLY'):
                    row=result['phase_metrics'][kind][size]
                    self.assertEqual(row['requests'],30)
                    collect=next(v for v in row['phases']if v['metric']=='flapjack_query_phase_seconds')
                    plan=next(v for v in row['phases']if v['metric']=='flapjack_search_pre_executor_seconds')
                    self.assertEqual(collect['observations'],30)
                    self.assertAlmostEqual(collect['mean_ms_per_request'],rates[size.lower()]*1000)
                    self.assertAlmostEqual(plan['mean_ms_per_request'],rates[size.lower()]*250)
                    self.assertEqual(next(v['count']for v in row['counters']if v['metric']=='flapjack_search_stop'),30)
                    facet=next(v['count']for v in row['counters']if v['metric']=='flapjack_tagged_word_todays_path_searches')
                    self.assertEqual(facet,30 if kind=='empty-facet'else 0)
                    self.assertEqual(len(result['samples'][kind][size]),30)
                    self.assertEqual(result['table'][kind][size]['wall_median_ms'],1)
            expected=[]
            for requests in groups.values():
                for n,body in enumerate(requests):
                    order=['small','large','nightly'];order=order[::-1]if n%2 else order
                    expected.extend((size,body)for size in order)
            self.assertEqual(issued,expected,'metrics must not add queries or reorder distinct requests')
            self.assertEqual(len(scrapes),2*len(issued))
            self.assertEqual(launch.call_args.args[2]['FLAPJACK_QUERY_VARIANT_METRICS'],'1')

    def test_phase_parser_and_deltas_reject_corrupt_observations(self):
        from phase_metrics import parse_snapshot,delta,PhaseRows
        name='flapjack_search_pre_executor_seconds'
        before=parse_snapshot(f'{name}_sum{{phase="dictionary"}} 1\n{name}_count{{phase="dictionary"}} 2\n')
        after=parse_snapshot(f'{name}_count{{phase="dictionary"}} 4\n{name}_sum{{phase="dictionary"}} 1.006\n')
        rows={};PhaseRows(rows).add('word','LARGE',before,after,2)
        row=rows['word']['LARGE']['phases'][0]
        self.assertAlmostEqual(row['mean_ms_per_request'],3)
        self.assertEqual(row['observations'],2)
        for text in [f'{name}_sum NaN',f'{name}_sum -1',f'{name}_sum 1\n{name}_sum 2',f'{name}_count{{phase="bad",phase="bad"}} 2',f'{name}_count{{phase="a"other="b"}} 1',f'{name}_count 1.5']:
            with self.subTest(text=text),self.assertRaises(ValueError):parse_snapshot(text)
        with self.assertRaisesRegex(ValueError,'reset'):delta(after,before)
        with self.assertRaisesRegex(ValueError,'disappeared'):delta(before,{})
        with self.assertRaisesRegex(ValueError,'observation count'):PhaseRows({}).add('word','LARGE',{},parse_snapshot(f'{name}_sum 1'),1)
        with self.assertRaisesRegex(ValueError,'seconds sum'):PhaseRows({}).add('word','LARGE',{},parse_snapshot(f'{name}_count 1'),1)
        with self.assertRaisesRegex(ValueError,'observation'):PhaseRows({}).add('word','LARGE',{},parse_snapshot(f'{name}_sum 1\n{name}_count 0'),1)
        zero=parse_snapshot(f'{name}_sum{{phase="budget_wait"}} 0\n{name}_count{{phase="budget_wait"}} 0')
        rows={};PhaseRows(rows).add('word','LARGE',zero,zero,30)
        self.assertIsNone(rows['word']['LARGE']['phases'][0]['mean_ms_per_request'])
        self.assertFalse(rows['word']['LARGE']['phases'][0]['observed'])
        escaped=parse_snapshot('flapjack_search_stop{reason="a\\\"b"} 1')
        self.assertEqual(next(iter(escaped))[1],(('reason','a"b'),))

    def test_concurrent_wave_uses_one_nonoverlapping_delta(self):
        engine=Mock(base='http://fixture');rows={};calls=[]
        phase='flapjack_query_phase_seconds'
        def snapshot(base):
            n=len(calls)
            return {(phase+'_sum',()):n*.002,(phase+'_count',()):n}
        def query(base,path,method,body):
            calls.append(body);return dict(nbHits=1,processingTimeMS=1)
        with patch.object(runner,'api',side_effect=query),patch.object(runner,'capture_metrics',side_effect=snapshot)as metrics:
            raw=runner.measure(engine,{'LARGE':1},{'word':queries()['word']},concurrency=3,phase_rows=rows)
        self.assertEqual(metrics.call_count,2)
        self.assertEqual(len(raw['word']['LARGE']),30)
        self.assertEqual(rows['word']['LARGE']['requests'],30)
        self.assertAlmostEqual(rows['word']['LARGE']['phases'][0]['mean_ms_per_request'],2)

    def test_last_metrics_failure_cannot_report_green_with_complete_timings(self):
        with tempfile.TemporaryDirectory() as folder:
            root=Path(folder);binary=root/'engine';binary.write_bytes(b'fixture')
            log=root/'engine.log';log.write_text('')
            engine=Mock(base='http://fixture');engine.log.name=str(log)
            known=root/'known.json';known.write_text(json.dumps({'search':{}}))
            calls=0
            def capture(base):
                nonlocal calls
                calls+=1
                if calls==120:raise TimeoutError('post-query metrics timeout')
                return {}
            args=['gate',str(binary),'--known-red',str(known),'--output',str(root/'out')]
            with patch.object(sys,'argv',args),patch.object(runner,'Engine',return_value=engine), \
                 patch.object(runner.subprocess,'check_output',return_value=json.dumps(dict(profile='release',revision='a'*40))), \
                 patch.object(runner,'seed',return_value={}),patch.object(runner,'queries',return_value={'word':queries()['word']}), \
                 patch.object(runner,'api',return_value=dict(nbHits=1,processingTimeMS=1)), \
                 patch.object(runner,'capture_metrics',side_effect=capture), \
                 patch.object(runner.time,'perf_counter_ns',side_effect=itertools.count(0,1_000_000)):
                status=runner.main()
            result=json.loads((root/'out/result.json').read_text())
            self.assertTrue(status)
            self.assertTrue(result['nightly_verdict']['failures'])
            self.assertIn('post-query metrics timeout',result['measurement_error']['error'])
            self.assertEqual(result['measurement_error']['observation_stage'],'metrics_after')
            self.assertEqual([len(rows)for rows in result['samples']['word'].values()],[30,30])
            self.assertEqual(sum(row['requests']for row in result['phase_metrics']['word'].values()),59)
            self.assertTrue(all(not reasons for reasons in result['row_failures'].values()),'latency bars remain unchanged; the observation failed')

    def test_wave_metrics_failures_retain_observation_scope_and_completed_samples(self):
        engine=Mock(base='http://fixture');groups={'word':queries()['word']}
        for before in (True,False):
            with self.subTest(before=before):
                effect=ValueError('metrics unavailable')if before else [{},ValueError('metrics unavailable')]
                with patch.object(runner,'api',return_value=dict(nbHits=1,processingTimeMS=1))as api, \
                     patch.object(runner,'capture_metrics',side_effect=effect):
                    with self.assertRaises(runner.MeasurementFailure)as error:
                        runner.measure(engine,{'LARGE':1},groups,concurrency=3,phase_rows={})
                self.assertEqual(api.call_count,0 if before else 30)
                self.assertEqual(error.exception.detail['observation_stage'],'metrics_before_wave'if before else'metrics_after_wave')
                self.assertEqual(len(error.exception.raw['word']['LARGE']),0 if before else 30)

    def test_metrics_http_failure_is_not_retried(self):
        with patch.object(runner,'request',return_value=(503,b'busy',{}))as request:
            with self.assertRaisesRegex(ValueError,'metrics HTTP 503'):
                runner.capture_metrics('http://fixture')
        self.assertEqual(request.call_count,1)

class TimeoutTests(unittest.TestCase):
    def setUp(self):
        metrics=patch.object(runner,'capture_metrics',return_value={})
        metrics.start();self.addCleanup(metrics.stop)

    def test_runner_publishes_failed_verdict_and_scorecard_without_inventing_latency(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            binary = root / 'engine'
            binary.write_bytes(b'fixture binary')
            log = root / 'engine.log'
            log.write_text('query was still running')
            engine = Mock()
            engine.log.name = str(log)
            info = dict(profile='release', revision='a' * 40, version='1.0.31', workspaceDigest='fixture')
            known = root / 'known.json'
            known.write_text(json.dumps({'search': {'word@3GB': {
                'owner': 'ranker', 'reference': 'ranking.md', 'failure_kinds': ['tail']}}}))
            calls = 0

            def query(base, path, method, body):
                nonlocal calls
                if path.endswith('nightly/query'):
                    calls += 1
                    if calls == 30:
                        raise TimeoutError('query observation timed out')
                return dict(nbHits=1, processingTimeMS=0)

            args = ['gate', str(binary), '--nightly', '--known-red', str(known), '--output', str(root / 'out')]
            with patch.object(sys, 'argv', args), patch.object(runner.subprocess, 'check_output', return_value=json.dumps(info)), \
                    patch.object(runner, 'Engine', return_value=engine), patch.object(runner, 'seed', return_value={}), \
                    patch.object(runner, 'queries', return_value={'word': [{'query': 'amber'}] * 30}), patch.object(runner, 'api', side_effect=query):
                status = runner.main()
            result_path = root / 'out/result.json'
            self.assertTrue(result_path.exists(), 'a query timeout must publish result.json')
            result = json.loads(result_path.read_text())
            self.assertTrue(status)
            self.assertEqual(result['measurement_error']['size'], 'NIGHTLY')
            self.assertEqual(result['measurement_error']['sample'], 29)
            self.assertEqual(len(result['samples']['word']['NIGHTLY']), 29)
            self.assertTrue(result['row_failures']['word@64MB'][0].startswith('unmeasured'))
            self.assertEqual(len(result['samples']['word']['LARGE']), 29)
            self.assertTrue(result['row_failures']['word@3GB'][0].startswith('unmeasured'))
            self.assertFalse(result['table']['word']['NIGHTLY']['measured'])
            self.assertIsNone(result['table']['word']['NIGHTLY']['wall_p95_ms'])
            self.assertTrue(result['nightly_verdict']['unexpected_red'])
            self.assertEqual(result['nightly_verdict']['unexpected_green'], [])
            engine.close.assert_called_once()
            write = root / 'write.json'
            write.write_text(json.dumps({'engine': info, 'complete': True, 'rows': [
                {'availability': {'write': {'longest_success_gap_ms': 1000}}}], 'row_failures': {'copy': []}}))
            score = collect(result_path, write, info['revision'])
            self.assertTrue(score['complete'], score['errors'])
            self.assertEqual(score['search'], {'red': 2, 'total': 2, 'unmeasured': 2})
            self.assertIsNone(score['slowest_3gb_search_p95_ms'])
            result['table']['done'] = {size: {'wall_p95_ms': 200} for size in ('SMALL', 'LARGE', 'NIGHTLY')}
            result['row_failures'].update({'done@64MB': [], 'done@3GB': ['tail']})
            result_path.write_text(json.dumps(result))
            mixed = collect(result_path, write, info['revision'])
            self.assertTrue(mixed['complete'])
            self.assertIsNone(mixed['slowest_3gb_search_p95_ms'], 'a partial maximum is not the slowest of all shapes')
            result['row_failures']['word@3GB'] = []
            result_path.write_text(json.dumps(result))
            invalid = collect(result_path, write, info['revision'])
            self.assertFalse(invalid['complete'], 'an unmeasured row cannot claim green')

    def test_finished_cells_keep_their_measured_values_when_a_later_cell_fails(self):
        raw = {'word': {size: [{'wall_ms': value, 'processing_ms': 0}] * 30
                       for size, value in [('SMALL', 1), ('LARGE', 2), ('NIGHTLY', 200)]},
               'typo': {'SMALL': [], 'LARGE': [], 'NIGHTLY': []}}
        table = runner.measurement_table(raw)
        self.assertEqual(table['word']['NIGHTLY']['wall_p95_ms'], 200)
        self.assertEqual(runner.row_failures(table)['word@3GB'], ['growth', 'tail'])
        self.assertTrue(runner.row_failures(table)['typo@3GB'][0].startswith('unmeasured:'))
        raw['typo']['LARGE'] = raw['word']['NIGHTLY']
        partial = runner.row_failures(runner.measurement_table(raw))['typo@64MB']
        self.assertEqual(partial, ['unmeasured: comparison requires thirty samples per size', 'tail'])

    def test_known_red_cannot_admit_missing_measurement_or_claim_it_is_fixed(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'known.json'
            path.write_text(json.dumps({'search': {'word@3GB': {
                'owner': 'ranker', 'reference': 'ranking.md', 'failure_kinds': ['tail', 'unmeasured']}}}))
            result = evaluate('search', {'word@3GB': ['unmeasured: 29/30 samples']}, path)
            self.assertTrue(result['failures'])
            self.assertEqual(result['unexpected_green'], [])
            self.assertFalse(result['expected_red'])


class TerminalFailureTests(unittest.TestCase):
    def setUp(self):
        metrics=patch.object(runner,'capture_metrics',return_value={})
        metrics.start();self.addCleanup(metrics.stop)

    def run_failure(self, response=None, error=None, known=False, bad_clock=False):
        with tempfile.TemporaryDirectory() as folder:
            root=Path(folder);binary=root/'engine';binary.write_bytes(b'fixture')
            log=root/'engine.log';log.write_text('failure trace')
            engine=Mock();engine.log.name=str(log)
            info=dict(profile='release',revision='a'*40,version='1.0.31',workspaceDigest='fixture')
            args=['gate',str(binary),'--nightly','--output',str(root/'out')]
            if known:
                path=root/'known.json';path.write_text(json.dumps({'search':{}}));args+=['--known-red',str(path)]
            with patch.object(sys,'argv',args), patch.object(runner.subprocess,'check_output',return_value=json.dumps(info)), \
                 patch.object(runner,'Engine',return_value=engine), patch.object(runner,'seed',return_value={}), \
                 patch.object(runner,'queries',return_value={'word':[{'query':'amber'}]*30}), \
                 patch.object(runner,'api',side_effect=error,return_value=response), \
                 patch.object(runner.time,'perf_counter_ns',side_effect=[1,1,1] if bad_clock else itertools.count(1,1000000)):
                status=runner.main()
            self.assertTrue(status)
            result=json.loads((root/'out/result.json').read_text())
            self.assertTrue(result['row_failures']['word@64MB'][0].startswith('unmeasured:'))
            self.assertTrue(result['row_failures']['word@3GB'][0].startswith('unmeasured:'))
            self.assertIsNone(result['table']['word']['SMALL']['wall_p95_ms'])
            engine.close.assert_called_once()
            return result

    def test_zero_hits_missing_fields_and_invalid_timings_publish_terminal_results(self):
        cases=[{'nbHits':0,'processingTimeMS':0},{'processingTimeMS':0},{'nbHits':1},
               {'nbHits':1,'processingTimeMS':float('nan')},{'nbHits':1,'processingTimeMS':-1},
               {'nbHits':1,'processingTimeMS':'bad'}]
        for response in cases:
            with self.subTest(response=response):self.run_failure(response=response,known=True)

    def test_nonpositive_wall_time_is_terminal_without_known_red(self):
        result=self.run_failure(response={'nbHits':1,'processingTimeMS':0},bad_clock=True)
        self.assertNotIn('nightly_verdict',result)

    def test_http_error_retains_status_and_only_first_200_body_bytes(self):
        result=self.run_failure(error=AssertionError(('/1/indexes/search_speed_small/query',503,b'busy '+b'x'*300)),known=True)
        detail=result['measurement_error']
        self.assertEqual(detail['http_status'],503)
        self.assertEqual(detail['body_prefix'],'busy '+'x'*195)
        self.assertIn('503',detail['error'])

    def score(self, changes=None):
        engine=dict(profile='release',revision='a'*40,version='1.0.31',workspaceDigest='fixture')
        cell=dict(measured=False,samples=0,wall_p95_ms=None)
        data={'engine':engine,'measurement_error':{'error_type':'TimeoutError'},
              'table':{'word':{'SMALL':{'wall_p95_ms':1},'LARGE':cell,'NIGHTLY':{'wall_p95_ms':2}}},
              'row_failures':{'word@64MB':['unmeasured: incomplete'],'word@3GB':['unmeasured: incomplete']}}
        if changes:changes(data)
        with tempfile.TemporaryDirectory() as folder:
            root=Path(folder);(root/'search').write_text(json.dumps(data));(root/'write').write_text(json.dumps({'engine':engine,'complete':True,'rows':[{'availability':{'write':{'longest_success_gap_ms':1}}}],'row_failures':{'write':[]}}))
            return collect(root/'search',root/'write',engine['revision'])

    def test_unmeasured_large_requires_the_three_gb_comparison_to_be_red(self):
        self.assertTrue(self.score()['complete'])
        self.assertFalse(self.score(lambda d:d['row_failures'].__setitem__('word@3GB',[]))['complete'])

    def test_terminal_cell_structure_is_validated(self):
        self.assertFalse(self.score(lambda d:d['table']['word']['LARGE'].__setitem__('samples',30))['complete'])
        self.assertFalse(self.score(lambda d:d['table']['word']['LARGE'].__setitem__('wall_p95_ms',0))['complete'])

    def test_terminal_cell_requires_measurement_error(self):
        self.assertFalse(self.score(lambda d:d.pop('measurement_error'))['complete'])

    def test_known_tail_stays_expected_beside_an_unmeasured_failure(self):
        with tempfile.TemporaryDirectory() as folder:
            path=Path(folder)/'known.json';path.write_text(json.dumps({'search':{'word@3GB':{'owner':'ranker','reference':'ranking.md','failure_kinds':['tail']}}}))
            value=evaluate('search',{'word@3GB':['unmeasured: incomplete','tail']},path)
            self.assertEqual(value['expected_red'],['word@3GB: tail'])
            self.assertEqual(value['unexpected_green'],[])
            self.assertEqual(value['unexpected_red'],['word@3GB: unmeasured: incomplete'])


class FallbackReasonCapture(unittest.TestCase):
    def test_fallback_reasons_are_retained_in_the_nightly_row(self):
        from phase_metrics import parse_snapshot, PhaseRows
        name = 'flapjack_search_collector_fallback_total{reason="static_order_unready"}'
        rows = {}
        PhaseRows(rows).add('word', 'NIGHTLY', parse_snapshot(name+' 0'), parse_snapshot(name+' 1'), 1)
        self.assertEqual(rows['word']['NIGHTLY']['counters'], [dict(metric='flapjack_search_collector_fallback_total', labels={'reason':'static_order_unready'}, count=1)])

class HarnessEntryPointTests(unittest.TestCase):
    def test_search_and_write_entrypoints_work_without_a_search_directory_pythonpath(self):
        import os
        import subprocess
        tests = Path(__file__).resolve().parents[1]
        env = {key: value for key, value in os.environ.items() if key != 'PYTHONPATH'}
        env['PYTHONDONTWRITEBYTECODE'] = '1'
        with tempfile.TemporaryDirectory() as folder:
            for entry in ('search_speed', 'write_speed'):
                with self.subTest(entry=entry):
                    run = subprocess.run([sys.executable, str(tests / entry / 'run.py'), '--help'],
                                         cwd=folder, env=env, capture_output=True, text=True, timeout=30)
                    self.assertEqual(run.returncode, 0, run.stderr)
                    self.assertIn('--expected-revision', run.stdout)
            code = ('import sys; sys.path.insert(0, sys.argv[1]); '
                    'from write_speed.run import product; '
                    'from search_speed.run import product as search_product; '
                    'assert product(17) == search_product(17); '
                    'assert product(17)["objectID"] == "17"')
            run = subprocess.run([sys.executable, '-c', code, str(tests)], cwd=folder,
                                 env=env, capture_output=True, text=True, timeout=30)
            self.assertEqual(run.returncode, 0, run.stderr)


class HAPhaseTimingTests(unittest.TestCase):
    def test_nested_phases_persist_start_end_and_failure_without_claiming_success(self):
        from large_ha_nightly.phase_timing import PhaseTimings
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'phase-timings.jsonl'
            timings = PhaseTimings(path)
            with timings.phase('capture phase', workers=8):
                with timings.phase('snapshot', role='follower'):
                    events = [json.loads(line) for line in path.read_text().splitlines()]
                    self.assertEqual([e['event'] for e in events], ['start', 'start'])
                    self.assertEqual(events[1]['parent_id'], events[0]['id'])
                with self.assertRaisesRegex(RuntimeError, 'fixture error'):
                    with timings.phase('takeover catchup'):
                        raise RuntimeError('fixture error')
            events = [json.loads(line) for line in path.read_text().splitlines()]
            self.assertEqual([e['event'] for e in events], ['start', 'start', 'end', 'start', 'end', 'end'])
            self.assertEqual(events[4]['status'], 'error')
            self.assertEqual(events[4]['error_type'], 'RuntimeError')
            self.assertEqual(events[2]['status'], 'ok')
            self.assertTrue(all('utc' in e for e in events))
            self.assertTrue(all(e['elapsed_seconds'] >= 0 for e in events if e['event'] == 'end'))

    def test_interrupted_process_leaves_the_actual_pending_phase_on_disk(self):
        import os
        import select
        import subprocess
        tests = Path(__file__).resolve().parents[1]
        code = ('import sys; sys.path.insert(0, sys.argv[1]); '
                'from pathlib import Path; from large_ha_nightly.phase_timing import PhaseTimings; '
                'timings=PhaseTimings(Path(sys.argv[2])); '
                'phase=timings.phase("untimed takeover catchup"); phase.__enter__(); '
                'print("phase started", flush=True); sys.stdin.read()')
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'phase-timings.jsonl'
            env = {**os.environ, 'PYTHONDONTWRITEBYTECODE': '1'}
            process = subprocess.Popen([sys.executable, '-c', code, str(tests), str(path)],
                                       stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                       text=True, env=env)
            try:
                ready, _, _ = select.select([process.stdout], [], [], 30)
                self.assertTrue(ready, 'phase child did not report its start')
                self.assertEqual(process.stdout.readline().strip(), 'phase started')
                process.terminate()
                process.communicate(timeout=30)
                events = [json.loads(line) for line in path.read_text().splitlines()]
                self.assertEqual(len(events), 1)
                self.assertEqual((events[0]['event'], events[0]['phase']), ('start', 'untimed takeover catchup'))
            finally:
                if process.poll() is None:
                    process.kill()
                    process.communicate(timeout=30)
                for stream in (process.stdin, process.stdout, process.stderr):
                    stream.close()

    def test_context_shutdown_records_the_pending_callback_and_preserves_suppression(self):
        from large_ha_nightly.phase_timing import PhaseTimings
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'phase-timings.jsonl'
            timings = PhaseTimings(path)
            def cleanup(error_type, error, traceback):
                events = [json.loads(line) for line in path.read_text().splitlines()]
                self.assertEqual(events[-1]['event'], 'start')
                self.assertEqual(events[-1]['phase'], 'fixture contexts shutdown')
                self.assertIs(error_type, RuntimeError)
                return True
            with timings.exit_stack() as stack:
                stack.push(cleanup)
                raise RuntimeError('suppressed by original context')
            self.assertEqual(json.loads(path.read_text().splitlines()[-1])['status'], 'ok')

    def test_concurrent_snapshot_phases_have_complete_unmixed_records(self):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Barrier
        from large_ha_nightly.phase_timing import PhaseTimings
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'phase-timings.jsonl'
            timings = PhaseTimings(path)
            barrier = Barrier(2)
            def capture(role):
                with timings.phase('snapshot', role=role):
                    barrier.wait(timeout=30)
            with ThreadPoolExecutor(max_workers=2) as pool:
                list(pool.map(capture, ('writer', 'follower')))
            events = [json.loads(line) for line in path.read_text().splitlines()]
            self.assertEqual(len(events), 4)
            for role in ('writer', 'follower'):
                pair = [event for event in events if event['role'] == role]
                self.assertEqual([event['event'] for event in pair], ['start', 'end'])
                self.assertEqual(pair[0]['id'], pair[1]['id'])
            self.assertEqual(len({event['id'] for event in events}), 2)

    def test_journal_sync_cost_is_outside_snapshot_and_promote_measurements(self):
        import ast
        from types import SimpleNamespace
        from large_ha_nightly.phase_timing import PhaseTimings
        source = Path(__file__).resolve().parents[1] / 'large_ha_nightly' / 'snapshot_gate.py'
        functions = [node for node in ast.parse(source.read_text()).body
                     if isinstance(node, ast.FunctionDef) and node.name in ('snapshot', 'promote')]
        with tempfile.TemporaryDirectory() as folder:
            timings = PhaseTimings(Path(folder) / 'phase-timings.jsonl')
            clock = [0.0]
            emit = timings.emit
            def slow_sync(event):
                emit(event)
                clock[0] += 60  # Logical delay, not a wall-clock sleep.
            timings.emit = slow_sync
            def request(url, method, body, **options):
                clock[0] += .25
                reply = dict(role='writer') if url.endswith('/promote') else dict(status='uploaded')
                return 200, json.dumps(reply).encode(), {}
            namespace = dict(timings=timings, time=SimpleNamespace(monotonic=lambda: clock[0]),
                             request=request, json=json)
            exec(compile(ast.Module(body=functions, type_ignores=[]), str(source), 'exec'), namespace)
            engine = Mock(base='http://fixture', folder=Path('writer'))
            self.assertEqual(namespace['snapshot'](engine)['elapsedMs'], 250)
            self.assertEqual(namespace['promote'](engine, 7), 250)
            self.assertEqual(clock[0], 240.5, 'both start/end syncs must really run around each call')

    def test_real_snapshot_function_records_the_inflight_request_and_original_reply(self):
        import ast
        from large_ha_nightly.phase_timing import PhaseTimings
        import time
        source = Path(__file__).resolve().parents[1] / 'large_ha_nightly' / 'snapshot_gate.py'
        tree = ast.parse(source.read_text())
        function = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'snapshot')
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'phase-timings.jsonl'
            timings = PhaseTimings(path)
            def request(url, method, body, timeout):
                events = [json.loads(line) for line in path.read_text().splitlines()]
                self.assertEqual(events[-1]['phase'], 'snapshot')
                self.assertEqual(events[-1]['event'], 'start')
                self.assertEqual(timeout, 1800)
                return 200, b'{"status":"uploaded","source_seq":12}', {}
            namespace = dict(timings=timings, time=time, request=request, json=json)
            exec(compile(ast.Module(body=[function], type_ignores=[]), str(source), 'exec'), namespace)
            reply = namespace['snapshot'](Mock(base='http://fixture', folder=Path('writer')))
            self.assertEqual(reply['body'], dict(status='uploaded', source_seq=12))
            self.assertEqual(reply['status'], 200)
            self.assertEqual([json.loads(line)['event'] for line in path.read_text().splitlines()], ['start', 'end'])


if __name__ == '__main__': unittest.main()
