// The harness's part inside a worker of Node.
const { parentPort, workerData } = require("node:worker_threads");

const { program, input, host } = workerData;
const answers = [];
parentPort.on("message", ({ answer, value }) => answers[answer](value));
const call = (name) => (value) =>
  new Promise((resolve) => {
    parentPort.postMessage({ call: answers.push(resolve) - 1, name, with: value });
  });
parentPort.postMessage({ started: true });
(async () => {
  try {
    const value = await (0, eval)(`(${program})`)(input, Object.fromEntries(host.map((name) => [name, call(name)])));
    parentPort.postMessage({ value });
  } catch (error) {
    parentPort.postMessage({ failed: String(error) });
  }
})();
