import unittest
from natural import normalize,tokens,summarize_rows,encode_legal_record
class Natural(unittest.TestCase):
 def test_original_product_text_is_not_padded_or_duplicated(self):
  row=normalize({'id':7,'title':'Café reading lamp','description':'Solid brass','specTableContent':'Adjustable arm','brand':'Maker','category':'Home_and_Garden'})
  self.assertEqual(row['objectID'],'7');self.assertEqual(row['name'],'Café reading lamp');self.assertEqual(row['description'],'Solid brass\nAdjustable arm');self.assertEqual(row['brand'],'Maker');self.assertEqual(row['category'],'Home_and_Garden')
 def test_filter_cohort_is_varied_without_inventing_searchable_words(self):
  a,b=normalize({"id":7}),normalize({"id":8})
  self.assertEqual((a["price"],b["price"]),(32,33));self.assertEqual(a["description"],"")
 def test_absent_nullable_fields_do_not_invent_natural_text(self):
  r=normalize({'id':8,'title':None});self.assertEqual(r['name'],'');self.assertEqual(r['description'],'')
 def test_a_failed_query_cannot_produce_a_complete_timing_row(self):
  result=summarize_rows({'word':[{'header_ms':3,'status':200}for _ in range(29)]+[{'header_ms':None,'status':None,'error':'RetryError'}]})
  self.assertFalse(result['word']['complete']);self.assertIsNone(result['word']['p95_ms']);self.assertEqual(result['word']['errors'],1)
 def test_censored_headers_count_as_crossing_the_default_deadline(self):
  r=summarize_rows({'word':[{'header_ms':None,'elapsed_ms':300000,'status':None,'error':'timeout'}]})['word']
  self.assertFalse(r['complete']);self.assertIsNone(r['p95_ms']);self.assertEqual(r['over_default_2s'],1)
 def test_thirty_complete_header_events_get_a_real_quantile(self):
  r=summarize_rows({'word':[{'header_ms':n,'status':200}for n in range(1,31)]})['word']
  self.assertTrue(r['complete']);self.assertEqual(r['p50_ms'],15.5);self.assertEqual(r['p95_ms'],29)
 def test_oversized_source_record_is_skipped_without_truncation(self):
  self.assertIsNone(encode_legal_record(normalize({"id":7,"title":"a"*100000})))
  raw=encode_legal_record(normalize({"id":8,"title":"a"*99000}))
  self.assertEqual(__import__("json").loads(raw)["name"],"a"*99000)
 def test_source_dictionary_definition_is_explicit(self):
  self.assertEqual(tokens('Café lamps, model-12'),['cafe','lamps','model','12'])
if __name__=='__main__':unittest.main()
