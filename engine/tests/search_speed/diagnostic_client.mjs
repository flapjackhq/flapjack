// The installed SDK expresses all three durations in milliseconds.
export function diagnosticClient(algoliasearch,app,key,hosts){return algoliasearch(app,key,{hosts,timeouts:{connect:300000,read:300000,write:300000}});}
