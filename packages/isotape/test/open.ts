import type { TestContext } from "node:test";
import { Isotape, type IsotapeOptions, type Limits, type PreparedEnvironment, type RunOptions, type RunResult } from "isotape";

/** An `Isotape` that ends with the test, and shorter ways to use it. */
export function open(t: TestContext, options?: IsotapeOptions) {
  const isotape = new Isotape(options);
  t.after(() => isotape.close({ cancelRuns: true }));
  const run = (tenant: string, over: Partial<RunOptions> = {}): Promise<RunResult> =>
    isotape.run({ tenant, code: "export default (x) => x", ...over });
  /** A run that takes `wallMs`. */
  const busy = (tenant: string, wallMs: number, over: Partial<RunOptions> = {}) =>
    run(tenant, { code: "for (;;);", limits: { wallMs, cpuMs: wallMs }, ...over });
  /** A run that has begun, and goes on until `end` is called. */
  const held = async (tenant: string, limits: Limits = { wallMs: 20_000 }, signal?: AbortSignal, environment?: PreparedEnvironment) => {
    const [began, end] = [Promise.withResolvers<void>(), Promise.withResolvers<void>()];
    const host = { wait: () => (began.resolve(), end.promise) };
    const over = { ...(signal && { signal }), ...(environment && { environment }) };
    const result = run(tenant, { code: "export default (_, host) => host.wait()", host, limits, ...over });
    await began.promise;
    return { end: end.resolve, result };
  };
  return { isotape, run, busy, held };
}
