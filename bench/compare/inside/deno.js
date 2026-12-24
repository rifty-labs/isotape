// The harness's part inside a Deno process: takes one program from stdin, a line of JSON and maybe bytes after it, and
// answers in lines of JSON. The program could write such lines itself; it can only spoil its own result.
const reader = Deno.stdin.readable.getReader();
let rest = new Uint8Array();

async function more() {
  const { done, value } = await reader.read();
  if (done) Deno.exit(1);
  return value;
}

async function line() {
  let end;
  while ((end = rest.indexOf(10)) < 0) {
    const chunk = await more();
    const joined = new Uint8Array(rest.length + chunk.length);
    joined.set(rest);
    joined.set(chunk, rest.length);
    rest = joined;
  }
  const text = new TextDecoder().decode(rest.subarray(0, end));
  rest = rest.subarray(end + 1);
  return JSON.parse(text);
}

const encoder = new TextEncoder();
const say = (message) => {
  let bytes = encoder.encode(`${JSON.stringify(message)}\n`);
  while (bytes.length > 0) bytes = bytes.subarray(Deno.stdout.writeSync(bytes));
};

const { program, host, bytes, input } = await line();
let given = input;
if (bytes !== undefined) {
  given = new Uint8Array(bytes);
  given.set(rest);
  for (let at = rest.length; at < bytes; ) {
    const chunk = await more();
    given.set(chunk, at);
    at += chunk.length;
  }
  rest = new Uint8Array();
}

const answers = [];
const call = (name) => (value) =>
  new Promise((resolve) => {
    say({ call: answers.push(resolve) - 1, name, with: value });
  });
if (host.length > 0) {
  (async () => {
    for (;;) {
      const { answer, value } = await line();
      answers[answer](value);
    }
  })();
}
say({ started: true });
try {
  const value = await (0, eval)(`(${program})`)(given, Object.fromEntries(host.map((name) => [name, call(name)])));
  say({ value });
} catch (error) {
  say({ failed: String(error) });
}
Deno.exit(0);
