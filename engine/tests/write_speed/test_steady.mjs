import assert from 'node:assert/strict';
import {steadyWrites} from './steady.mjs';
let now=0,done=false;const timers=[],calls=[];
const sleep=ms=>new Promise(resolve=>timers.push({at:now+ms,resolve}));
const run=steadyWrites({intervalMs:40000,durationMs:480000,now:()=>now,sleep,
 attempt:async(id,n)=>{calls.push([now,id,n]);return {status:n===0?503:201}},
 observe:async sample=>{await sleep(100000);sample.published_ms=100000;}
}).finally(()=>done=true);
while(!done){for(let n=0;n<20;n++)await Promise.resolve();if(timers.length){timers.sort((a,b)=>a.at-b.at);const next=timers.shift();now=next.at;next.resolve();}else await new Promise(setImmediate);}
const samples=await run;
assert.equal(samples.length,24);assert.equal(calls.filter(c=>c[2]===0).length,12);
assert.deepEqual(calls.slice(0,4),[[0,0,0],[1000,0,1],[40000,1,0],[41000,1,1]]);
assert.equal(samples.find(s=>s.logical_id===1&&s.attempt===0).scheduled_ms,40000);
assert.equal(samples.find(s=>s.logical_id===1&&s.attempt===0).actual_start_ms,40000,'publication of the earlier write must not postpone this one');
assert.equal(samples.find(s=>s.logical_id===0&&s.status===201).refused_ms,1000);
assert.equal(now,541000);
let slowClock=0;
const late=await steadyWrites({intervalMs:10,durationMs:30,now:()=>slowClock,sleep:async ms=>{slowClock+=ms+1500},attempt:async()=>({status:201})});
assert.equal(new Set(late.map(s=>s.logical_id)).size,3,'every scheduled write has a measured or explicit missed-schedule outcome');
assert.ok(late.some(s=>s.late_ms>1000));
console.log('PASS fixed schedule, publication alongside, retained retries/refusal duration, explicit late/missed outcomes.');
let refusedClock=0,refusedDone=false;const refusalTimers=[];
const refusalRun=steadyWrites({intervalMs:1000,durationMs:3000,now:()=>refusedClock,sleep:ms=>new Promise(resolve=>refusalTimers.push({at:refusedClock+ms,resolve})),attempt:async()=>({status:503,wire:[{}]})}).finally(()=>refusedDone=true);
while(!refusedDone){for(let n=0;n<20;n++)await Promise.resolve();if(refusalTimers.length){refusalTimers.sort((a,b)=>a.at-b.at);const next=refusalTimers.shift();refusedClock=next.at;next.resolve();}else await new Promise(setImmediate);}
const refused=await refusalRun;
assert.equal(new Set(refused.map(s=>s.logical_id)).size,3);
assert.equal(Math.max(...refused.map(s=>s.refused_ms||0)),3000,'a refusal lasting the window retains its observed duration');
assert.ok(refused.filter(s=>s.refused_ms>0).every(s=>s.refusal_open===true),'an episode still refused when observation ends is explicitly a lower bound');
