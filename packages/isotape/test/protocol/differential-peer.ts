/**
 * The Node end of crates/isotape-protocol/tests/differential.rs. Each message on stdin is the
 * bytes of a value. The answer has the same id. Kind 1: the size of the value, 8 bytes, and the value
 * written again. Kind 2: the name of what is wrong with the bytes.
 */
import { ProtocolError } from "../../src/protocol/errors.ts";
import { cutMessage, FrameReader } from "../../src/protocol/frame.ts";
import { readValue, writeValue } from "../../src/protocol/value.ts";
import { HEADER_BYTES, Reader, Writer } from "../../src/protocol/wire.ts";

const frames = new FrameReader();
const writer = new Writer();

for await (const chunk of process.stdin) {
  const answers: Uint8Array[] = [];
  frames.receive(chunk, () => Infinity, (_kind, id, body) => {
    let kind = 1;
    try {
      const reader = new Reader(body);
      const { value } = readValue(reader, Infinity);
      reader.end();
      writer.begin();
      writeValue(writer, value, () => undefined);
      const again = writer.finish().subarray(HEADER_BYTES);
      writer.begin();
      writer.f64(readValue(new Reader(again), Infinity).size);
      writer.raw(again);
    } catch (error) {
      if (!(error instanceof ProtocolError)) throw error;
      kind = 2;
      writer.begin();
      writer.raw(Buffer.from(error.reason));
    }
    answers.push(...cutMessage(kind, id, writer.finish()).flat());
  });
  if (!process.stdout.write(Buffer.concat(answers))) {
    await new Promise((resolve) => process.stdout.once("drain", resolve));
  }
}
