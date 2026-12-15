import http from 'node:http';
import {AsyncLocalStorage} from 'node:async_hooks';
// Timestamp before the SDK's response callback. Bodies and credentials are never logged.
export function meter({now=()=>performance.now(),wait=ms=>new Promise(r=>setTimeout(r,ms))}={}){
 const context=new AsyncLocalStorage(),original=http.request,events=[];
 http.request=function(...args){const req=original.apply(this,args),wire=context.getStore(),start=now();if(wire)req.prependOnceListener('response',r=>{const event={method:req.method,path:req.path.split('?')[0],status:r.statusCode,header_ms:now()-start,retry_after:r.headers['retry-after']||null,write_ambiguous:r.headers['x-flapjack-write-ambiguous']||null};wire.push(event);events.push(event);});return req;};
 return{events,restore:()=>{http.request=original;},measure:async fn=>{
  const wire=[],start=now();let reply,error,sdkDeadline;
  try{reply=await context.run(wire,fn);}catch(e){
   error={error:e.name,message:String(e.message),status:e.status||0};
   if(!wire.length&&Array.isArray(e.stackTrace)&&e.stackTrace.some(frame=>frame.response?.isTimedOut===true&&frame.request?.connectTimeout===2000))sdkDeadline=2000;
  }
  const clientElapsed=now()-start;
  // Node's timer can signal just before the nominal deadline. Keep that exact
  // client duration, then finish the full observation instead of adding epsilon.
  if(sdkDeadline)while(now()-start<sdkDeadline)await wait(sdkDeadline-(now()-start));
  const event=wire.at(-1),end=now();return{start_ms:start,end_ms:end,elapsed_ms:end-start,client_elapsed_ms:clientElapsed,...(sdkDeadline?{sdk_deadline_ms:sdkDeadline}:{}),header_ms:event?.header_ms??null,retry_after:event?.retry_after??null,write_ambiguous:event?.write_ambiguous??null,wire,reply,...error,status:event?.status??(error?.status||null)};
 }};
}
