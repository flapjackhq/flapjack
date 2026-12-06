#!/usr/bin/env python3
"""Report-only3GB natural product text; public WDC English product corpus v2."""
import argparse,gzip,hashlib,json,math,os,re,statistics,subprocess,sys,tempfile,time,unicodedata,urllib.request
from pathlib import Path
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'ha_slice1'))
from step1_probe import Engine,_TEST_ADMIN_KEY
sys.path.insert(0,str(Path(__file__).parent))
from run import WORDS,queries
SOURCE='https://data.dws.informatik.uni-mannheim.de/largescaleproductcorpus/data/v2_nonnorm/offers_corpus_english_v2_non_norm.json.gz'
SOURCE_ETAG='"5e42bf42-e21ef317"'
SOURCE_LENGTH='3793679127'
FIELDS=['name','description','brand','material','collection','category']
def normalize(r):
 text=lambda k:r[k] if isinstance(r.get(k),str) else ''
 return {'objectID':str(r['id']),'name':text('title'),'description':'\n'.join(x for x in [text('description'),text('specTableContent')] if x),'brand':text('brand'),'material':'','collection':'','category':text('category'),'price':25+int(r['id'])%500}
def tokens(text):
 text=''.join(c for c in unicodedata.normalize('NFKD',text.lower()) if not unicodedata.combining(c))
 return re.findall('[a-z0-9]+',text)
def summarize_rows(rows):
 result={}
 for kind,samples in rows.items():
  good=[r['header_ms'] for r in samples if r.get('status')==200 and not r.get('error') and isinstance(r.get('header_ms'),(int,float)) and math.isfinite(r['header_ms'])]
  complete=len(samples)==30 and len(good)==30;good.sort()
  result[kind]={'complete':complete,'sent':len(samples),'errors':len(samples)-len(good),'p50_ms':statistics.median(good) if complete else None,'p95_ms':good[math.ceil(.95*len(good))-1] if complete else None,'over_default_2s':sum((r['header_ms']>2000 if isinstance(r.get('header_ms'),(int,float)) and math.isfinite(r['header_ms']) else isinstance(r.get('elapsed_ms'),(int,float)) and math.isfinite(r['elapsed_ms']) and r['elapsed_ms']>=2000) for r in samples)}
 return result

def encode_legal_record(record):
 raw=json.dumps(record,ensure_ascii=False,separators=(',',':'))
 return raw if len(raw.encode())<=100000 else None

def prepare(root,target=3_000_000_000):
 from rapidfuzz.distance import Levenshtein
 from rapidfuzz import process
 output=root/'records.jsonl';count=total=oversized=0;words=set();seen=set();digest=hashlib.sha256();began=time.monotonic()
 with urllib.request.urlopen(SOURCE,timeout=120) as response,output.open('w') as out:
  if response.headers.get('ETag')!=SOURCE_ETAG or response.headers.get('Content-Length')!=SOURCE_LENGTH:raise ValueError('WDC versioned source metadata changed')
  with gzip.GzipFile(fileobj=response) as stream:
   for line in stream:
    original=json.loads(line);r=normalize(original)
    if r['objectID'] in seen:continue
    seen.add(r['objectID']);raw=encode_legal_record(r)
    if raw is None:oversized+=1;continue
    out.write(raw+'\n');encoded=raw.encode();digest.update(encoded+b'\n');total+=len(encoded);count+=1
    for field in FIELDS:words.update(tokens(r[field]))
    if count%100000==0:print('NATURAL PREPARED',count,total,flush=True)
    if total>=target:break
 if total<target:raise ValueError(f'Unique WDC products provided only{total}JSON bytes; never pad or duplicate')
 neighbours=[];dictionary=sorted(words)
 for word in WORDS:
  limit=2 if len(word)>=8 else 1 if len(word)>=4 else 0
  count_near=sum(1 for _,distance,_ in process.extract_iter(word,dictionary,scorer=Levenshtein.distance,score_cutoff=limit) if distance>0)
  neighbours.append({'word':word,'distance':limit,'distinct_other_tokens':count_near})
 return output,{'source':SOURCE,'source_etag':SOURCE_ETAG,'source_length':SOURCE_LENGTH,'selected_jsonl_sha256':digest.hexdigest(),'reference':'https://webdatacommons.org/largescaleproductcorpus/v2/','selection':'first unique offers in published English v2 source order; original title, description, specification text, brand and category; no padding or duplication; all source text remains temporary','filter_metadata':'price is a controlled numeric cohort25+offer_id%500, not a claim about retail prices; same synthetic filter shapes, no invented searchable text','record_byte_limit':100000,'oversized_source_records_skipped':oversized,'records':count,'json_bytes':total,'dictionary_terms':len(words),'neighbour_definition':'source-text lowercase ASCII alphanumeric tokens after NFKD/diacritic stripping; exact Levenshtein<=1 at4chars/<=2 at8chars, excludes self; lexical proxy, NOT engine per-attribute/per-segment dictionary walks or edge-ngram expansion','neighbours':neighbours,'prepare_seconds':time.monotonic()-began}

def main():
 p=argparse.ArgumentParser(description=__doc__);p.add_argument('binary',type=Path);p.add_argument('--revision',required=True);p.add_argument('--sdk',type=Path,required=True);p.add_argument('--output',type=Path,required=True);a=p.parse_args();a.output.mkdir(parents=True,exist_ok=True)
 info=json.loads(subprocess.check_output([str(a.binary.resolve()),'build-info','--json']));assert info['profile']=='release' and info['revision']==a.revision
 with tempfile.TemporaryDirectory(prefix='natural-search-') as folder:
  root=Path(folder);source,provenance=prepare(root);(a.output/'corpus.json').write_text(json.dumps(provenance,indent=2)+'\n')
  engine=Engine(a.binary.resolve(),root/'data',{'FLAPJACK_ENV':'development','AWS_EC2_METADATA_DISABLED':'true','AWS_CONFIG_FILE':os.devnull,'AWS_SHARED_CREDENTIALS_FILE':os.devnull,'AWS_ACCESS_KEY_ID':None,'AWS_SECRET_ACCESS_KEY':None,'AWS_SESSION_TOKEN':None})
  try:
   cfg={'base':engine.base,'key':_TEST_ADMIN_KEY,'sdk':str(a.sdk.resolve()),'index':'natural_products','records':str(source),'output':str((a.output/'result.json').resolve()),'queries':queries(),'engine':info,'corpus':provenance};f=root/'config.json';f.write_text(json.dumps(cfg));f.chmod(0o600)
   code=subprocess.call(['node',str(Path(__file__).with_name('natural.mjs')),str(f)])
   output=a.output/'result.json'
   if output.exists():
    result=json.loads(output.read_text());result['table']=summarize_rows(result['rows']);output.write_text(json.dumps(result,indent=2)+'\n')
    print('NATURAL SEARCH REPORT '+json.dumps(result['table']),flush=True)
    if os.environ.get('GITHUB_STEP_SUMMARY'):
     with open(os.environ['GITHUB_STEP_SUMMARY'],'a') as out:out.write('Natural WDC product search (report only):\n\n'+json.dumps(result['table'])+'\n')
   return code
  finally:engine.close();(a.output/'engine.log').write_bytes(Path(engine.log.name).read_bytes()[-1000000:])
if __name__=='__main__':raise SystemExit(main())
