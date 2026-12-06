import fs from 'node:fs';
import readline from 'node:readline';
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {meter} from '../write_speed/wire.mjs';
import {diagnosticClient} from './diagnostic_client.mjs';
const cfg=JSON.parse(fs.readFileSync(process.argv[2])),require=createRequire(cfg.sdk),{algoliasearch}=require('algoliasearch');
const client=diagnosticClient(algoliasearch,'flapjack',cfg.key,[{url:new URL(cfg.base).host,protocol:'http',accept:'readWrite'}]);
async function task(id){const end=performance.now()+300000;while(true){const r=await client.getTask({indexName:cfg.index,taskID:id});if(r.status==='published')return;if(performance.now()>end)throw Error('task observation ceiling');await new Promise(r=>setTimeout(r,20));}}
const result={report_only:true,engine:cfg.engine,corpus:cfg.corpus,rows:{},clock:'stock SDK response event with300s diagnostic timeout; unchanged default2s crossings retained'},timing=meter();const save=()=>fs.writeFileSync(cfg.output,JSON.stringify(result,null,2)+'\n');
try{
 let receipt=await client.setSettings({indexName:cfg.index,indexSettings:{searchableAttributes:['name','description','brand','material','collection','category'],attributesForFaceting:['category'],attributesToHighlight:[],attributesToSnippet:[]}});await task(receipt.taskID);
 let batch=[],count=0;const start=performance.now();async function flush(){if(!batch.length)return;for(const r of await client.saveObjects({indexName:cfg.index,objects:batch,batchSize:500}))await task(r.taskID);count+=batch.length;batch=[];}
 for await(const line of readline.createInterface({input:fs.createReadStream(cfg.records),crlfDelay:Infinity})){batch.push(JSON.parse(line));if(batch.length===500)await flush();}await flush();
 const all=await client.searchSingleIndex({indexName:cfg.index,searchParams:{query:'',hitsPerPage:0}});assert.equal(all.nbHits,count);assert.equal(count,cfg.corpus.records);result.seed_seconds=(performance.now()-start)/1000;save();console.log('NATURAL SEEDED',count,result.seed_seconds);
 for(const [kind,queries] of Object.entries(cfg.queries)){
  const samples=result.rows[kind]=[];
  for(const query of queries){const r=await timing.measure(()=>client.searchSingleIndex({indexName:cfg.index,searchParams:query}));const matches=r.reply?.nbHits;delete r.reply;if(r.message)r.message=r.message.split(cfg.key).join('[redacted]');samples.push({...r,request:query,matches,over_default_2s:r.header_ms>2000});save();}
  console.log('NATURAL ROW',kind,JSON.stringify(samples.map(r=>({headers:r.header_ms,status:r.status,matches:r.matches}))));
 }
 result.complete=Object.keys(result.rows).length===7&&Object.values(result.rows).every(rows=>rows.length===30&&rows.every(r=>r.status===200&&!r.error));save();if(!result.complete)process.exitCode=1;
}finally{timing.restore();await client.destroy?.();}
