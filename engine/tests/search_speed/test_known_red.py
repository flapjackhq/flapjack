import json
from pathlib import Path
import sys,tempfile,unittest
sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
from nightly_verdict import evaluate

class KnownRedTests(unittest.TestCase):
 def evaluate(self,rows,known):
  with tempfile.TemporaryDirectory() as d:
   path=Path(d)/'known.json';path.write_text(json.dumps({'search':known}))
   return evaluate('search',rows,path)
 def test_expected_reds_pass_but_a_new_red_and_a_fixed_row_fail(self):
  known={'word':{'owner':'postings ranker','reference':'ranking-design.md','failure_kinds':['growth']}}
  self.assertFalse(self.evaluate({'word':['growth'],'typo':[]},known)['failures'])
  self.assertTrue(self.evaluate({'word':['growth'],'typo':['tail']},known)['failures'])
  fixed=self.evaluate({'word':[],'typo':[]},known)
  self.assertEqual(fixed['unexpected_green'],['word: growth']);self.assertTrue(fixed['failures'])
  self.assertFalse(self.evaluate({'word':[],'typo':[]},{})['failures'])
  self.assertTrue(self.evaluate({'word':['growth','tail'],'typo':[]},known)['failures'],'a new failure kind in a known row is a regression')
  copy={'copy-settings':{'owner':'copy fix','reference':'copy.md','failure_kinds':['published probe missing']}}
  mixed=self.evaluate({'copy-settings':['published probe missing','copy source']},copy)
  self.assertEqual(mixed['unexpected_red'],['copy-settings: copy source'])
 def test_a_missing_measurement_or_owner_is_not_an_expected_failure(self):
  with self.assertRaisesRegex(ValueError,'unmeasured'):self.evaluate({}, {'word':{'owner':'ranker','reference':'design.md','failure_kinds':['growth']}})
  with self.assertRaisesRegex(ValueError,'owner'):self.evaluate({'word':['tail']},{'word':{'reference':'design.md','failure_kinds':['growth']}})
 def test_real_saved_timing_shape_drives_the_cli_exit_and_retains_raw_reds(self):
  from unittest.mock import patch,Mock
  import importlib.util
  spec=importlib.util.spec_from_file_location('search_runner',Path(__file__).with_name('run.py'))
  runner=importlib.util.module_from_spec(spec);spec.loader.exec_module(runner)
  with tempfile.TemporaryDirectory() as d:
   d=Path(d);binary=d/'binary';binary.write_bytes(b'owned fixture');log=d/'log';log.write_text('')
   known=d/'known.json';known.write_text(json.dumps({'search':{'word@64MB':{'owner':'ranker','reference':'design.md','failure_kinds':['growth']}}}))
   for large,expected in [(4,False),(2,True)]:
    raw={'word':{size:[{'wall_ms':value,'processing_ms':0} for _ in range(30)] for size,value in [('SMALL',1),('LARGE',large)]}}
    engine=Mock();engine.log.name=str(log)
    args=['gate',str(binary),'--known-red',str(known),'--output',str(d/'out')]
    with patch.object(sys,'argv',args),patch.object(runner.subprocess,'check_output',return_value=b'{"profile":"release"}'),patch.object(runner,'Engine',return_value=engine),patch.object(runner,'seed',return_value={}),patch.object(runner,'measure',return_value=raw):
     self.assertEqual(runner.main(),expected)
    result=json.loads((d/'out/result.json').read_text())
    self.assertEqual(bool(result['failures']),not expected)
    self.assertEqual(bool(result['nightly_verdict']['failures']),expected)
if __name__=='__main__':unittest.main()
