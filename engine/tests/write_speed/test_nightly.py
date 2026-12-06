import importlib.util,json,sys,tempfile,unittest
from pathlib import Path
sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
spec=importlib.util.spec_from_file_location('write_run',Path(__file__).with_name('run.py'));runner=importlib.util.module_from_spec(spec);spec.loader.exec_module(runner)
class NightlyWriteTests(unittest.TestCase):
 def test_verdict_keeps_raw_failure_and_refuses_fixed_or_unmeasured_rows(self):
  with tempfile.TemporaryDirectory() as d:
   d=Path(d);known=d/'known.json';known.write_text(json.dumps({'write':{'idle-first':{'owner':'idle admission','reference':'#324','failure_kinds':['refused 503']}}}))
   for rows,want in [({'idle-first':['refused 503']},False),({'idle-first':[]},True),({'idle-first':['refused 503'],'clear':['new failure']},True)]:
    result={'complete':True,'row_failures':rows,'failures':['raw failure retained']};(d/'result.json').write_text(json.dumps(result))
    self.assertEqual(runner.nightly_verdict(d,known),want)
    self.assertEqual(json.loads((d/'result.json').read_text())['failures'],result['failures'])
   for bad in [{'complete':False},{'complete':True,'fixture_error':{'error':'fixture failed'}}]:
    (d/'result.json').write_text(json.dumps(bad))
    with self.assertRaisesRegex(ValueError,'incomplete or fixture failed'):runner.nightly_verdict(d,known)
 def test_single_small_mode_uses_the_original_cell_and_retains_the_whole_interval(self):
  from unittest.mock import Mock,patch
  with tempfile.TemporaryDirectory() as folder:
   root=Path(folder);binary=root/'engine';binary.write_bytes(b'fixture')
   source=root/'source.log';original=b'first-small-event'+b'x'*3000000+b'last-small-event';source.write_bytes(original)
   engine=Mock();engine.log.name=str(source);engine.base='http://owned-fixture'
   def client(command):
    cfg=json.loads(Path(command[-1]).read_text())
    self.assertEqual(set(cfg['fixtures']),{'SMALL','LARGE','NIGHTLY'})
    self.assertTrue(cfg['only_single_small'])
    self.assertEqual(cfg['fixtures']['SMALL']['records'],8025)
    return 1
   args=['write',str(binary),'--expected-revision','a'*40,'--single-small','--output',str(root/'out'),'--sdk-package',str(root/'package.json')]
   with patch.object(sys,'argv',args),patch.object(runner.subprocess,'check_output',return_value=json.dumps({'profile':'release','revision':'a'*40})),patch.object(runner,'Engine',return_value=engine),patch.object(runner,'make_fixtures',return_value={size:{'path':str(root/(size+'.jsonl')),'records':count,'json_bytes':count} for size,count in [('SMALL',8025),('LARGE',63829),('NIGHTLY',2961224)]}),patch.object(runner.subprocess,'call',side_effect=client):
    self.assertEqual(runner.main(),1,'a red measured cell must stay red')
   self.assertEqual((root/'out/engine.log').read_bytes(),original)
   self.assertEqual((root/'out/engine-head.log').read_bytes(),original[:2000000])
   engine.close.assert_called_once()

 def test_full_run_keeps_both_log_ends_without_copying_the_middle(self):
  with tempfile.TemporaryDirectory() as folder:
   root=Path(folder);source=root/'source';original=b'first-event'+b'x'*4000000+b'last-event';source.write_bytes(original)
   runner.retain_engine_log(source,root,whole=False)
   self.assertEqual((root/'engine-head.log').read_bytes(),original[:2000000])
   self.assertEqual((root/'engine.log').read_bytes(),original[-1000000:])
if __name__=='__main__':unittest.main()
