"""A held publication must report uncertainty before cleanup resumes."""
import concurrent.futures
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch
import sys
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'ha_slice1'))
from replace_vector_cases import ReplaceVectorCases

class HeldVectorWaiterTests(unittest.TestCase):
    def exercise(self, commit_status=503, read_status=503, commit_headers=None):
        class Fixture(ReplaceVectorCases, unittest.TestCase):
            def runTest(self): pass
        with tempfile.TemporaryDirectory(prefix='held-vector-waiter-') as folder:
            fixture=Fixture();fixture.root=Path(folder)
            writer=SimpleNamespace(base='http://owned-fixture')
            provider=SimpleNamespace(allow_documents=True)
            fixture.vector_setup=Mock(return_value=(writer,provider,[]))
            fixture.replace_commit_call=Mock()
            fixture.status=Mock(return_value={'state':'needs_rebuild'})
            fixture.cache_checkpoint=Mock()
            fixture.cache_failure_fresh_restore=Mock()
            late=fixture.root/'cache-held-uncertain'
            commit=Mock()
            def response(**_):
                self.assertTrue(late.with_suffix('.armed').exists(),'the fixture must park uncertainty cleanup')
                self.assertFalse(late.with_suffix('.release').exists(),'commit refusal must precede cleanup release')
                headers = {'x-flapjack-write-ambiguous':'true'} if commit_headers is None else commit_headers
                return commit_status,b'{"message":"held","status":503}',headers
            commit.result.side_effect=response
            executor=Mock();executor.submit.return_value=commit
            with patch.object(concurrent.futures,'ThreadPoolExecutor') as pool, patch('replace_vector_cases.request',return_value=(read_status,b'{"message":"held"}',{'retry-after':'1'})):
                pool.return_value.__enter__.return_value=executor
                fixture.test_ha_held_vector_reads_are_retryable()
            self.assertTrue(late.with_suffix('.release').exists())
            commit.result.assert_called_once_with(timeout=20)
            fixture.cache_checkpoint.assert_called_once_with(late.with_suffix('.reached'),'uncertainty cleanup did not park')
            fixture.cache_failure_fresh_restore.assert_called_once_with(writer)

    def test_held_commit_waiter_observes_ambiguous_refusal_before_cleanup(self):
        self.exercise()

    def test_a_successful_held_commit_cannot_pass(self):
        with self.assertRaisesRegex(AssertionError,'200 != 503'):
            self.exercise(commit_status=200)

    def test_a_successful_held_vector_read_cannot_pass(self):
        with self.assertRaisesRegex(AssertionError,'200 != 503'):
            self.exercise(read_status=200)

    def test_a_held_commit_without_ambiguity_marker_cannot_pass(self):
        with self.assertRaisesRegex(AssertionError, "None != 'true'"):
            self.exercise(commit_headers={})

    def test_a_held_commit_with_retry_hint_cannot_pass(self):
        with self.assertRaisesRegex(AssertionError, "retry-after.*unexpectedly found"):
            self.exercise(commit_headers={'x-flapjack-write-ambiguous':'true','retry-after':'1'})

if __name__=='__main__':unittest.main(verbosity=2)
