#!/usr/bin/env python3
"""Exercise the actual post-MOVE release gate with delayed/disabled tag routing."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


class TaggedUpgradeWait(unittest.TestCase):
    def run_gate(self, ready_after=3, baseline=0, wrong_hits=False, malformed=False):
        source = (ROOT / 'engine/tests/upgrade_smoke.sh').read_text()
        definitions = source.split('\nmain() {', 1)[0]
        start = source.index('  INDEX_NAME=upgrade_smoke_moved\n', source.index('  local move_task_id'))
        end = source.index('  # The predecessor must start on a FINISHED move record:', start)
        with tempfile.TemporaryDirectory() as directory:
            count = Path(directory) / 'queries'
            count.write_text('0')
            script = definitions + r'''
fail() { printf 'FAIL: %s\n' "$1" >&2; exit 1; }
pass() { printf 'PASS: %s\n' "$1"; }
# Time is virtual; production's 30-second deadline is exercised without sleeping.
sleep() { SECONDS=$((SECONDS + 1)); }
http_json() {
  local calls
  [ "${4:-0}" -gt 0 ] || { echo "HTTP deadline is not positive" >&2; exit 78; }
  calls="$(cat "$QUERY_COUNT")"
  case "$1 $2" in
    'POST http://fixture/1/indexes/upgrade_smoke_moved/query')
      printf '%s' "$((calls + 1))" > "$QUERY_COUNT"
      if [ "$WRONG_HITS" = 1 ]; then
        printf '%s\n' '{"nbHits":1,"hits":[{"objectID":"wrong"}]}'
      else
        printf '%s\n' '{"nbHits":1,"hits":[{"objectID":"moved-doc-1"}]}'
      fi ;;
    'GET http://fixture/metrics')
      if [ "$MALFORMED" = 1 ]; then
        printf '%s\n' 'flapjack_tagged_word_searches invalid'
      elif [ "$READY_AFTER" -ge 0 ] && [ "$calls" -ge "$READY_AFTER" ]; then
        printf 'flapjack_tagged_word_searches %s\n' "$((BASELINE + 1))"
      else
        printf 'flapjack_tagged_word_searches %s\n' "$BASELINE"
        printf '%s\n' 'flapjack_tagged_word_todays_path_searches{reason="CannotPrepare"} 1'
      fi ;;
    *) printf 'Unexpected request: %s %s\n' "$1" "$2" >&2; exit 77 ;;
  esac
}
new_base=http://fixture
NEW_QUERY_TOKEN=velvetorchidplume
SECONDS=0
''' + '\nrun_gate() {\n' + source[start:end] + '\n}\nrun_gate\n'
            result = subprocess.run(['bash', '-c', script], text=True, capture_output=True,
                timeout=5, env={**os.environ, 'QUERY_COUNT': str(count),
                'READY_AFTER': str(ready_after), 'BASELINE': str(baseline),
                'WRONG_HITS': str(int(wrong_hits)), 'MALFORMED': str(int(malformed))})
            return result, int(count.read_text())

    def test_waits_for_this_query_to_route_after_background_build(self):
        result, queries = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(queries, 3)

    def test_already_ready_query_needs_no_second_search(self):
        result, queries = self.run_gate(ready_after=1)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(queries, 1)

    def test_forced_off_still_fails_at_deadline_with_fallback_counters(self):
        result, queries = self.run_gate(ready_after=-1)
        self.assertNotEqual(result.returncode, 0)
        self.assertGreater(queries, 1)
        self.assertLessEqual(queries, 31)
        self.assertIn('30', result.stderr)
        self.assertIn('CannotPrepare', result.stderr)
        self.assertIn('flapjack_tagged_word_searches 0', result.stderr)

    def test_unrelated_prior_routed_query_cannot_make_disabled_route_pass(self):
        result, queries = self.run_gate(ready_after=-1, baseline=7)
        self.assertNotEqual(result.returncode, 0)
        self.assertGreater(queries, 1)
        self.assertIn('CannotPrepare', result.stderr)

    def test_every_read_still_checks_exact_moved_records(self):
        result, queries = self.run_gate(ready_after=1, wrong_hits=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(queries, 1)
        self.assertIn('unexpected object IDs', result.stderr)

    def test_invalid_counter_does_not_get_coerced_to_success(self):
        result, _ = self.run_gate(malformed=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('counter', result.stderr)


if __name__ == '__main__':
    unittest.main()
