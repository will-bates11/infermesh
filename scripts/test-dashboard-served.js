#!/usr/bin/env node
// Tests for the console's "where did this reply run" tag.
//
// The tag names a node next to a reply, so a wrong one is worse than none: it
// tells the reader a request went somewhere it did not. These tests pin the
// rule that it is read from the routing log and left off whenever that log
// cannot single out the reply.
//
// The function lives inside the console's script, which only runs in a
// browser, so it is lifted out by name and evaluated on its own.
//
//   node scripts/test-dashboard-served.js

'use strict';

const fs = require('fs');
const path = require('path');

const src = fs.readFileSync(
  path.join(__dirname, '../crates/infermesh-cli/src/handlers/dashboard/app.js'), 'utf8'
).replace(/\r\n/g, '\n');

const start = src.indexOf('  function servedBy(');
const end = src.indexOf('\n  }\n', start);
if (start < 0 || end < 0) {
  console.error('servedBy not found in app.js');
  process.exit(1);
}
const body = src.slice(start, end + 4);

// `models` stands in for the page's model list.
function servedBy(models, model, before, status) {
  return new Function('allModels', body + '\nreturn servedBy;')(models)(model, before, status);
}

const LOCAL = [{ model: 'a', peer: 'local', local: true }];
// The status names one peer per model even when two hold it.
const MESH = [{ model: 'a', peer: 'gpu-box', local: false }];
const route = (peer, extra) => Object.assign({ model: 'a', peer: peer, ok: true }, extra);

let passed = 0;
const failures = [];
function eq(name, got, want) {
  if (got === want) passed++;
  else failures.push(name + '\n    got ' + JSON.stringify(got) + ', want ' + JSON.stringify(want));
}

eq('names the peer in the route record, not the one in the model list',
  servedBy(MESH, 'a', 4, { total_mesh_requests: 5, recent_routes: [route('workstation'), route('gpu-box')] }),
  'via workstation');
eq('a local model with nothing routed ran here',
  servedBy(LOCAL, 'a', 4, { total_mesh_requests: 4, recent_routes: [] }), 'this node');
eq('a local model that fell back to the mesh names the peer',
  servedBy(LOCAL, 'a', 4, { total_mesh_requests: 5, recent_routes: [route('gpu-box')] }), 'via gpu-box');
eq('nothing routed and no local copy says nothing',
  servedBy(MESH, 'a', 4, { total_mesh_requests: 4, recent_routes: [route('gpu-box')] }), '');
eq('two requests routed since sending says nothing',
  servedBy(MESH, 'a', 4, { total_mesh_requests: 6, recent_routes: [route('gpu-box'), route('workstation')] }), '');
eq('a newest record for another model says nothing',
  servedBy(MESH, 'a', 4, { total_mesh_requests: 5, recent_routes: [route('gpu-box', { model: 'b' })] }), '');
eq('a failed route says nothing',
  servedBy(MESH, 'a', 4, { total_mesh_requests: 5, recent_routes: [route('gpu-box', { ok: false })] }), '');
eq('no count taken when sending says nothing',
  servedBy(LOCAL, 'a', null, { total_mesh_requests: 5, recent_routes: [route('gpu-box')] }), '');
eq('no status says nothing', servedBy(LOCAL, 'a', 4, null), '');
eq('a status without the count says nothing',
  servedBy(MESH, 'a', 4, { recent_routes: [route('gpu-box')] }), '');
eq('a status without a routing log says nothing',
  servedBy(MESH, 'a', 4, { total_mesh_requests: 5 }), '');
eq('a record with a peer that is not text says nothing',
  servedBy(MESH, 'a', 4, { total_mesh_requests: 5, recent_routes: [route({ name: 'x' })] }), '');
eq('a record with an empty peer says nothing',
  servedBy(MESH, 'a', 4, { total_mesh_requests: 5, recent_routes: [route('')] }), '');

if (failures.length) {
  console.error(failures.length + ' failed, ' + passed + ' passed\n');
  failures.forEach(f => console.error('  FAIL ' + f));
  process.exit(1);
}
console.log(passed + ' passed');
