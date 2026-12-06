import json,sys,tempfile,unittest
from pathlib import Path
sys.path.insert(0,str(Path(__file__).parent))
from product_scorecard import collect
class ScorecardTests(unittest.TestCase):
 def test_actual_red_rows_count_even_when_the_known_red_nightly_is_green(self):
  engine={'revision':'a'*40,'version':'1.0.30','profile':'release','workspaceDigest':'same'}
  search={'engine':engine,'table':{'word':{'LARGE':{'wall_p95_ms':120},'NIGHTLY':{'wall_p95_ms':987}}},'row_failures':{'word@64MB':[],'word@3GB':['tail']}}
  write={'engine':engine,'complete':True,'rows':[{'name':'copy-settings','availability':{'write':{'longest_success_gap_ms':14121.3}}}], 'row_failures':{'copy-settings':['missing published probe']}}
  with tempfile.TemporaryDirectory() as d:
   d=Path(d);(d/'search').write_text(json.dumps(search));(d/'write').write_text(json.dumps(write))
   score=collect(d/'search',d/'write','a'*40)
   self.assertTrue(score['complete']);self.assertEqual(score['search'],{'red':1,'total':2});self.assertEqual(score['write'],{'red':1,'total':1})
   self.assertEqual(score['slowest_3gb_search_p95_ms'],987);self.assertAlmostEqual(score['longest_write_delay_s'],14.1213)
   write['rows'].append({'name':'steady-10s','longest_refusal_ms':19000,'longest_late_ms':21000});write['row_failures']['steady-10s']=['late21s'];(d/'write').write_text(json.dumps(write));delayed=collect(d/'search',d/'write','a'*40);self.assertEqual(delayed['longest_write_delay_s'],21)
   write['engine']=dict(engine,revision='b'*40);(d/'write').write_text(json.dumps(write))
   mixed=collect(d/'search',d/'write','a'*40);self.assertFalse(mixed['complete']);self.assertIsNone(mixed['write']['red'])
 def test_no_build_does_not_claim_an_engine_commit(self):
  r=collect(Path('/not/built/search'),Path('/not/built/write'),'')
  self.assertIsNone(r['engine_commit']);self.assertFalse(r['complete'])
 def test_missing_measurements_are_null_not_zero(self):
  r=collect(Path('/not/measured/search'),Path('/not/measured/write'),'a'*40)
  self.assertFalse(r['complete']);self.assertIsNone(r['search']['total']);self.assertIsNone(r['write']['red'])
if __name__=='__main__':unittest.main()
