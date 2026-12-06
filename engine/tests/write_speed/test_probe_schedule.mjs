import assert from 'node:assert/strict';
import {observeEverySecond} from './probe_schedule.mjs';
let releaseFirst;const first=new Promise(r=>{releaseFirst=r}),stop={value:false},started=[];
await observeEverySecond(async n=>{started.push(n);if(n===0)await first;else{assert.deepEqual(started,[0,1]);stop.value=true;releaseFirst();}},stop);
assert.deepEqual(started,[0,1]);console.log('PASS second scheduled probe begins while first is deliberately held; all settle before cleanup.');
