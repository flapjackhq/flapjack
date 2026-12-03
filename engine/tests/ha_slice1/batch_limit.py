"""Observe receipt/refusal and strict client latency separately; no engine policy."""
import json
import secrets
import time
from large import document
from step1_probe import request


def measure(proof):
    base_prefix = proof.prefix
    trials = []
    def trial(count):
        proof.prefix = base_prefix + '/size-' + str(count) + '-' + secrets.token_hex(4)
        proof.identities = {'docs': 'batch-' + secrets.token_hex(12)}
        engine = proof.engine('batch-' + str(len(trials)), extra_env={
            'FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1', 'FLAPJACK_MAX_BATCH_SIZE':'1048576',
            'FLAPJACK_MAX_BODY_MB':'2048'})
        body = json.dumps({'requests':[{'action':'addObject','body':document(i,1024)} for i in range(count)]}).encode()
        started = time.perf_counter()
        try:
            status, data, headers = request(engine.base + '/1/indexes/docs/batch','POST',body,timeout=60)
            elapsed = (time.perf_counter()-started)*1000
            confirmed = status == 200 and elapsed <= 10000
            row = {'documents':count,'request_bytes':len(body),'status':status,'http_ms':elapsed,
                   'confirmed_within_10s':confirmed,'ambiguous':headers.get('x-flapjack-write-ambiguous')}
            trials.append(row)
            (proof.output / "batch-trials.json").write_text(json.dumps(trials,indent=2)+"\n")
            print('batch boundary: '+json.dumps(row),flush=True)
            if status not in (200,503):
                raise AssertionError(('boundary blocked by a different policy',status,data[:300]))
            # Client elapsed time also includes HTTP/JSON overhead outside the
            # engine's acknowledgement timer. A slow 200 is still confirmed;
            # only a real 503 brackets the refusal boundary. Keep the strict
            # ten-second observation above without treating it as a status.
            return status == 200
        finally:
            # A 503 is ambiguous. Stop this isolated probe; never treat its late
            # completion as confirmation inside the deadline or reuse its IDs.
            engine.process.kill()
            engine.process.wait()
            engine.close()
    low, high = 0, 1024
    while trial(high):
        low, high = high, high*2
        if high > 1048576:
            return {'label':'LOCAL STORE; fresh index per probe; 1 KiB varied records',
                    'largest_observed_confirmed_batch':max((row['documents'] for row in trials if row['confirmed_within_10s']), default=0),
                    'boundary_not_found':True,'trials':trials}
    while high-low > 1:
        middle = (low+high)//2
        if trial(middle):
            low=middle
        else:
            high=middle
    result = {'label':'LOCAL STORE; fresh index per probe; 1 KiB varied records; observed HTTP200/503 boundary, not a size guarantee',
              'largest_observed_confirmed_batch':max(row['documents'] for row in trials if row['confirmed_within_10s']),
              'search_confirmed_documents':low,'search_refused_documents':high,
              'ack_timeout_ms':10000,'trials':trials}
    proof.measurements['client_batch_boundary']=result
    return result
