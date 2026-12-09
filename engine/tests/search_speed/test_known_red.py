import json
from pathlib import Path
import sys,tempfile,unittest
sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
from nightly_verdict import evaluate

class KnownRedTests(unittest.TestCase):
 def test_no_resolved_small_search_exception_remains(self):
  known=json.loads((Path(__file__).resolve().parents[1]/'nightly_known_red.json').read_text())
  self.assertEqual(known['search'],{},'the measured small prefix growth now passes')
  verdict=evaluate('search',{'prefix-2@64MB':['growth']},Path(__file__).resolve().parents[1]/'nightly_known_red.json')
  self.assertEqual(verdict['failures'],['unlisted red failure: prefix-2@64MB: growth'])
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
 def test_resolved_write_and_retention_rows_are_green_and_regressions_are_red(self):
  # Saved whole-row outcomes from main nightly47987296846, not new gate exceptions.
  known=Path(__file__).resolve().parents[1]/'nightly_known_red.json'
  write_names=['single-SMALL','single-LARGE','idle-first','batch-1000','clear',
               'settings-no-rebuild','settings-searchable','settings-facets-rebuild',
               'copy-settings','deleteBy-1pct','move-small-onto-large',
               'steady-40s-LARGE','steady-10s-LARGE','steady-40s-NIGHTLY','steady-10s-NIGHTLY']
  measured={'write':{name:[]for name in write_names},
            'client_retention':{'import-1000':[],'import-1001':[]}}
  old_failures={'write':{'idle-first':'refused 503','copy-settings':'published probe missing',
                         'settings-facets-rebuild':'headers timeout','steady-40s-LARGE':'refused 503',
                         'steady-40s-NIGHTLY':'refused 503','steady-10s-NIGHTLY':'refused 503'},
                'client_retention':{'import-1001':'first task 404'}}
  for family,rows in measured.items():
   with self.subTest(family=family):
    green=evaluate(family,rows,known)
    self.assertEqual(green['total'],len(rows));self.assertEqual(green['failures'],[])
   for row,failure in old_failures[family].items():
    with self.subTest(family=family,row=row):
     regression=evaluate(family,{**rows,row:[failure]},known)
     self.assertEqual(regression['unexpected_red'],[row+': '+failure])
     self.assertEqual(regression['expected_red'],[])
     self.assertEqual(regression['failures'],['unlisted red failure: '+row+': '+failure])
 def test_small_search_improvements_do_not_hide_the_real_three_gigabyte_failures(self):
  known=Path(__file__).resolve().parents[1]/'nightly_known_red.json'
  shapes=['prefix-1','prefix-2','word','two-words','typo','filtered-facet','empty-facet']
  rows={shape+'@64MB':[]for shape in shapes}
  large={shape+'@3GB':(['tail']if shape=='prefix-2'else['growth']if shape=='typo'else['growth','tail'])for shape in shapes}
  measured=evaluate('search',{**rows,**large},known)
  self.assertEqual(measured['unexpected_green'],[])
  self.assertEqual(measured['expected_red'],[])
  expected=sorted(row+': '+kind for row,kinds in large.items()for kind in kinds)
  self.assertEqual(measured['unexpected_red'],expected)
  self.assertEqual(measured['failures'],['unlisted red failure: '+failure for failure in expected])
  for row in rows:
   regression=evaluate('search',{**rows,row:['tail']},known)
   self.assertEqual(regression['unexpected_red'],[row+': tail'])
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
    with patch.object(sys,'argv',args),patch.object(runner.subprocess,'check_output',return_value=b'{"profile":"release"}'),patch.object(runner,'capture_metrics',return_value={}),patch.object(runner,'Engine',return_value=engine),patch.object(runner,'seed',return_value={}),patch.object(runner,'measure',return_value=raw):
     self.assertEqual(runner.main(),expected)
    result=json.loads((d/'out/result.json').read_text())
    self.assertEqual(bool(result['failures']),not expected)
    self.assertEqual(bool(result['nightly_verdict']['failures']),expected)
if __name__=='__main__':unittest.main()
