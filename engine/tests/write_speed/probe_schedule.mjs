// Keep offered traffic at one request per second even while an earlier one waits.
export async function observeEverySecond(launch,stop){
 let tick=performance.now(),sequence=0;const pending=[];
 while(!stop.value){pending.push(Promise.resolve().then(()=>launch(sequence++)));tick+=1000;await new Promise(r=>setTimeout(r,Math.max(0,tick-performance.now())));}
 await Promise.all(pending);
}
