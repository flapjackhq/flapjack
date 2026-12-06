import fs from 'node:fs';
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
const cfg=JSON.parse(fs.readFileSync(process.argv[2])),{algoliasearch}=createRequire(cfg.sdk)('algoliasearch');
const host=new URL(cfg.base);assert.equal(host.hostname,'127.0.0.1');
const client=algoliasearch('flapjack',cfg.key,{hosts:[{url:host.host,protocol:'http',accept:'readWrite'}],timeouts:{connect:30000,read:30000,write:30000}});
// This checks receipt retention, not the unchanged two-second latency gate.
// A thirty-second response observation separates it from earlier header stalls.
const result={engine:cfg.engine,observation_timeouts_ms:client.transporter.timeouts,rows:[]};
const save=()=>fs.writeFileSync(cfg.output,JSON.stringify(result,null,2)+'\n');
let ids=[],failedTask=null;
const send=client.transporter.requester.send.bind(client.transporter.requester);
client.transporter.requester.send=async request=>{
 const response=await send(request),path=new URL(request.url).pathname;
 if(request.method==='POST'&&path.endsWith('/batch')&&response.status>=200&&response.status<300)ids.push(JSON.parse(response.content).taskID);
 if(response.status===404&&path.includes('/task/'))failedTask=Number(path.split('/').at(-1));
 return response;
};
try{
 for(const n of [1000,1001]){
  ids=[];failedTask=null;const row={records:n,batches:0,verified:0,status:200,wait_batch:null},indexName='retention-'+n,objects=Array.from({length:n},(_,i)=>({objectID:String(i),title:'Import record '+i})),start=performance.now();result.rows.push(row);
  try{await client.saveObjects({indexName,objects,batchSize:1,waitForTasks:true});}catch(e){row.status=e.status||0;row.wait_batch=failedTask==null?null:ids.indexOf(failedTask)+1;row.error={name:e.name,message:String(e.message).split(cfg.key).join('[redacted]')};}
  row.batches=ids.length;save();
  // The failing first wait never excuses reading un-published effects: observe
  // the final acknowledged task before checking every acknowledged record.
  if(ids.length===n){
   await client.waitForTask({indexName,taskID:ids.at(-1)});
   for(let offset=0;offset<n;offset+=1000){const expected=objects.slice(offset,offset+1000),r=await client.getObjects({requests:expected.map(o=>({indexName,objectID:o.objectID}))});assert.deepEqual(r.results,expected);row.verified+=expected.length;}
  }
  row.seconds=(performance.now()-start)/1000;save();console.log('LARGE IMPORT WAIT '+n+' batches: '+(row.status===200?'ok':'fails at batch '+row.wait_batch+' with '+row.status));
 }
}finally{await client.destroy?.();}
