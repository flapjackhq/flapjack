"""Bounded-memory large multipart proof; only enabled by an explicit count."""
import base64
import concurrent.futures
import json
import os
from pathlib import Path
import random
import shutil
import sys
import time
from xml.etree import ElementTree as ET
from memory import PeakMemory
from importlib.util import spec_from_file_location, module_from_spec
_spec=spec_from_file_location("slice1_large",Path(__file__).resolve().parents[1]/"ha_slice1"/"large.py")
_slice1=module_from_spec(_spec);_spec.loader.exec_module(_slice1)
restore_metrics=_slice1.restore_metrics
from step1_probe import api, request


def document(number, size):
    doc = {'objectID': f'large-{number:09}', 'marker': f'large-{number:09}', 'payload': ''}
    length = size-len(json.dumps(doc).encode())
    if length < 64:
        raise ValueError('large document must have at least 64 payload bytes')
    rng = random.Random(number)
    doc['payload'] = base64.b64encode(rng.randbytes((length*3+3)//4)).decode().translate(str.maketrans('+/','AZ'))[:length]
    assert len(json.dumps(doc).encode()) == size
    return doc


def completion_race(case):
    key=f'snapshots/{case.identities["docs"]}/conditional-completion-race.tar.gz'
    path=f'/{case.bucket}/{case.prefix}/{key}'
    owned=[]
    statuses=[]
    try:
        for _ in range(2):
            status, raw, _=case.store.request(path+'?uploads','POST',b'',{'Content-Type':'application/gzip'})
            case.assertEqual(status,200,raw[:500])
            upload_id=ET.fromstring(raw).findtext('.//{*}UploadId')
            case.assertTrue(upload_id)
            owned.append(upload_id)
        def finish(upload_id):
            from urllib.parse import urlencode
            query=urlencode({'uploadId':upload_id,'partNumber':1})
            payload=os.urandom(5*1024*1024)
            status,raw,headers=case.store.request(path+'?'+query,'PUT',payload)
            case.assertEqual(status,200,raw[:500])
            etag=next(value for name,value in headers.items() if name.lower()=='etag')
            xml=ET.Element('CompleteMultipartUpload'); part=ET.SubElement(xml,'Part')
            ET.SubElement(part,'PartNumber').text='1';ET.SubElement(part,'ETag').text=etag
            barrier.wait()
            return case.store.request(path+'?'+urlencode({'uploadId':upload_id}),'POST',ET.tostring(xml),{'If-None-Match':'*'})[0]
        import threading
        barrier=threading.Barrier(2,timeout=120)
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            statuses=list(pool.map(finish,owned))
        case.measurements['multipart_completion_race']={'statuses':statuses,'successes':statuses.count(200)}
        case.assertEqual(statuses.count(200),1,statuses)
        case.assertTrue(all(status in (200,409,412) for status in statuses),statuses)
    finally:
        from urllib.parse import urlencode
        original=sys.exc_info()[1]
        failures=[]
        for upload_id in owned:
            try:
                status,_,_=case.store.request(path+'?'+urlencode({'uploadId':upload_id}),'DELETE')
                if status not in (200,204,404):failures.append({'upload_id':upload_id,'status':status})
            except Exception as error:
                failures.append({'upload_id':upload_id,'error_type':type(error).__name__})
        if failures:
            case.measurements['multipart_cleanup_failures']=failures
            raise RuntimeError('owned multipart cleanup failed: '+json.dumps(failures)) from original


def ingest(engine, count, size, out):
    batch_size=max(1,2*1024*1024//size)
    refusals=[]
    try:
        with (out/'accepted.jsonl').open('w') as receipts:
            for start in range(0,count,batch_size):
                docs=[document(i,size) for i in range(start,min(count,start+batch_size))]
                body={'requests':[{'action':'addObject','body':doc} for doc in docs]}
                _slice1.confirmed_batch(engine.base,body,refusals)
                receipts.write(json.dumps({'status':200,'start':start,'count':len(docs)})+'\n')
                receipts.flush();os.fsync(receipts.fileno())
                if start%(batch_size*64)==0:
                    print(f'large multipart ingest {start+len(docs)}/{count}; refusals={len(refusals)}',flush=True)
    finally:
        (out/'ingest-refusals.json').write_text(json.dumps(refusals,indent=2)+'\n')
    return refusals


def run(case, count, size):
    engine=case.engine(extra_env={
        'FLAPJACK_MAX_RECORD_BYTES':str(size+1024),
        'FLAPJACK_HA_SNAPSHOT_TIMEOUT_MS':'1800000',
        'FLAPJACK_REQUEST_TIMEOUT_SECS':'3600'})
    out=case.output/case._testMethodName
    out.mkdir(parents=True,exist_ok=True)
    batch_size=max(1,2*1024*1024//size)
    started=time.monotonic()
    refusals=ingest(engine,count,size,out)
    ingest_seconds=time.monotonic()-started
    before=sum(p.stat().st_size for p in (case.root/'data/docs').rglob('*') if p.is_file())
    with PeakMemory(engine.process.pid) as peak:
        status,raw,_=request(engine.base+'/1/indexes/docs/snapshot','POST',{},timeout=3600)
        case.assertEqual(status,200,raw[:500])
        snapshot=json.loads(raw)
    (out/'snapshot.json').write_text(json.dumps(snapshot,indent=2)+'\n')
    case.measurements['large_multipart']={'documents':count,'source_document_bytes':count*size,
        'index_bytes':before,'ingest_seconds':ingest_seconds,'ingest_refusals':refusals,'snapshot_bytes':snapshot['size_bytes'],
        'snapshot_upload_seconds':snapshot['snapshot_upload_ms']/1000,
        'snapshot_export_seconds':snapshot['snapshot_export_ms']/1000,'snapshot_memory':peak.result()}
    if case.store.real_s3:
        case.assertGreater(snapshot['size_bytes'],5_000_000_000)
    case.assertEqual(snapshot['upload_mode'],'multipart')
    case.assertEqual(case.batch(engine,[{'objectID':'tail','marker':'after-snapshot'}])[0],200)
    engine.process.kill();engine.process.wait();shutil.rmtree(case.root/'data')
    started=time.monotonic()
    fresh=case.engine('fresh',startup_timeout=3600)
    ready=time.monotonic()-started
    metrics,line=restore_metrics(fresh)
    case.measurements['large_multipart'].update({'restore':metrics,'restore_ready_seconds':ready})
    (out/'restore-timing.txt').write_text(line+'\n')
    actual_count=api(fresh.base,'/1/indexes/docs/query','POST',{'query':'','hitsPerPage':0})['nbHits']
    if actual_count != count+1:
        case.stop_for_safety('accepted write lost',{'expected_count':count+1,'actual_count':actual_count})
    for start in range(0,count,batch_size):
        indexes=range(start,min(count,start+batch_size))
        values=api(fresh.base,'/1/indexes/docs/objects','POST',{'requests':[
            {'indexName':'docs','objectID':f'large-{i:09}'} for i in indexes]})['results']
        case.assertEqual(len(values),len(indexes))
        for number,actual in zip(indexes,values):
            expected=document(number,size)
            if actual is None or any(actual.get(k)!=v for k,v in expected.items()):
                case.stop_for_safety('accepted write lost',{'first_mismatched_id':number})
    if api(fresh.base,'/1/indexes/docs/tail')['marker']!='after-snapshot':
        case.stop_for_safety('accepted write lost',{'missing':'tail'})
    case.measurements['large_multipart'].update({'missing_writes':0,'all_payloads_match':True})
    completion_race(case)
