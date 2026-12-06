import assert from 'node:assert/strict';
import {meter} from './wire.mjs';
import {measured} from './metrics.mjs';
let clock=0,waited=0;
const m=meter({now:()=>clock,wait:async ms=>{waited+=ms;clock+=ms;}});
try{
 const deadline=Object.assign(new Error('owned SDK deadline'),{name:'RetryError',stackTrace:[{request:{connectTimeout:2000},response:{isTimedOut:true}}]});
 const result=await m.measure(async()=>{clock=1999.960825;throw deadline;});
 assert.equal(result.elapsed_ms,2000);assert.equal(result.client_elapsed_ms,1999.960825);assert.equal(result.sdk_deadline_ms,2000);assert.equal(measured(result),true);assert.ok(waited>0);
 clock=0;waited=0;
 const early=await m.measure(async()=>{clock=1;throw Object.assign(new Error('connection refused'),{name:'RetryError',stackTrace:[{request:{connectTimeout:2000},response:{isTimedOut:false}}]});});
 assert.equal(early.elapsed_ms,1);assert.equal(waited,0);assert.equal(measured(early),false);
 console.log('PASS authoritative SDK deadline observes full2s; immediate connection failure remains unmeasured, no epsilon.');
}finally{m.restore();}
