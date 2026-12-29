// The harness's part inside a worker of Node.
const { parentPort, workerData } = require("node:worker_threads");

const { program, input, host, environment } = workerData;
if (environment) {
  const { Script } = require("node:vm");
  const script = new Script(environment.text, { cachedData: environment.cachedData });
  if (script.cachedDataRejected) throw new Error("V8 did not take what it had compiled before");
  script.runInThisContext();
}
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
