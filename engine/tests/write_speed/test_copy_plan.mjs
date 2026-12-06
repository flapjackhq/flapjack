import assert from 'node:assert/strict';
import {copyPlan} from './copy_plan.mjs';
// Current-main real run: 10 of16 complete COPY/recovery windows were clean.
// One-sided99% exact binomial upper bound on a clean window (iid assumption).
const upperCleanProbability=0.8749410302135737;
assert.ok(upperCleanProbability**copyPlan.minWindows<.001,'known-broken COPY must read clean less than once per1000 nights under the conservative measured model');
assert.ok(copyPlan.minAcknowledged>=2*copyPlan.minWindows);
assert.ok(copyPlan.maxWindows>copyPlan.minWindows);
console.log('PASS repeated COPY plan: conservative clean-night bound',upperCleanProbability**copyPlan.minWindows);
