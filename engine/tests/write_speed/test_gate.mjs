import assert from 'node:assert/strict';
import {violations,summary,availability} from './metrics.mjs';
const ok={status:200,header_ms:5,elapsed_ms:6,published_ms:10,wire:[{status:200}]};
assert.deepEqual(violations([{name:'single',size:'SMALL',samples:Array(50).fill(ok)},{name:'single',size:'LARGE',samples:Array(50).fill({...ok,published_ms:30})}]),[]);
for(const row of [{...ok,header_ms:2001},{...ok,status:500},{...ok,status:503},{status:0,header_ms:null,elapsed_ms:2001,error:'RetryError'}])assert.ok(violations([{name:'single',size:'LARGE',samples:[row]}]).length);
assert.deepEqual(violations([{name:'operation',samples:[ok],probes:{search:[{...ok,status:503,retry_after:'1',error:'RetryError'}],write:[]}}]),[]);
for(const status of [400,403,404,503])assert.ok(violations([{name:'clear',samples:[{...ok,status,retry_after:null,write_ambiguous:status===503?'true':null,published_ms:undefined}]}]).length,'a refused primary operation is not green');
assert.ok(violations([{name:'idle-first',samples:[{...ok,status:503,retry_after:null,write_ambiguous:'true'}]}]).length);
assert.ok(violations([{name:'single',size:'SMALL',samples:[ok]},{name:'single',size:'LARGE',samples:[{...ok,published_ms:30.001}]}]).length);
assert.ok(violations([{name:'operation',samples:[ok],probes:{search:[{...ok,status:500}],write:[]}}]).length);
assert.ok(violations([{name:'single',samples:[{...ok,published_ms:undefined}]}]).length);
assert.equal(summary([1,2,3,4,5]).p95,5);
assert.deepEqual(availability([{start_ms:0,end_ms:20,status:200},{start_ms:1000,end_ms:1100,status:503},{start_ms:2000,end_ms:2050,status:200}],0,2100),{attempts:3,failed:1,longest_success_gap_ms:2030,last_success_to_end_ms:50});
console.log('PASS headers, first-idle failure, publication growth, server error and availability verdicts.');

assert.equal(availability([{start_ms:0,end_ms:20,status:200},{start_ms:1000,end_ms:1100,status:201},{start_ms:2000,end_ms:2050,status:200}],0,2100).longest_success_gap_ms,1080);
assert.deepEqual(violations([{name:'idle-first',samples:[{...ok,status:201}]}]),[]);
assert.ok(violations([{name:'single',samples:[{...ok,status:201,published_ms:undefined}]}]).length);
const {rowFailures}=await import('./metrics.mjs');
const copy={name:'copy-settings',samples:[ok],acknowledged_missing:1};
assert.deepEqual(Object.keys(rowFailures([{name:'single',size:'SMALL',samples:[ok]},{name:'single',size:'LARGE',samples:[{...ok,published_ms:31}]},copy])),['single-SMALL','single-LARGE','copy-settings']);
assert.equal(rowFailures([copy])['copy-settings'].length,1);
assert.ok(rowFailures([{name:'single',size:'SMALL',samples:[ok]},{name:'single',size:'LARGE',samples:[{...ok,published_ms:31}]}])['single-LARGE'].includes('publication growth'));
const {measurementComplete,expectedRows}=await import('./metrics.mjs');
function completeRows(){return expectedRows.map(key=>{const size=key.endsWith('-SMALL')?'SMALL':key.endsWith('-LARGE')?'LARGE':key.endsWith('-NIGHTLY')?'NIGHTLY':undefined;const name=size?key.slice(0,-size.length-1):key;return{name,size,samples:Array.from({length:name==='single'?50:name==='steady-40s'?12:name==='steady-10s'?18:1},(_,logical_id)=>({...ok,logical_id})),warmups:name==='single'?Array(5).fill(ok):[]};});}
const measured=completeRows();
assert.equal(measurementComplete(measured,'all'),true);
measured[8]={name:'copy-settings',samples:[],assertion_error:{message:'seed failed before measurement'}};
assert.equal(measurementComplete(measured,'all'),false,'a listed red cannot hide an unmeasured operation');

for(const sample of [{...ok,status:404},{...ok,error:'ParseError'}])assert.ok(violations([{name:'clear',samples:[ok],probes:{search:[sample],write:[]}}]).length,'unexpected probe failures must be red');

const early=completeRows();
early[0].samples[0]={status:null,wire:[],elapsed_ms:1,error:'ClientError'};
assert.equal(measurementComplete(early,'all'),false,'an immediate client error is unmeasured');
early[0].samples[0].elapsed_ms=2000;assert.equal(measurementComplete(early,'all'),true);
assert.equal(availability([{...ok,status:201}],0,10).failed,0);

assert.ok(violations([{name:"steady-40s",size:"NIGHTLY",samples:[{...ok,status:503,retry_after:null,write_ambiguous:"true"}],expected_writes:12}]).some(s=>s.includes("refused 503")));

const swapped=completeRows();swapped[4].name="unreviewed";assert.equal(measurementComplete(swapped),false);
const blocked=completeRows(),slow=blocked.find(r=>r.name==='steady-40s'&&r.size==='LARGE');
slow.samples=Array.from({length:12},(_,logical_id)=>({logical_id,not_issued:true,scheduled_ms:logical_id*40000,observed_ms:600000,late_ms:600000-logical_id*40000}));
assert.equal(measurementComplete(blocked),true,'a measured scheduling failure is red, not unmeasured');
assert.ok(rowFailures(blocked)['steady-40s-LARGE'].every(kind=>kind.startsWith('late ')));

const ambiguousProbe={...ok,status:503,retry_after:null,write_ambiguous:'true',error:'RetryError'};
assert.ok(violations([{name:'operation',samples:[ok],probes:{search:[],write:[ambiguousProbe]}}]).includes('operation: refused 503'),'ambiguous write probes remain availability failures');
assert.ok(violations([{name:'operation',samples:[ok],probes:{search:[],write:[{...ambiguousProbe,retry_after:'1'}]}}]).includes('operation: refused 503'),'an ambiguous marker overrides a stale retry hint');
