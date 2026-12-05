"""Offline verdict and fixture contracts; live performance is checked by run.py."""
import json
from pathlib import Path
import sys
import unittest
sys.path.insert(0, str(Path(__file__).parent))
from run import queries, product, summarize, violations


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

if __name__ == '__main__': unittest.main()
