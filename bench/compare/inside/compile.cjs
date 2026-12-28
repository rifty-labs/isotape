// The harness's part inside a worker that runs trusted code once, and gives what V8 has compiled of it by then.
const { parentPort, workerData } = require("node:worker_threads");
const { Script } = require("node:vm");

const script = new Script(workerData);
script.runInThisContext();
parentPort.postMessage(script.createCachedData());
