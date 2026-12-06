// Keep the exact failed assertion in its row; never turn it into a passing sample.
export async function collect(row,fn,serialize=error=>({error:error.name,message:error.message})){
 try{await fn();}catch(error){row.assertion_error=serialize(error);}
}
// Independent effect checks must all run even when an earlier effect is wrong.
export async function check(row,kind,fn){
 try{await fn();}catch(error){(row.effect_failures??=[]).push({kind,error:error.name,message:error.message});}
}
export function publishedProbes(samples){return samples.filter(sample=>sample.task_response?.status==='published');}
