export function summary(values){const a=values.filter(Number.isFinite).sort((a,b)=>a-b);return a.length?{count:a.length,median:(a[Math.floor((a.length-1)/2)]+a[Math.floor(a.length/2)])/2,p95:a[Math.ceil(.95*a.length)-1],max:a.at(-1)}:{count:0,median:null,p95:null,max:null};}
export function measured(s){return Array.isArray(s.wire)&&s.wire.length>0||Number.isFinite(s.elapsed_ms)&&s.elapsed_ms>=2000;}
export function availability(rows,start,end){let last=start,gap=0;for(const r of rows.filter(r=>r.status>=200&&r.status<300&&!r.error).sort((a,b)=>a.end_ms-b.end_ms)){gap=Math.max(gap,r.end_ms-last);last=r.end_ms;}return{attempts:rows.length,failed:rows.filter(r=>!(r.status>=200&&r.status<300&&!r.error)).length,longest_success_gap_ms:Math.max(gap,end-last),last_success_to_end_ms:end-last};}
export function rowFailures(rows){
 const result={};
 for(const row of rows){
  const key=row.name+(['single','steady-40s','steady-10s'].includes(row.name)?'-'+row.size:'');if(key in result)throw Error('duplicate measured row '+key);
  const errors=[];
  if(row.expected_writes!=null&&new Set(row.samples.map(s=>s.logical_id)).size!==row.expected_writes)errors.push('steady schedule incomplete');
  if(row.acknowledged_missing>0)errors.push('published probe missing');
  for(const failure of row.effect_failures||[])errors.push(failure.kind);
  if(row.assertion_error)errors.push('effect assertion');
  for(const [primary,samples] of [[true,row.samples],[false,Object.values(row.probes||{}).flat()]])for(const s of samples){
   if(s.late_ms>1000)errors.push('late '+(s.late_ms/1000).toFixed(3)+'s');
   if(s.not_issued){if(!(s.late_ms>1000))errors.push('not issued');continue;}
   if(!measured(s)){errors.push('unmeasured');continue;}
   if(s.header_ms>2000||s.header_ms==null&&(s.wire?.length||0)===0)errors.push('headers timeout');
   if(!s.wire?.length)continue;
   const success=s.status>=200&&s.status<300&&!s.error;
   if(!success){if(!primary&&s.status===503&&s.retry_after&&String(s.write_ambiguous).trim().toLowerCase()!=='true')continue;errors.push(s.status>=200&&s.status<300?'client error':'refused '+s.status);}
   if(primary&&success&&!Number.isFinite(s.published_ms))errors.push('missing published task');
  }
  result[key]=[...new Set(errors)];
 }
 const small=rows.find(r=>r.name==='single'&&r.size==='SMALL'),large=rows.find(r=>r.name==='single'&&r.size==='LARGE');
 if(small&&large&&summary(large.samples.map(s=>s.published_ms)).median>3*summary(small.samples.map(s=>s.published_ms)).median)result['single-LARGE'].push('publication growth');
 return result;
}
export function violations(rows){return Object.entries(rowFailures(rows)).flatMap(([row,errors])=>errors.map(error=>row+': '+error));}
export const expectedRows=['single-SMALL','single-LARGE','idle-first','batch-1000','clear','settings-no-rebuild','settings-searchable','settings-facets-rebuild','copy-settings','deleteBy-1pct','move-small-onto-large','steady-40s-LARGE','steady-10s-LARGE','steady-40s-NIGHTLY','steady-10s-NIGHTLY'];
export function measurementComplete(rows){
 const keys=Object.keys(rowFailures(rows)).sort();
 return JSON.stringify(keys)===JSON.stringify([...expectedRows].sort())&&rows.every(r=>r.samples.length>0&&[...r.samples,...(r.warmups||[]),...Object.values(r.probes||{}).flat()].every(s=>s.not_issued?Number.isFinite(s.scheduled_ms)&&Number.isFinite(s.observed_ms)&&s.late_ms>1000:measured(s)))&&rows.filter(r=>r.name==='single').every(r=>r.samples.length===50&&r.warmups.length===5)&&rows.filter(r=>r.name.startsWith('steady-')).every(r=>new Set(r.samples.map(s=>s.logical_id)).size===(r.name==='steady-40s'?12:18));
}
