import {createRequire} from 'node:module';
import fs from 'node:fs';
import {execFileSync} from 'node:child_process';
import {isDeepStrictEqual} from 'node:util';
import {document, fixtures, profile} from './product_fixture.mjs';
const {algoliasearch}=createRequire(new URL('./sdk/package.json',import.meta.url))('algoliasearch');
const cfg=JSON.parse(fs.readFileSync(process.argv[2]));
const activeBytesProgram=fs.readFileSync(new URL('./active_bytes.py',import.meta.url),'utf8');
const hosts=cfg.hosts.map(x=>{const u=new URL(x);return {url:u.host,protocol:u.protocol.slice(0,-1),accept:'readWrite'};});
const sdkVersion=JSON.parse(fs.readFileSync(new URL('./sdk/package.json',import.meta.url))).dependencies.algoliasearch;
const result={sdk:sdkVersion,timeoutOverrides:false,clientInstances:1,workers:cfg.workers,mode:cfg.mode,acks:[],errors:[],frames:[],checked:0,wrong:[]};
const selected = profile(cfg.fixture ?? 'T');
const doc = i => document(i, cfg.fixture ?? 'T', cfg.vectors);
function client(worker){return algoliasearch('flapjack','ha-protocol-test-only-admin-key-0000000000000000',{hosts,logger:{debug:()=>Promise.resolve(),error:()=>Promise.resolve(),info:(_message,f)=>{if(f?.response&&f?.request)result.frames.push({utc:new Date().toISOString(),worker,method:f.request.method,status:f.response.status,responseContent:typeof f.response.content==='string'?f.response.content.slice(0,512):undefined,isTimedOut:f.response.isTimedOut,connectTimeout:f.request.connectTimeout,responseTimeout:f.request.responseTimeout});return Promise.resolve();}}});}
let lastFlush=0;function flush(force=false){const now=Date.now();if(force||now-lastFlush>=1000){fs.writeFileSync(cfg.result,JSON.stringify(result));lastFlush=now;}}
const sharedClient=client('shared');
async function worker(n){const api=sharedClient;let turn=0;while(!fs.existsSync(cfg.stop)){
 const start=((turn++*cfg.workers+n)*32)%cfg.records;
 const records=Array.from({length:Math.min(32,cfg.records-start)},(_,j)=>doc(start+j));
 const began=performance.now(),beganUtc=new Date().toISOString();let task;
 try{const r=await api.batchWithHTTPInfo({indexName:'docs',batchWriteParams:{requests:records.map(body=>({action:'addObject',body}))}});task=r.data.taskID;result.acks.push({beganUtc,completedUtc:new Date().toISOString(),worker:n,start,count:records.length,taskID:task,elapsedMs:performance.now()-began});}
 catch(e){result.errors.push({beganUtc,completedUtc:new Date().toISOString(),worker:n,start,elapsedMs:performance.now()-began,name:e.name,status:e.status,message:e.message});}
 flush();if(task!==undefined){try{await api.waitForTask({indexName:'docs',taskID:task});}catch(e){result.errors.push({worker:n,phase:'publication',name:e.name,status:e.status,message:e.message});flush();}}
 if(turn>=100000)throw Error('bounded overwrite workload exhausted');
}}
if(cfg.mode==='configure'){
 const task=await sharedClient.setSettings({indexName:'docs',indexSettings:fixtures.settings});
 await sharedClient.waitForTask({indexName:'docs',taskID:task.taskID});
 const settings=await sharedClient.getSettings({indexName:'docs'});
 result.settings=Object.fromEntries(Object.keys(fixtures.settings).map(key=>[key,settings[key]]));
 if(!isDeepStrictEqual(result.settings,fixtures.settings))throw Error('Fixture settings were not published');
}
else if(cfg.mode==='seed'){
 const api=sharedClient;let start=0;
 const began=performance.now();result.recordJsonBytes={min:null,max:0};
 function activeBytes(){return Number(execFileSync('docker',['exec','-i',cfg.container,'python3','-',cfg.containerIndexDir],{input:activeBytesProgram,encoding:'utf8',timeout:10000}).trim());}
 do{const count=cfg.targetBytes?selected.seedBatchSize:Math.min(selected.seedBatchSize,cfg.records-start);const records=Array.from({length:count},(_,j)=>doc(start+j));const began=performance.now(),beganUtc=new Date().toISOString();let task;
 for(const record of records){const size=Buffer.byteLength(JSON.stringify(record));result.recordJsonBytes.min=Math.min(result.recordJsonBytes.min??size,size);result.recordJsonBytes.max=Math.max(result.recordJsonBytes.max,size);if(size>fixtures.recordLimitBytes)throw Error('Seed record exceeds product limit');}
 try{const r=await api.batchWithHTTPInfo({indexName:'docs',batchWriteParams:{requests:records.map(body=>({action:'addObject',body}))}});task=r.data.taskID;result.acks.push({beganUtc,completedUtc:new Date().toISOString(),start,count,taskID:task,elapsedMs:performance.now()-began});}catch(e){result.errors.push({start,name:e.name,status:e.status,message:e.message});}
 flush();if(task!==undefined)await api.waitForTask({indexName:'docs',taskID:task});start+=count;result.records=start;result.activeBytes=cfg.container?activeBytes():null;flush();
 if(start%1024===0)console.log(JSON.stringify({seeded:start,activeBytes:result.activeBytes,errors:result.errors.length}));
 if(result.errors.length||start>=4000000)break;
 }while(cfg.targetBytes ? result.activeBytes<cfg.targetBytes : start<cfg.records);
 result.seedingSeconds=(performance.now()-began)/1000;
}
else if(cfg.mode==='overwrite'){await Promise.all(Array.from({length:cfg.workers},(_,n)=>worker(n)));}
else if(cfg.mode==='verify'){const api=sharedClient;const ids=cfg.expectedIDs??Array.from({length:cfg.records},(_,i)=>i);for(let start=0;start<ids.length;start+=16){
 const expected=ids.slice(start,start+16).map(doc);
 const r=await api.getObjects({requests:expected.map(d=>({indexName:'docs',objectID:d.objectID}))});
 if(r.results.length!==expected.length)throw Error('getObjects verification response is incomplete');
 r.results.forEach((value,j)=>{const d=expected[j];const wanted={...d};delete wanted._vectors;const actual=value===null?null:{...value};if(actual)delete actual._vectors;if(!isDeepStrictEqual(actual,wanted))result.wrong.push(d.objectID);result.checked++;});
 if(result.wrong.length)break;
 }
 const count=await api.searchSingleIndex({indexName:'docs',searchParams:{query:'',hitsPerPage:0}});result.recordCount=count.nbHits;
}
flush(true);console.log(JSON.stringify({mode:result.mode,acks:result.acks.length,errors:result.errors.length,frames:result.frames.length,checked:result.checked,wrong:result.wrong.length}));
