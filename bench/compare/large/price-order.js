var Discount;
(function (Discount) {
    Discount[Discount["None"] = 0] = "None";
    Discount[Discount["Many"] = 10] = "Many";
})(Discount || (Discount = {}));
const rates = { food: 0.07, book: 0.07, other: 0.19 };
export default function priceOrder(order) {
    const lines = order.items
        .filter((item) => item.quantity > 0)
        .map((item) => {
        const net = item.price * item.quantity;
        const discount = (item.quantity >= 10 ? Discount.Many : Discount.None) / 100;
        const cents = Math.round(net * (1 - discount) * (1 + (rates[item.kind] ?? rates.other)));
        return { sku: item.sku.trim().toUpperCase(), cents };
    })
        .sort((a, b) => b.cents - a.cents || a.sku.localeCompare(b.sku));
    const total = lines.reduce((sum, line) => sum + line.cents, 0);
    if (!/^[A-Z]{2}$/.test(order.country))
        throw new Error(`unknown country ${order.country}`);
    return {
        id: order.id,
        total,
        top: lines.slice(0, 3),
        text: `${lines.length} items, ${(total / 100).toFixed(2)} EUR, to ${order.country}`,
    };
}
