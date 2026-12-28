/** What the program that does real work with TypeScript turns into JavaScript: `../scenarios/price-order.js` as somebody would write it in TypeScript. */
type Kind = "food" | "book" | "other";

interface Item {
  readonly sku: string;
  readonly kind: Kind;
  readonly price: number;
  readonly quantity: number;
}

interface Order {
  readonly id: string;
  readonly country: string;
  readonly items: readonly Item[];
}

interface Line {
  readonly sku: string;
  readonly cents: number;
}

enum Discount {
  None = 0,
  Many = 10,
}

const rates: Partial<Record<Kind, number>> & { readonly other: number } = { food: 0.07, book: 0.07, other: 0.19 };

export default function priceOrder(order: Order): { id: string; total: number; top: Line[]; text: string } {
  const lines: Line[] = order.items
    .filter((item) => item.quantity > 0)
    .map((item): Line => {
      const net = item.price * item.quantity;
      const discount = (item.quantity >= 10 ? Discount.Many : Discount.None) / 100;
      const cents = Math.round(net * (1 - discount) * (1 + (rates[item.kind] ?? rates.other)));
      return { sku: item.sku.trim().toUpperCase(), cents };
    })
    .sort((a, b) => b.cents - a.cents || a.sku.localeCompare(b.sku));
  const total = lines.reduce<number>((sum, line) => sum + line.cents, 0);
  if (!/^[A-Z]{2}$/.test(order.country)) throw new Error(`unknown country ${order.country}`);
  return {
    id: order.id,
    total,
    top: lines.slice(0, 3),
    text: `${lines.length} items, ${(total / 100).toFixed(2)} EUR, to ${order.country}`,
  } satisfies { id: string; total: number; top: Line[]; text: string };
}
