// Makes the rows of a sales export, reads them back and sums them up: long enough for V8 to
// compile its hot functions.
((rows) => {
  const regions = ["north", "south", "east", "west"];
  let state = 1;
  const random = (below) => {
    state = (Math.imul(state, 1103515245) + 12345) >>> 0;
    return (state >>> 8) % below;
  };
  const write = (row) =>
    row.map((field) => (/[",]/.test(field) ? `"${field.replaceAll('"', '""')}"` : field)).join(",");
  const read = (line) => {
    const fields = [];
    let field = "";
    let quoted = false;
    for (let i = 0; i < line.length; i++) {
      const char = line[i];
      if (quoted) {
        if (char !== '"') field += char;
        else if (line[i + 1] === '"') field += line[++i];
        else quoted = false;
      } else if (char === '"') quoted = true;
      else if (char === ",") {
        fields.push(field);
        field = "";
      } else field += char;
    }
    fields.push(field);
    return fields;
  };
  const tax = (cents, region) => Math.round(cents * (region === "north" ? 0.25 : 0.19));
  const checksum = (text) => {
    let hash = 2166136261;
    for (let i = 0; i < text.length; i++) hash = Math.imul(hash ^ text.charCodeAt(i), 16777619);
    return hash >>> 0;
  };

  const lines = [];
  for (let i = 0; i < rows; i++) {
    const region = regions[random(4)];
    lines.push(write([String(i), region, `Item "${random(50)}", boxed`, String(random(100000))]));
  }
  const items = new Map();
  for (const line of lines) {
    const [, region, name, cents] = read(line);
    const item = items.get(name) ?? { name, count: 0, cents: 0, tax: 0 };
    item.count++;
    item.cents += Number(cents);
    item.tax += tax(Number(cents), region);
    items.set(name, item);
  }
  const best = [...items.values()].sort((a, b) => b.cents - a.cents || (a.name < b.name ? -1 : 1));
  const text = best.map((item) => `${item.name}: ${item.count}, ${item.cents}, ${item.tax}`).join("\n");
  return { items: best.length, best: best[0], checksum: checksum(text + lines.join("\n")) };
})(3000)
