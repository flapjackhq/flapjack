// Steady-write rows explicitly retry refused attempts; retain every refusal. No product knobs. The measured client has one host and defaults.
import fs from 'node:fs';
import readline from 'node:readline';
import {steadyWrites} from './steady.mjs';
import {createRequire} from 'node:module';
import assert from 'node:assert/strict';
import {summary,availability,violations,rowFailures,measurementComplete,measured} from './metrics.mjs';
import {meter} from './wire.mjs';
import {collect,check,publishedProbes} from './collect.mjs';
import {copyPlan} from './copy_plan.mjs';
import {observeEverySecond} from './probe_schedule.mjs';
const cfg=JSON.parse(fs.readFileSync(process.argv[2],'utf8')),require=createRequire(cfg.sdk),{algoliasearch}=require('algoliasearch');
const hosts=[{url:new URL(cfg.base).host,protocol:'http',accept:'readWrite'}];
let stock=algoliasearch('flapjack',cfg.key,{hosts});
let setup=algoliasearch('flapjack',cfg.key,{hosts,timeouts:{connect:300000,read:300000,write:300000}});
const telemetry=meter(),rows=[],fixtures={},sleep=ms=>new Promise(r=>setTimeout(r,ms));
const serializeError=e=>({error:e.name,message:String(e.message).split(cfg.key).join('[redacted]'),status:e.status||0});
async function measure(fn){const r=await telemetry.measure(fn);if(r.message)r.message=r.message.split(cfg.key).join('[redacted]');return r;}
async function task(name,id){assert.ok(Number.isSafeInteger(id)&&id>0,'real task receipt required');const deadline=performance.now()+300000;while(true){const r=await setup.getTask({indexName:name,taskID:id});if(r.status==='published')return r;if(performance.now()>deadline)throw Error('task publication observation ceiling');await sleep(20);}}
async function measuredTask(name,fn){const r=await measure(fn);if(r.reply?.taskID){r.taskID=r.reply.taskID;try{await task(name,r.taskID);r.published_ms=performance.now()-r.start_ms;}catch(e){r.publication_error=serializeError(e);}}delete r.reply;return r;}
async function write(name,body,client=stock){return client.saveObject({indexName:name,body});}
async function seed(size,name){
 let answer=await setup.setSettings({indexName:name,indexSettings:{searchableAttributes:['name','description','brand','material','collection','category'],attributesForFaceting:['category','filterOnly(gateGroup)'],attributesToHighlight:[],attributesToSnippet:[]}});await task(name,answer.taskID);
 let batch=[],count=0;
 async function flush(){if(!batch.length)return;const receipts=await setup.saveObjects({indexName:name,objects:batch,batchSize:500});for(const r of receipts)await task(name,r.taskID);count+=batch.length;batch=[];}
 const lines=readline.createInterface({input:fs.createReadStream(cfg.fixtures[size].path),crlfDelay:Infinity});
 for await(const line of lines){batch.push(JSON.parse(line));if(batch.length===500)await flush();}await flush();
 const r=await setup.searchSingleIndex({indexName:name,searchParams:{query:'',hitsPerPage:0}});assert.equal(r.nbHits,count);console.log('SEEDED',name,count);
}
function probeRecord(id){return{objectID:id,name:'Operation probe',gateGroup:99};}
async function monitor(name,kind,stop,events,prefix){
 await observeEverySecond(async sequence=>{
  const object=probeRecord('availability-'+prefix+'-'+sequence);
  if(kind==='search')await stock.clearCache();
  const r=await measure(()=>kind==='search'?stock.searchSingleIndex({indexName:name,searchParams:{query:'',hitsPerPage:1,attributesToRetrieve:['objectID']}}):write(name,object));
  if(r.reply?.taskID){r.taskID=r.reply.taskID;r.object=object;}delete r.reply;events.push(r);
 },stop);
}
async function verify(name,expected){for(let i=0;i<expected.length;i+=1000){const batch=expected.slice(i,i+1000);const r=await setup.getObjects({requests:batch.map(row=>({indexName:name,objectID:row.objectID}))});assert.deepEqual(r.results,batch);}}
let fixtureError;
function save(){const complete=measurementComplete(rows),cellComplete=cfg.only_single_small&&rows.length===1&&rows[0].name==='single'&&rows[0].size==='SMALL'&&rows[0].samples.length===50&&rows[0].warmups.length===5&&[...rows[0].samples,...rows[0].warmups].every(measured);const result={complete,scope:cfg.only_single_small?'single-SMALL':'whole',cell_complete:cellComplete,fixture_error:fixtureError,engine:cfg.engine,sdk:JSON.parse(fs.readFileSync(new URL('../large_ha_nightly/sdk/package.json',import.meta.url),'utf8')).dependencies.algoliasearch,defaults:stock.transporter.timeouts,fixtures:cfg.fixtures,rows,row_failures:rowFailures(rows),failures:[...violations(rows),...(!complete&&!cellComplete?['measurement incomplete']:[])],limits:['One default stock Node client host; header waits abort at its configured limit. No task is invented for a timed-out answer.','Setup and post-call task/effect audit use a separate generous client; measured calls keep defaults.','The two probe streams launch one request each second throughout the operation; slow calls can overlap. Request timestamps and longest successful-answer gaps are retained, not inferred lock durations.']};result.fixtures=Object.fromEntries(Object.entries(result.fixtures).map(([size,{path,...metadata}])=>[size,metadata]));fs.writeFileSync(cfg.output+'/result.json',JSON.stringify(result,null,2)+'\n');return result;}
function print(){console.log(cfg.only_single_small?'WRITE CELL single-SMALL diagnostic:':'WRITE GATE main:');console.log('| Operation | Size | Answers | Header median/p95/max ms | Published median/p95/max ms | Failed search/write | Longest gap search/write ms |');console.log('|---|---|---:|---|---|---|---|');for(const r of rows){const fmt=a=>a.median==null?'missing':[a.median,a.p95,a.max].map(x=>x.toFixed(2)).join('/');console.log(`| ${r.name} | ${r.size||'LARGE'} | ${r.samples.map(s=>s.status).join(',')} | ${fmt(summary(r.samples.map(s=>s.header_ms)))} | ${fmt(summary(r.samples.map(s=>s.published_ms)))} | ${r.availability? r.availability.search.failed+'/'+r.availability.write.failed:'—'} | ${r.availability?r.availability.search.longest_success_gap_ms.toFixed(2)+'/'+r.availability.write.longest_success_gap_ms.toFixed(2):'—'} |`);}}
try{
 for(const [size,fixture] of Object.entries(cfg.fixtures).filter(([size])=>size!=='NIGHTLY'))fixtures[size]=fs.readFileSync(fixture.path,'utf8').trim().split('\n').map(JSON.parse);
 for(const size of (cfg.only_single_small?['SMALL']:['SMALL','LARGE'])){
  const name='write_speed_'+size.toLowerCase(),row={name:'single',size,warmups:[],samples:[]};rows.push(row);
  await collect(row,async()=>{await seed(size,name);for(let n=0;n<55;n++){const r=await measuredTask(name,()=>write(name,{...fixtures[size][0],generation:n}));(n<5?row.warmups:row.samples).push(r);}if(row.samples.at(-1).published_ms!=null)await verify(name,[{...fixtures[size][0],generation:54}]);},serializeError);save();
 }
 if(!cfg.only_single_small){
 console.log('IDLE LARGE: no search, task or write request for 120 seconds');await sleep(120000);
 rows.push({name:'idle-first',size:'LARGE',samples:[await measuredTask('write_speed_large',()=>write('write_speed_large',{...fixtures.LARGE[1],generation:1}))]});save();
 const batch=fixtures.LARGE.slice(0,1000).map(r=>({...r,generation:2}));
 const batchRow={name:'batch-1000',samples:[]};rows.push(batchRow);await collect(batchRow,async()=>{const batched=await measure(()=>stock.saveObjects({indexName:'write_speed_large',objects:batch,batchSize:1000}));batchRow.samples.push(batched);if(batched.reply){for(const receipt of batched.reply)await task('write_speed_large',receipt.taskID);batched.published_ms=performance.now()-batched.start_ms;await verify('write_speed_large',batch);}delete batched.reply;},serializeError);save();
 for(const operation of ['clear','settings-no-rebuild','settings-searchable','settings-facets-rebuild','copy-settings','deleteBy-1pct','move-small-onto-large']){
  const row={name:operation,samples:[],probes:{search:[],write:[]},rounds:[]};rows.push(row);
  await collect(row,async()=>{
   const name='write_speed_'+operation.replaceAll('-','_'),source=name+'_small';await seed('LARGE',name);
   if(operation==='move-small-onto-large')await seed('SMALL',source);
   // Current main:6/16 COPY/recovery windows lost a published probe. Repeat
   // >=64 complete windows and >=128 acknowledged probes; a one-sided99%
   // clean-window bound .874941^64 is <.001 (independent-window assumption).
   for(let round=0;round<(operation==='copy-settings'?copyPlan.maxWindows:1)&&(operation!=='copy-settings'||round<copyPlan.minWindows||(row.published_probe_writes||0)<copyPlan.minAcknowledged);round++){
    const destination=name+'_copy_'+round,stop={value:false},events={search:[],write:[]},start=performance.now();
    const observers=['search','write'].map(kind=>monitor(name,kind,stop,events[kind],round));await sleep(100);
    let sample;try{
     const call=()=>operation==='clear'?stock.clearObjects({indexName:name}):operation==='settings-no-rebuild'?stock.setSettings({indexName:name,indexSettings:{hitsPerPage:21}}):operation==='settings-facets-rebuild'?stock.setSettings({indexName:name,indexSettings:{attributesForFaceting:['searchable(category)','filterOnly(gateGroup)']}}):operation==='settings-searchable'?stock.setSettings({indexName:name,indexSettings:{searchableAttributes:['description','name','brand','material','collection','category']}}):operation==='copy-settings'?stock.operationIndex({indexName:name,operationIndexParams:{operation:'copy',destination,scope:['settings']}}):operation==='deleteBy-1pct'?stock.deleteBy({indexName:name,deleteByParams:{filters:'gateGroup:0'}}):stock.operationIndex({indexName:source,operationIndexParams:{operation:'move',destination:name}});
     sample=await measuredTask(operation==='copy-settings'?destination:name,call);row.samples.push(sample);await sleep(1100);
    }finally{stop.value=true;await Promise.all(observers);}
    const end=performance.now(),frame={round,availability:Object.fromEntries(['search','write'].map(k=>[k,availability(events[k],start,end)]))};row.rounds.push(frame);
    for(const kind of ['search','write'])row.probes[kind].push(...events[kind]);
    row.availability=Object.fromEntries(['search','write'].map(kind=>[kind,{attempts:row.probes[kind].length,failed:row.rounds.reduce((n,f)=>n+f.availability[kind].failed,0),longest_success_gap_ms:Math.max(...row.rounds.map(f=>f.availability[kind].longest_success_gap_ms))}]));
    if(!['clear','move-small-onto-large'].includes(operation)){
     const acknowledged=events.write.filter(r=>r.taskID);
     for(const r of acknowledged)await check(row,'probe task observation',async()=>{r.task_response=await task(name,r.taskID);});
     const published=publishedProbes(acknowledged);row.acknowledged_writes=(row.acknowledged_writes||0)+acknowledged.length;
     if(published.length)await check(row,'probe readback',async()=>{
      const got=await setup.getObjects({requests:published.map(r=>({indexName:name,objectID:r.object.objectID}))});
      row.published_probe_writes=(row.published_probe_writes||0)+published.length;
      row.acknowledged_missing=(row.acknowledged_missing||0)+got.results.filter(r=>r===null).length;
      (row.probe_readback??=[]).push(...got.results);
      assert.deepEqual(got.results.filter(r=>r!==null),published.filter((_,i)=>got.results[i]!==null).map(r=>r.object));
     });
    }
    if(sample.status>=200&&sample.status<300&&sample.published_ms!=null){
     if(operation==='clear')await check(row,'clear effect',async()=>{for(let i=0;i<fixtures.LARGE.length;i+=1000){const r=await setup.getObjects({requests:fixtures.LARGE.slice(i,i+1000).map(object=>({indexName:name,objectID:object.objectID}))});assert.ok(r.results.every(object=>object===null),'clear must remove every seeded record');}});
     if(operation==='settings-no-rebuild')await check(row,'settings effect',async()=>assert.equal((await setup.getSettings({indexName:name})).hitsPerPage,21));
     if(operation==='settings-searchable')await check(row,'settings effect',async()=>assert.equal((await setup.getSettings({indexName:name})).searchableAttributes[0],'description'));
     if(operation==='settings-facets-rebuild')await check(row,'settings effect',async()=>assert.deepEqual((await setup.getSettings({indexName:name})).attributesForFaceting,['searchable(category)','filterOnly(gateGroup)']));
     if(operation==='copy-settings'){
      await check(row,'copy destination',async()=>assert.equal((await setup.searchSingleIndex({indexName:destination,searchParams:{query:'',hitsPerPage:0}})).nbHits,0));
      await check(row,'copy source',async()=>verify(name,fixtures.LARGE));
     }
     if(operation==='deleteBy-1pct'){
      await check(row,'delete matched records',async()=>{const r=await setup.getObjects({requests:fixtures.LARGE.filter(r=>r.gateGroup===0).map(r=>({indexName:name,objectID:r.objectID}))});assert.ok(r.results.every(r=>r===null));});
      await check(row,'delete unmatched records',async()=>verify(name,fixtures.LARGE.filter(r=>r.gateGroup!==0)));
     }
     if(operation==='move-small-onto-large')await check(row,'move effect',async()=>verify(name,fixtures.SMALL));
    }
   }
   if(operation==='copy-settings'&&(row.published_probe_writes||0)<copyPlan.minAcknowledged)(row.effect_failures??=[]).push({kind:'copy probe coverage',message:'fewer published/read probe writes than the repeated COPY plan requires'});
  },serializeError);save();
 }
 for(const size of ['LARGE','NIGHTLY']){
  const name='write_speed_steady_'+size.toLowerCase();await seed(size,name);
  for(const [interval,duration] of [[40,480],[10,180]]){
   const row={name:'steady-'+interval+'s',size,expected_writes:duration/interval,samples:[]};rows.push(row);
   await collect(row,async()=>{
    row.samples=await steadyWrites({intervalMs:interval*1000,durationMs:duration*1000,attempt:async(id,n)=>{
     const object=probeRecord(`steady-${interval}-${id}`),sample=await measure(()=>write(name,object));
     if(sample.reply?.taskID)sample.taskID=sample.reply.taskID;delete sample.reply;return sample;
    },observe:async(sample,id)=>check(row,'steady publication/readback',async()=>{
     await task(name,sample.taskID);sample.published_ms=performance.now()-sample.start_ms;
     await verify(name,[probeRecord(`steady-${interval}-${id}`)]);
    })});
    row.longest_refusal_ms=Math.max(0,...row.samples.map(s=>s.refused_ms||0));
    row.longest_late_ms=Math.max(0,...row.samples.map(s=>s.late_ms||0));
   },serializeError);save();
  }
  const removed=await setup.deleteIndex({indexName:name});await task(name,removed.taskID);
 }
 }
 const result=save();print();console.log(result.failures.length?'WRITE GATE RED '+result.failures.join('; '):'WRITE GATE GREEN');process.exitCode=Number(result.failures.length>0);
}catch(e){fixtureError=serializeError(e);save();print();console.error('FIXTURE FAILED',JSON.stringify(serializeError(e)));process.exitCode=2;}finally{telemetry.restore();await stock.destroy?.();await setup.destroy?.();}
