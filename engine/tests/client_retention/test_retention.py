import unittest
from run import classify
class Retention(unittest.TestCase):
 def measured(self,n,status):return {'records':n,'batches':n,'verified':n,'status':status,'wait_batch':1 if status==404 else None}
 def test_only_the_measured_first_task_404_is_the_known_kind(self):
  self.assertEqual(classify([self.measured(1000,200),self.measured(1001,404)]),{'import-1000':[],'import-1001':['first task 404']})
 def test_a_fixed_row_remains_green_for_the_shrinking_list(self):
  self.assertEqual(classify([self.measured(1000,200),self.measured(1001,200)])['import-1001'],[])
 def test_new_status_or_missing_batches_cannot_match_retention(self):
  row=self.measured(1001,404);row['batches']=999
  with self.assertRaises(ValueError):classify([self.measured(1000,200),row])
  self.assertEqual(classify([self.measured(1000,200),self.measured(1001,503)])['import-1001'],['client status 503'])
 def test_both_the_control_and_every_acknowledged_record_are_required(self):
  with self.assertRaises(ValueError):classify([self.measured(1001,404)])
  row=self.measured(1001,404);row['verified']=1000
  with self.assertRaises(ValueError):classify([self.measured(1000,200),row])
 def test_known_red_never_accepts_an_added_failure_or_a_fixed_row(self):
  import sys
  from pathlib import Path
  sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
  from nightly_verdict import evaluate
  import json,tempfile
  with tempfile.TemporaryDirectory() as folder:
   known=Path(folder)/'known.json'
   known.write_text(json.dumps({'client_retention':{'import-1001':{'owner':'retention fixture','reference':'fixture','failure_kinds':['first task 404']}}}))
   self.assertTrue(evaluate('client_retention',{'import-1000':[],'import-1001':['first task 404','different failure']},known)['failures'])
   self.assertTrue(evaluate('client_retention',{'import-1000':[],'import-1001':[]},known)['failures'])
if __name__=='__main__':unittest.main()
