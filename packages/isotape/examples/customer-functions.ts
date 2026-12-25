import { ErrorForGuest, Isotape } from 'isotape';

const isotape = new Isotape();
const prices = new Map([['tea', 4], ['coffee', 6]]);

// A customer wrote this.
const customerCode = `
  export default async (order, host) => {
    const price = await host.getPrice(order.item);
    return price * order.quantity;
  }
`;

export async function priceOrder(customerId: string, order: { item: string; quantity: number }) {
  const result = await isotape.run({
    tenant: customerId,
    code: customerCode,
    input: order,
    host: {
      getPrice: async (item) => {
        // The program chose this argument. Check it like an HTTP request.
        const price = typeof item === 'string' ? prices.get(item) : undefined;
        if (price === undefined) throw new ErrorForGuest('no such item');
        return price;
      },
    },
    limits: { cpuMs: 50, wallMs: 2_000 },
    signal: AbortSignal.timeout(5_000), // Also covers waiting for a free place, which no limit counts.
  });

  switch (result.status) {
    case 'ok': // The program chose this value too.
      if (!Number.isFinite(result.value)) return { http: 422, body: 'expected a number' };
      return { http: 200, body: result.value };
    case 'error': // It threw, or did not compile. If a function of ours failed too, look there first.
      if (result.hostErrors.length > 0) return { http: 500, body: 'something failed on our side' };
      return { http: 422, body: result.error.message };
    case 'limit': // 'memory', 'cpu', 'wall', 'value' or 'process-memory'
      if (result.limit === 'wall' && result.waitingFor.length > 0)
        return { http: 504, body: 'timed out waiting for us' };
      // The programs in its process held too much together. Only if it was alone there it was this one.
      if (result.limit === 'process-memory' && !result.alone) return { http: 503, body: 'busy' };
      return { http: 422, body: `your function reached its ${result.limit} limit` };
    case 'cancelled': // Our signal: the 5 seconds went by.
      return { http: 503, body: 'busy' };
    case 'lost': // The process ended under the program. It may have called getPrice already.
      return { http: 503, body: 'could not finish' };
  }
}
