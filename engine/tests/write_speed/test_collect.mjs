import assert from 'node:assert/strict';
import {collect} from './collect.mjs';
import {violations} from './metrics.mjs';
const a={},b={};await collect(a,async()=>assert.deepEqual([null],[{objectID:'acknowledged'}]));assert.equal(a.assertion_error.error,'AssertionError');assert.match(a.assertion_error.message,/acknowledged/);let ran=false;await collect(b,async()=>{ran=true});assert.equal(ran,true);assert.equal(b.assertion_error,undefined);console.log('PASS a full assertion is retained and the next row still executes.');

assert.ok(violations([{name:'copy-settings',samples:[],acknowledged_missing:1,assertion_error:a.assertion_error}]).some(message=>message.includes('published probe missing')));

const {check}=await import('./collect.mjs');
const mixed={name:'copy-settings',samples:[],acknowledged_missing:1};let sourceChecked=false;
await check(mixed,'copy destination',async()=>assert.equal(1,0));
await check(mixed,'copy source',async()=>{sourceChecked=true;assert.equal(1,0)});
assert.equal(sourceChecked,true);assert.equal(mixed.effect_failures.length,2);
const {rowFailures}=await import('./metrics.mjs');
assert.deepEqual(rowFailures([mixed])['copy-settings'],['published probe missing','copy destination','copy source']);
const {publishedProbes}=await import('./collect.mjs');
const published={taskID:1,task_response:{status:'published'}},pendingTask={taskID:2,task_response:{status:'notPublished'}},failedObservation={taskID:3};
assert.deepEqual(publishedProbes([published,pendingTask,failedObservation]),[published],'never read a probe whose publication was not observed');
