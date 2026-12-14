// node --test tools/chat-resume.test.cjs
const test = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const fs = require('node:fs');
const source = fs.readFileSync(require.resolve('../apps/sixm-server/resources/chat/ui/chat.js'), 'utf8');
test('a suspended draft keeps its code-point warning, a new edit does not', () => {
  const nodes = {}, events = {};
  const document = { getElementById(id) {
    return nodes[id] ??= {
      dataset:{codepoints:'200'}, addEventListener(){}, replaceChildren(){},
      focus(){}, setSelectionRange(){}
    };
  }};
  vm.runInNewContext(source, {document, window:{addEventListener(k,f){events[k]=f;}}});
  const show = (open,session,edit) => events.message({data:{type:'sixm-server-chat',open,session,edit}});
  show(true,1,1);
  const text = 'a'.repeat(200) + String.fromCodePoint(0x1f600);
  nodes.line.value = text;
  nodes.line.oninput({});
  const warning = nodes['chat-status'].textContent;
  assert.match(warning,/200/);
  show(false,1,1);
  show(true,2,1);
  assert.equal(nodes.line.value,text);
  assert.equal(nodes['chat-status'].textContent,warning);
  show(true,3,2);
  assert.equal(nodes.line.value,'');
  assert.equal(nodes['chat-status'].textContent,'');
});

test('a previous Tab answer cannot replace a same-text Tab in a fresh edit', async () => {
  const nodes = {}, events = {}, requests = [];
  const document = { getElementById(id) {
    return nodes[id] ??= {
      dataset:{codepoints:'200'}, addEventListener(){}, replaceChildren(){},
      focus(){}, setSelectionRange(){}
    };
  }};
  const context = vm.createContext({document, window:{addEventListener(k,f){events[k]=f;}},
    fetch(_, options) {
      return new Promise(resolve => requests.push({resolve, ...JSON.parse(options.body)}));
    }
  });
  vm.runInContext(source, context);
  const show = (open,session,edit) => events.message({data:{
    type:'sixm-server-chat',open,session,edit,initial:'/w Al'
  }});
  show(true,1,1);
  const old = vm.runInContext('complete()', context);
  show(false,1,1);
  show(true,2,2);
  const current = vm.runInContext('complete()', context);
  requests[0].resolve({json:()=>({ok:true,text:'/w #1 '})});
  await old;
  assert.equal(nodes.line.value,'/w Al');
  assert.equal(requests[1].step,0);
  assert.equal(requests[1].session,2);
  requests[1].resolve({json:()=>({ok:true,text:'/w #2 '})});
  await current;
  assert.equal(nodes.line.value,'/w #2 ');
});
