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

class TimeoutTests(unittest.TestCase):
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

if __name__ == '__main__': unittest.main()
