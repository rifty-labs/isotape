// What a consumer might prepare once for all its programs: a few helpers and their tables.
globalThis.runtime = (() => {
  const crcTable = new Uint32Array(256).map((_, n) => {
    for (let bit = 0; bit < 8; bit++) n = n & 1 ? 0xedb88320 ^ (n >>> 1) : n >>> 1;
    return n;
  });
  const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  const countries = new Map();
  for (const a of alphabet.slice(0, 26)) {
    for (const b of alphabet.slice(0, 26)) countries.set(a + b, { code: a + b, zone: a.charCodeAt(0) % 5 });
  }

  class Emitter {
    #listeners = new Map();
    on(name, listener) {
      this.#listeners.set(name, [...(this.#listeners.get(name) ?? []), listener]);
      return this;
    }
    emit(name, ...args) {
      for (const listener of this.#listeners.get(name) ?? []) listener(...args);
    }
  }

  const crc32 = (bytes) => {
    let crc = -1;
    for (const byte of bytes) crc = crcTable[(crc ^ byte) & 255] ^ (crc >>> 8);
    return (crc ^ -1) >>> 0;
  };
  const base64 = (bytes) => {
    let text = '';
    for (let i = 0; i < bytes.length; i += 3) {
      const [a, b = 0, c = 0] = bytes.slice(i, i + 3);
      const group = (a << 16) | (b << 8) | c;
      for (let k = 0; k < 4; k++) text += i + k > bytes.length ? '=' : alphabet[(group >> (18 - 6 * k)) & 63];
    }
    return text;
  };
  const log = [];
  const events = new Emitter().on('log', (line) => log.push(line));
  events.emit('log', base64([1, 2, 3]));
  return { crc32, base64, countries, events, log, check: crc32([49, 50, 51, 52, 53, 54, 55, 56, 57]) };
})();
