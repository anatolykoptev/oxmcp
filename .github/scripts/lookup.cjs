const lines = require('node:readline').createInterface({input:process.stdin})
lines.on('line', line => {
  const {id, method, params} = JSON.parse(line)
  if (id == null) return
  let result
  if (method === 'initialize') result = {protocolVersion: params.protocolVersion, capabilities: {tools: {}}, serverInfo:{name:'fixture', version:'1.0'}}
  else if (method === 'tools/list') result = {tools:[{name:'lookup', description:'Return arguments', inputSchema:{type:'object'}}]}
  else if (method === 'tools/call') result = {structuredContent:params.arguments, content:[{type:'text',text:JSON.stringify(params.arguments)}]}
  else if (method === 'ping') result = {}
  else { process.stdout.write(JSON.stringify({jsonrpc:'2.0',id,error:{code:-32601,message:'Method not found'}})+'\n'); return }
  process.stdout.write(JSON.stringify({jsonrpc:'2.0',id,result})+'\n')
})
