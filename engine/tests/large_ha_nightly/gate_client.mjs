import {createRequire} from 'node:module';
import fs from 'node:fs';
import {execFileSync} from 'node:child_process';
const {algoliasearch}=createRequire(new URL('./sdk/package.json',import.meta.url))('algoliasearch');
const cfg=JSON.parse(fs.readFileSync(process.argv[2]));
const hosts=cfg.hosts.map(x=>{const u=new URL(x);return {url:u.host,protocol:u.protocol.slice(0,-1),accept:'readWrite'};});
const sdkVersion=JSON.parse(fs.readFileSync(new URL('./sdk/package.json',import.meta.url))).dependencies.algoliasearch;
const result={sdk:sdkVersion,timeoutOverrides:false,clientInstances:1,workers:cfg.workers,mode:cfg.mode,acks:[],errors:[],frames:[],checked:0,wrong:[]};
function doc(i){let s=(i+1)>>>0;const words=[];for(let j=0;j<7300;j++){s^=s<<13;s^=s>>>17;s^=s<<5;words.push('word'+((s>>>0)%4096).toString(16).padStart(4,'0'));}const d={objectID:`large-${String(i).padStart(9,'0')}`,marker:i,payload:''};d.payload=words.join(' ').slice(0,65536-Buffer.byteLength(JSON.stringify(d)));if(cfg.vectors)d._vectors={default:[1,(i%17)/17,(i%23)/23]};return d;}
function client(worker){return algoliasearch('flapjack','ha-protocol-test-only-admin-key-0000000000000000',{hosts,logger:{debug:()=>Promise.resolve(),error:()=>Promise.resolve(),info:(_message,f)=>{if(f?.response&&f?.request)result.frames.push({worker,status:f.response.status,responseContent:typeof f.response.content==='string'?f.response.content.slice(0,512):undefined,isTimedOut:f.response.isTimedOut,connectTimeout:f.request.connectTimeout,responseTimeout:f.request.responseTimeout});return Promise.resolve();}}});}
let lastFlush=0;function flush(force=false){const now=Date.now();if(force||now-lastFlush>=1000){fs.writeFileSync(cfg.result,JSON.stringify(result));lastFlush=now;}}
const sharedClient=client('shared');
async function worker(n){const api=sharedClient;let turn=0;while(!fs.existsSync(cfg.stop)){
 const start=((turn++*cfg.workers+n)*32)%cfg.records;
 const records=Array.from({length:Math.min(32,cfg.records-start)},(_,j)=>doc(start+j));
 const began=performance.now();let task;
 try{const r=await api.batchWithHTTPInfo({indexName:'docs',batchWriteParams:{requests:records.map(body=>({action:'addObject',body}))}});task=r.data.taskID;result.acks.push({worker:n,start,count:records.length,taskID:task,elapsedMs:performance.now()-began});}
 catch(e){result.errors.push({worker:n,start,elapsedMs:performance.now()-began,name:e.name,status:e.status,message:e.message});}
 flush();if(task!==undefined){try{await api.waitForTask({indexName:'docs',taskID:task});}catch(e){result.errors.push({worker:n,phase:'publication',name:e.name,status:e.status,message:e.message});flush();}}
 if(turn>=100000)throw Error('bounded overwrite workload exhausted');
}}
if(cfg.mode==='seed'){
 const api=sharedClient;let start=0;
 function activeBytes(){return Number(execFileSync('docker',['exec',cfg.container,'python3','-c',"import json,pathlib,sys;f=pathlib.Path(sys.argv[1]);m=json.loads((f/'meta.json').read_text());ids={s['segment_id'].replace('-','') for s in m['segments']};print(sum(p.stat().st_size for p in f.iterdir() if p.is_file() and p.name.split('.')[0] in ids))",cfg.containerIndexDir],{encoding:'utf8',timeout:10000}).trim());}
 do{const records=Array.from({length:32},(_,j)=>doc(start+j));const began=performance.now();let task;
 try{const r=await api.batchWithHTTPInfo({indexName:'docs',batchWriteParams:{requests:records.map(body=>({action:'addObject',body}))}});task=r.data.taskID;result.acks.push({start,count:32,taskID:task,elapsedMs:performance.now()-began});}catch(e){result.errors.push({start,name:e.name,status:e.status,message:e.message});}
 flush();if(task!==undefined)await api.waitForTask({indexName:'docs',taskID:task});start+=32;result.records=start;result.activeBytes=cfg.container?activeBytes():null;flush();
 if(start%1024===0)console.log(JSON.stringify({seeded:start,activeBytes:result.activeBytes,errors:result.errors.length}));
 if(result.errors.length||start>=1000000)break;
 }while(cfg.targetBytes ? result.activeBytes<cfg.targetBytes : start<cfg.records);
}
else if(cfg.mode==='overwrite'){await Promise.all(Array.from({length:cfg.workers},(_,n)=>worker(n)));}
else if(cfg.mode==='verify'){const api=sharedClient;const ids=cfg.expectedIDs??Array.from({length:cfg.records},(_,i)=>i);for(let start=0;start<ids.length;start+=16){
 const expected=ids.slice(start,start+16).map(doc);
 const r=await api.getObjects({requests:expected.map(d=>({indexName:'docs',objectID:d.objectID}))});
 r.results.forEach((value,j)=>{const d=expected[j];if(value===null||value.objectID!==d.objectID||value.marker!==d.marker||value.payload!==d.payload)result.wrong.push(d.objectID);result.checked++;});
 if(result.wrong.length)break;
 }
 const count=await api.searchSingleIndex({indexName:'docs',searchParams:{query:'',hitsPerPage:0}});result.recordCount=count.nbHits;
}
flush(true);console.log(JSON.stringify({mode:result.mode,acks:result.acks.length,errors:result.errors.length,frames:result.frames.length,checked:result.checked,wrong:result.wrong.length}));
