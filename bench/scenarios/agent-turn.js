export default (files) => {
  const [first, second] = files;
  const isFile = (bytes) => bytes instanceof Uint8Array && bytes.length === 512 * 1024;
  if (files.length !== 2 || !isFile(first) || !isFile(second) || first.buffer === second.buffer) {
    throw new Error('expected two separate 512 KiB files');
  }

  // Fingerprint two headers. Only this turn should see the mark and the new log entries.
  runtime.log.push(runtime.crc32(first.subarray(0, 64)));
  first[0] = 0;
  runtime.log.push(runtime.crc32(second.subarray(0, 64)));
  return JSON.stringify({ log: runtime.log, mark: first[0] });
};
