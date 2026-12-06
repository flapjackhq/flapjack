// Launch logical writes on a fixed clock. Task observation cannot delay later writes.
export async function steadyWrites({intervalMs,durationMs,attempt,observe=async()=>{},now=()=>performance.now(),sleep=ms=>new Promise(r=>setTimeout(r,ms))}){
 const start=now(),end=start+durationMs,samples=[],pending=[];
 async function one(id,scheduled){
  if(now()>=end){samples.push({logical_id:id,attempt:0,scheduled_ms:scheduled,actual_start_ms:null,observed_ms:now(),late_ms:now()-scheduled,not_issued:true});return;}
  let refusedAt=null,last;
  for(let n=0;;n++){
   const began=now(),sample={...await attempt(id,n),logical_id:id,attempt:n,scheduled_ms:scheduled,actual_start_ms:began,late_ms:n===0?Math.max(0,began-scheduled):0};samples.push(sample);last=sample;
   if(sample.status>=200&&sample.status<300&&!sample.error){
    sample.refused_ms=refusedAt===null?0:now()-refusedAt;
    await observe(sample,id);return;
   }
   refusedAt??=began;
   if(now()>=end){sample.refused_ms=now()-refusedAt;sample.refusal_open=true;return;}
   const next=began+1000;if(now()<next)await sleep(Math.min(next,end)-now());
   if(now()>=end){last.refused_ms=now()-refusedAt;last.refusal_open=true;return;}
  }
 }
 for(let id=0;id<durationMs/intervalMs;id++){
  const scheduled=start+id*intervalMs;if(now()<scheduled)await sleep(scheduled-now());
  pending.push(one(id,scheduled));
 }
 if(now()<end)await sleep(end-now());await Promise.all(pending);return samples;
}
