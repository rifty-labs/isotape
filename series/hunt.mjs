// THROWAWAY. One side of one pair: <checkout> <queue|big|console> <number>. Its worker is in target/release.
import assert from 'node:assert/strict';
import {mkdtemp,rm} from 'node:fs/promises';
import {tmpdir,loadavg} from 'node:os';
import {join,resolve} from 'node:path';
import {performance as p} from 'node:perf_hooks';
const [tree,which,series]=process.argv.slice(2);
const {Isotape}=await import(resolve(tree,'packages/isotape/src/index.ts'));
const limits={heapMiB:256,wallMs:120000,cpuMs:60000,buffersMiB:384,valueBytes:384<<20,outputBytes:4<<20};
const batch=which==='warm'?7:which==='file'?7:which==='queue'?5:17;
const warm=which==='queue'?1:which==='file'||which==='warm'?2:5;
const times=[];
const begin=()=>({cpu:process.threadCpuUsage(),time:p.now()});
const end=start=>{const ms=p.now()-start.time;const {user,system}=process.threadCpuUsage(start.cpu);return {ms,cpu:(user+system)/1e3}};
async function queue(){
 const count=128;
 const pool=new Isotape({maxRuns:count+1,maxProcesses:9,maxRunsPerTenant:1,placement:'shared-process'});
 const gate=Promise.withResolvers(),held=Promise.withResolvers();let seen=0;
 const waits=Array.from({length:count},(_,i)=>pool.run({tenant:String(i),code:'export default (_,h)=>h.wait()',host:{wait:()=>{if(++seen===count)held.resolve();return gate.promise}},limits:{wallMs:120000}}));
 try {
  await Promise.race([held.promise,Promise.all(waits)]);assert.equal(seen,count);
  const start=begin();
  const jobs=Array.from({length:4096},(_,i)=>pool.run({tenant:String(i%count),code:'export default 11'}));
  const admission=end(start);
  const result=await pool.run({tenant:'free',code:'export default 42'});
  const observed=end(start);assert.equal(result.value,42);
  await pool.close({cancelRuns:true});gate.resolve(42);
  const results=await Promise.all(jobs);assert.ok(results.every(r=>r.status==='cancelled'));
  await Promise.all(waits);return {...observed,admission:admission.ms};
 }finally{gate.resolve(42);await pool.close({cancelRuns:true});}
}
if(which==='queue'){
 for(let i=-warm;i<batch;i++){const time=await queue();if(i>=0)times.push(time)}
}else{
 const dir=await mkdtemp(join(tmpdir(),'probe-'));
 const pool=new Isotape({maxProcesses:1,keepReady:'nothing',...(which==='warm'?{cacheDirectory:dir}:{})});
 const request={trustedCode:"globalThis.all = Array.from({ length: 750000 }, (_, i) => i + 0.5); console.log('ready');",limits:{heapMiB:256,wallMs:60000,cpuMs:60000}};
 try{
  if(which==='warm'){
    (await pool.prepare(request)).release();
    for(let i=-warm;i<batch;i++){
      const start=begin();
      const envs=await Promise.all(Array.from({length:32},()=>pool.prepare(request)));
      const time=end(start);if(i>=0)times.push(time);
      assert.equal(new Set(envs.map(e=>e.output)).size,32);
      const kept=envs.pop(); for(const e of envs)e.release();
      const r=await pool.run({tenant:'a',environment:kept,code:'export default all[17]'});kept.release();assert.equal(r.value,17.5);
    }
  }else{
    const spec={tenant:'a',limits};let expected,stdout='';
    if(which==='big'){
      spec.input=Array.from({length:40000},(_,i)=>(1n<<60n)+BigInt(i));spec.code='export default a=>a[a.length-1]';expected=spec.input.at(-1);
    }else if(which==='file'){
      spec.input=Array.from({length:4096},(_,i)=>new Uint8Array(65536).fill(i%251));spec.code='export default a=>a.reduce((s,b)=>s+b[0]+b[65535],0)';expected=spec.input.reduce((s,b)=>s+2*b[0],0);
    }else if(which==='console'){
      const line="Error: order unavailable\n    at processOrder (/srv/orders.js:220:17)\n    at handler (/srv/handler.js:65:12)\n";
      spec.code='const s='+JSON.stringify(line)+'.repeat(80); for(let i=0;i<100;i++)console.log([s]);export default 42'; expected=42;
      stdout=("[ '"+line.repeat(80).replaceAll("\n","\\n")+"' ]\n").repeat(100);
    }else throw Error(which);
    for(let i=-warm;i<batch;i++){
      const start=begin();const run=pool.run(spec);const send=end(start);
      const r=await run;const time=end(start);assert.equal(r.status,'ok',JSON.stringify(r.error));assert.equal(r.value,expected);assert.equal(r.output.stdout,stdout);
      if(i>=0)times.push({...time,send:send.ms});
    }
  }
 } finally {await pool.close({cancelRuns:true});await rm(dir,{recursive:true,force:true})}
}
const median=key=>times.map(t=>t[key]).sort((a,b)=>a-b)[batch>>1];
console.log(JSON.stringify({which,tree,series,load:loadavg()[0],n:batch,ms:median('ms'),cpu:median('cpu'),send:median('send'),admission:median('admission'),times}));
