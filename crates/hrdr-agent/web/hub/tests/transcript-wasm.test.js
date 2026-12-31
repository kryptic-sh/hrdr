// @vitest-environment node
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import { initSync, Transcript } from '../wasm/transcript_core.js';

const WASM_PATH = path.join(
  path.dirname(path.dirname(fileURLToPath(import.meta.url))),
  'wasm',
  'transcript_core_bg.wasm'
);
initSync({ module: new WebAssembly.Module(readFileSync(WASM_PATH)) });

function thrown(run) {
  try {
    run();
  } catch (err) {
    return err;
  }
  throw new Error('expected the call to throw');
}

describe('transcript WASM bridge errors', () => {
  it('throws Error objects for invalid event JSON', () => {
    const transcript = new Transcript();
    expect(() => transcript.apply('not json')).toThrow(Error);
    const error = thrown(() => transcript.apply('not json'));
    expect(error).toBeInstanceOf(Error);
    expect(error.name).toBe('Error');
    expect(error.message).toMatch(/^invalid event JSON:/);
  });

  it('throws Error objects for a fractional fallback time', () => {
    const transcript = new Transcript();
    expect(() => transcript.fold('', 1.5)).toThrow(Error);
    const error = thrown(() => transcript.fold('', 1.5));
    expect(error).toBeInstanceOf(Error);
    expect(error.message).toMatch(/safe integer/);
  });

  it('throws Error objects for an out-of-range fallback time', () => {
    const transcript = new Transcript();
    const fallback = 9e15;
    expect(() => transcript.fold('', fallback)).toThrow(Error);
    const error = thrown(() => transcript.fold('', fallback));
    expect(error).toBeInstanceOf(Error);
    expect(error.message).toMatch(/outside jiff's timestamp range/);
  });
});
