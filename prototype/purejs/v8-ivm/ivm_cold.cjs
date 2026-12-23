'use strict';
const ivm = require('isolated-vm');
const iso = new ivm.Isolate({ memoryLimit: 128 });
const ctx = iso.createContextSync();
const val = ctx.evalSync('1 + 1');
if (val !== 2) process.exit(1);
ctx.release();
iso.dispose();
if (process.argv.includes('--hwm')) {
  const fs = require('fs');
  const status = fs.readFileSync('/proc/self/status', 'utf8');
  const m = status.match(/^VmHWM:\s+(\d+)/m);
  const hwm_mib = m ? Number(m[1]) / 1024 : 0;
  process.stdout.write(JSON.stringify({ val, hwm_mib }) + '\n');
}
