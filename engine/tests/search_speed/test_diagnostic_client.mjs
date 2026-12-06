import assert from 'node:assert/strict';
import http from 'node:http';
import {createRequire} from 'node:module';
import {diagnosticClient} from './diagnostic_client.mjs';
const {algoliasearch}=createRequire(new URL('../large_ha_nightly/sdk/package.json',import.meta.url))('algoliasearch');
const server=http.createServer((req,res)=>{setTimeout(()=>{res.writeHead(200,{'content-type':'application/json'});res.end('{"hits":[],"nbHits":0}');},400);});
await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));const client=diagnosticClient(algoliasearch,'owned','test-not-a-secret',[{url:'127.0.0.1:'+server.address().port,protocol:'http',accept:'readWrite'}]);
try{const result=await client.searchSingleIndex({indexName:'owned',searchParams:{query:'units'}});assert.equal(result.nbHits,0,'diagnostic observation must survive400ms header wait');assert.equal(client.transporter.timeouts.connect,300000,'the installed SDK must receive300seconds as milliseconds');console.log('PASS installed SDK diagnostic timer units and delayed real response');}finally{await client.destroy?.();server.closeAllConnections();await new Promise(resolve=>server.close(resolve));}
