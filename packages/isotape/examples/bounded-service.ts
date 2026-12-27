// node packages/isotape/examples/bounded-service.ts
import { addAbortListener } from 'node:events';
import { ErrorForGuest, type HostContext, Isotape, type RunResult } from 'isotape';

type Budget = { count: number; bytes: number };
type Answer = RunResult | { status: 'BAD_BODY' | 'CUSTOMER_BUSY' | 'SERVICE_BUSY' | 'cancelled' };

// Check and take both places before yielding. Each 'using' below gives both back once.
function budget(perCustomer: Budget, total: Budget) {
  const customers = new Map<string, Budget>();
  const all = { count: 0, bytes: 0 };
  return (tenant: string, bytes: number) => {
    const own = customers.get(tenant) ?? { count: 0, bytes: 0 };
    if (own.count >= perCustomer.count || own.bytes + bytes > perCustomer.bytes) return 'CUSTOMER_BUSY';
    if (all.count >= total.count || all.bytes + bytes > total.bytes) return 'SERVICE_BUSY';
    customers.set(tenant, own);
    own.count++;
    all.count++;
    own.bytes += bytes;
    all.bytes += bytes;
    return {
      [Symbol.dispose]() {
        if (--own.count === 0) customers.delete(tenant);
        all.count--;
        own.bytes -= bytes;
        all.bytes -= bytes;
      },
    };
  };
}

const KiB = 1024;

// One service per replica. Count the whole UTF-8 JSON request, including source and input.
// These are payload budgets. Leave room for the transport, decoded values, workers and results too.
export function service(isotape: Isotape, save: (text: string, context: HostContext) => Promise<void>) {
  const requestPlace = budget({ count: 2, bytes: 96 * KiB }, { count: 4, bytes: 160 * KiB });
  const writePlace = budget({ count: 1, bytes: 4 * KiB }, { count: 2, bytes: 8 * KiB });

  function hostForRun() {
    let calls = 0;
    return {
      async save(text: unknown, context: HostContext) {
        if (++calls > 8) throw new ErrorForGuest('At most eight writes per run', { code: 'WRITE_LIMIT' });
        const bytes = typeof text === 'string' ? Buffer.byteLength(text) : 0;
        if (typeof text !== 'string' || bytes > 4 * KiB) {
          throw new ErrorForGuest('Send a string of at most 4 KiB', { code: 'BAD_WRITE' });
        }
        const place = writePlace(context.tenant, bytes);
        if (typeof place === 'string') throw new ErrorForGuest('Try later', { code: place });
        using write = place;
        // Pass on context.signal. Even if the run ends, keep the place until the write really ends.
        await save(text, context);
      },
    };
  }

  // Take tenant from authentication. Pass the untouched streaming request, before any body parser.
  // Map CUSTOMER_BUSY to HTTP 429 and SERVICE_BUSY to 503. Keep RunResult (including host errors) private.
  return async (tenant: string, request: Request): Promise<Answer> => {
    const reader = request.body?.getReader();
    if (!reader) return { status: 'BAD_BODY' };
    const stop = () => { void reader.cancel().catch(() => {}); }; // The stream may already have failed.
    try {
      if (request.signal.aborted) return { status: 'cancelled' };
      const length = request.headers.get('content-length');
      if (!length || !/^\d+$/.test(length)) return { status: 'BAD_BODY' };
      const size = Number(length);
      if (size === 0 || size > 64 * KiB) return { status: 'BAD_BODY' };
      const place = requestPlace(tenant, size);
      if (typeof place === 'string') return { status: place };
      using reservation = place;
      // Dispose of the timer with the request, even when it finishes well before the deadline.
      const deadline = new AbortController();
      using timer = setTimeout(() => deadline.abort(), 30_000);
      const signal = AbortSignal.any([request.signal, deadline.signal]);
      using onAbort = addAbortListener(signal, stop);

      // Never trust Content-Length. Check each chunk before copying it into one fixed buffer.
      const bytes = new Uint8Array(size);
      let used = 0;
      let body;
      try {
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          if (value.byteLength > size - used) return { status: 'BAD_BODY' };
          bytes.set(value, used);
          used += value.byteLength;
        }
        if (signal.aborted) return { status: 'cancelled' };
        if (used !== size) return { status: 'BAD_BODY' };
        body = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(bytes));
      } catch {
        return { status: signal.aborted ? 'cancelled' : 'BAD_BODY' };
      }
      if (typeof body?.code !== 'string' || typeof body.input !== 'string') return { status: 'BAD_BODY' };

      // Await inside the reservation. The same deadline covers reading, waiting for a place and running.
      return await isotape.run({
        tenant, code: body.code, input: body.input, signal, host: hostForRun(),
        limits: { hostCalls: 2, valueBytes: 64 * KiB, outputBytes: 0 },
      });
    } finally {
      stop(); // Also discard refused bodies without waiting for the sender.
    }
  };
}

if (import.meta.main) {
  await using isotape = new Isotape({ maxRuns: 2, maxRunsPerTenant: 1 });
  const handle = service(isotape, async (text, { tenant, signal }) => {
    signal.throwIfAborted();
    // A pipe can still be writing after console.log returns.
    await new Promise<void>((resolve, reject) => {
      process.stdout.write(`${tenant} ${text}\n`, error => error ? reject(error) : resolve());
    });
  });
  const body = JSON.stringify({ code: 'export default (x, host) => host.save(x)', input: 'hello' });
  const request = new Request('https://example.org/run', {
    method: 'POST', body, headers: { 'content-length': String(Buffer.byteLength(body)) },
  });
  console.log((await handle('customer-1', request)).status);
}
