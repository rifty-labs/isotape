// The harness's part inside a worker that runs trusted code once, and gives what V8 has compiled of it by then.
const { parentPort, workerData } = require("node:worker_threads");
const { Script } = require("node:vm");

const { text, used } = workerData;
const script = new Script(text);
script.runInThisContext();
// Node's docs: "These functions are going to be compiled when they are invoked the first time." So first, then the data.
new Script(used).runInThisContext();
parentPort.postMessage(script.createCachedData());
