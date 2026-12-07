// @vitest-environment node
// Cross-checks the Nook's saved index codec against pubky-app's, both ways. Not run by nexus CI: copy it into a
// pubky-app checkout's src/libs/indexer/ and run it there with vitest.
//
//   1. pubky-app writes: `NOOK_FIXTURES_OUT=<dir> npx vitest run src/libs/indexer/crosscheck.test.ts` writes
//      case-<n>.gz (files the app wrote, data and full hashes included) and case-<n>.json (what the app writes back
//      after reading one without a reviver). nexus-nook/tests/app_fixtures.rs reads them from fixtures/app-v6/.
//   2. pubky-app reads: `NOOK_RUST_FILES=<dir>` with files from
//      `NOOK_RUST_FILES_OUT=<dir> cargo test -p nexus-nook --test app_fixtures -- --ignored` decodes every file the
//      Nook wrote and checks the app writes back the same JSON.
import { mkdirSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { gunzipSync } from 'node:zlib';
import { describe, expect, it } from 'vitest';
import type { Entry } from './indexer.types';
import { decodeIndexFile, encodeIndexFile, type IndexFileModel } from './indexFile';
import { int, randomCase, type Rng, seeded } from './merge.generators';

interface Body {
  text: string;
}

const EPOCHS = ['', 'c1700000000000.a1', 'r1700000000000.b2'];
const base64Of = (rng: Rng) => btoa(String.fromCharCode(...Array.from({ length: 32 }, () => int(rng, 0, 255))));

function randomModel(rng: Rng): IndexFileModel<Body> {
  const users = ['alice', 'bob', 'carol'];
  const runs = users.flatMap((author) =>
    randomCase<Body>(rng, { author, homeserver: `hs${int(rng, 1, 2)}`, group: 'posts' }).runs.map((run) => ({
      ...run,
      entries: run.entries.map((entry): Entry<Body> => {
        if (entry.kind === 'tombstone') return entry;
        const hash = rng() < 0.5 ? base64Of(rng) : entry.hash;
        const record = { kind: 'record' as const, path: entry.path, cursor: entry.cursor };
        const withHash = hash === undefined ? record : { ...record, hash };
        return rng() < 0.5 ? withHash : { ...withHash, data: { text: entry.path } };
      }),
    })),
  );
  const parts: Array<() => IndexFileModel['part']> = [
    () => ({ kind: 'delta', gen: int(rng, 1, 99), base: int(rng, 0, 9) }),
    () => ({ kind: 'pack', shards: 8, bucket: int(rng, 0, 7) }),
    () => ({
      kind: 'hot',
      shards: 4,
      folded: [{ writer: `w${int(rng, 0, 9)}`, gen: int(rng, 0, 99) }],
      packs: [{ bucket: int(rng, 0, 3), bytes: int(rng, 0, 9999), authors: int(rng, 0, 9), writtenAt: int(rng, 0, 2 ** 40) }],
      cut: rng() < 0.5 ? [] : [{ homeserver: 'hs2', cursor: BigInt(int(rng, 0, 99)) }],
    }),
  ];
  return {
    part: parts[int(rng, 0, parts.length - 1)](),
    writer: `w${int(rng, 0, 999)}`,
    writtenAt: int(rng, 0, 2 ** 40),
    seed: 'alice',
    hops: int(rng, 0, 3),
    windowDays: int(rng, 0, 60) / 2,
    members: users.map((user, hop) => ({
      user,
      hop,
      homeserver:
        rng() < 0.3 ? null : { homeserver: 'hs1', signedAt: int(rng, 0, 2 ** 52), resolvedAt: int(rng, 0, 2 ** 40) },
    })),
    homeservers: [
      {
        homeserver: 'hs2',
        epoch: EPOCHS[int(rng, 0, EPOCHS.length - 1)],
        highWater: {
          cursor: BigInt(int(rng, 0, 1000)),
          author: 'carol',
          event: rng() < 0.5 ? { type: 'DEL', path: '/pub/x' } : { type: 'PUT', path: '/pub/y', hash: 'hy' },
        },
      },
      { homeserver: 'hs1', epoch: EPOCHS[int(rng, 0, EPOCHS.length - 1)], highWater: null },
    ],
    runs,
  };
}

const gunzipText = (bytes: Uint8Array) => gunzipSync(bytes).toString('utf8');

describe('nexus-nook cross-check', () => {
  it.runIf(process.env.NOOK_FIXTURES_OUT)('writes files the app wrote, and what it writes back', async () => {
    const out = process.env.NOOK_FIXTURES_OUT as string;
    mkdirSync(out, { recursive: true });
    for (let seed = 1; seed <= 24; seed += 1) {
      const bytes = await encodeIndexFile(randomModel(seeded(seed)));
      const name = `case-${String(seed).padStart(2, '0')}`;
      writeFileSync(join(out, `${name}.gz`), bytes);
      writeFileSync(join(out, `${name}.json`), gunzipText(await encodeIndexFile(await decodeIndexFile(bytes))));
    }
  });

  it.runIf(process.env.NOOK_RUST_FILES)('reads every file the Nook wrote and writes it back the same', async () => {
    const dir = process.env.NOOK_RUST_FILES as string;
    const files = readdirSync(dir).filter((name) => name.endsWith('.gz'));
    expect(files.length).toBeGreaterThan(0);
    for (const name of files) {
      const bytes = new Uint8Array(readFileSync(join(dir, name)));
      const model = await decodeIndexFile(bytes);
      expect(gunzipText(await encodeIndexFile(model)), name).toBe(gunzipText(bytes));
    }
  });
});
