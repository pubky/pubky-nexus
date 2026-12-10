// @vitest-environment node
// Stage 3 check, pubky-app side: a new device (an empty store) loads the folder the Nook wrote for the seed
// (`nexus-nook/tests/stage3_testnet.rs`) with pubky-app's own saved-index load, checking marks against the static
// testnet, and compares what it holds with what the Nook held (`nook.json`). Not run by nexus CI: copy it into a
// pubky-app checkout's src/libs/indexer/ and, while the Rust side waits, run
//
//   NOOK_STAGE3_DIR=<dir> npx vitest run src/libs/indexer/stage3.test.ts
//
// It writes `<dir>/app.json` and `<dir>/report.json`, then `<dir>/done` so the Rust side shuts the testnet down.
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { afterAll, beforeAll, expect, it } from 'vitest';
import { createIndexerTransport } from '@/services/indexer/indexer.transport';
import { nativeFetch } from '@/test-utils/native-fetch';
import { createCrawler } from './crawler';
import { shortHash } from './hash';
import { createMemoryStore } from './memoryStore';
import { createSavedIndex } from './savedIndex';
import { createSocialDomain } from './social/social.domain';
import type { SocialData } from './social/social.types';
import type { IndexFiles } from './transport.types';

interface DumpEntry {
  path: string;
  cursor: number;
  kind: 'record' | 'tombstone';
  hash?: string | null;
}
interface DumpScope {
  author: string;
  homeserver: string;
  group: string;
  coverage: Array<[number, number]>;
  entries: DumpEntry[];
}
interface Dump {
  members: Record<string, number>;
  scopes: DumpScope[];
}

const dir = process.env.NOOK_STAGE3_DIR;
const DAY_MS = 86_400_000;

beforeAll(() => {
  globalThis.fetch = nativeFetch;
});

afterAll(() => {
  if (dir) writeFileSync(join(dir, 'done'), '');
});

/** The Nook's folder as it was saved: read-only, as a device that only loads sees it. */
function savedFolder(root: string, paths: string[]): IndexFiles {
  const files = new Map(paths.map((path) => [path, new Uint8Array(readFileSync(join(root, path)))]));
  const refuse = async () => {
    throw new Error('a device loading the Nook folder does not write');
  };
  return {
    list: async (prefix) => [...files.keys()].filter((path) => path.startsWith(prefix)),
    read: async (path) => files.get(path) ?? null,
    write: refuse,
    delete: refuse,
    lock: refuse,
    refresh: refuse,
    unlock: async () => undefined,
  };
}

const keyOf = (scope: { author: string; homeserver: string; group: string }) =>
  `${scope.author} ${scope.homeserver} ${scope.group}`;

it.skipIf(!dir)(
  'a new device loads the folder the Nook wrote and holds what the Nook held',
  async () => {
    const seed = JSON.parse(readFileSync(join(dir!, 'seed.json'), 'utf8'));
    const nook: Dump = JSON.parse(readFileSync(join(dir!, 'nook.json'), 'utf8'));
    const names: Record<string, string> = Object.fromEntries(
      Object.entries(seed.users as Record<string, string>).map(([name, key]) => [key, name]),
    );
    const named = (text: string) => text.replace(/[a-z0-9]{52}/g, (key) => names[key] ?? key);

    const domain = createSocialDomain();
    const store = createMemoryStore<SocialData>({ groups: domain.groups });
    const crawler = createCrawler({
      transport: createIndexerTransport(null),
      store,
      domain,
      now: () => Date.now(),
      options: { hops: seed.hops, windowDays: seed.window_days, storageLimitBytes: null },
    });
    const saved = createSavedIndex({
      files: savedFolder(join(dir!, 'folder'), seed.files),
      store,
      domain,
      seed: seed.seed,
      writer: 'stage3-device',
      now: () => Date.now(),
      hops: seed.hops,
      windowDays: seed.window_days,
      budget: Infinity,
      expiryMs: 30 * DAY_MS,
      verifyMark: crawler.verifyMark,
      onChange: () => undefined,
    });
    const outcomes = [await saved.load(), await saved.loadDeltas(), await saved.loadPacks()].map(
      ({ applied, refused, pending, skipped }) => ({ applied, refused, pending, skipped }),
    );

    const app: Dump = {
      members: Object.fromEntries(await store.readScopeMembers(seed.seed)),
      scopes: [],
    };
    for (const scope of await store.listScopes()) {
      const merged = await store.readScope(scope);
      app.scopes.push({
        author: scope.author,
        homeserver: scope.homeserver,
        group: scope.group,
        coverage: merged.coverage.map((range) => [Number(range.tail), Number(range.head)]),
        entries: [...merged.entries.values()]
          .map(
            (entry): DumpEntry =>
              entry.kind === 'record'
                ? { path: entry.path, cursor: Number(entry.cursor), kind: 'record', hash: entry.hash ? shortHash(entry.hash) : null }
                : { path: entry.path, cursor: Number(entry.cursor), kind: 'tombstone' },
          )
          .sort((a, b) => (a.path < b.path ? -1 : 1)),
      });
    }
    writeFileSync(join(dir!, 'app.json'), JSON.stringify({ outcomes, ...app }, null, 2));

    // Members exactly; every scope the Nook held, with every entry (path, cursor, record or tombstone, hash) and the
    // same ranges; nothing the Nook did not hold; and the two live changes it wrote after the first fold. A range's head
    // may load lower than the Nook holds it: neither writer saves a head that moved with no event (`unknownRuns` in
    // savedIndex.known.ts, `unknown_runs` in the Nook), and the entries above it are compared already.
    const problems: string[] = [];
    const notes: string[] = [];
    const members = (dump: Dump) =>
      Object.entries(dump.members)
        .map(([key, hop]) => `${names[key] ?? key}:${hop}`)
        .sort();
    if (JSON.stringify(members(app)) !== JSON.stringify(members(nook))) {
      problems.push(`members: app ${members(app)} vs nook ${members(nook)}`);
    }
    const appScopes = new Map(app.scopes.map((scope) => [keyOf(scope), scope]));
    const nookScopes = new Map(nook.scopes.map((scope) => [keyOf(scope), scope]));
    for (const key of new Set([...appScopes.keys(), ...nookScopes.keys()])) {
      const a = appScopes.get(key);
      const n = nookScopes.get(key);
      if (!a || !n) {
        problems.push(`${named(key)}: only the ${a ? 'app' : 'Nook'} holds this scope`);
        continue;
      }
      const sameRanges =
        a.coverage.length === n.coverage.length &&
        a.coverage.every(([tail, head], i) => tail === n.coverage[i][0] && head <= n.coverage[i][1]);
      if (!sameRanges) {
        problems.push(`${named(key)}: coverage app ${JSON.stringify(a.coverage)} nook ${JSON.stringify(n.coverage)}`);
      } else if (JSON.stringify(a.coverage) !== JSON.stringify(n.coverage)) {
        notes.push(`${named(key)}: head loads at ${JSON.stringify(a.coverage)}, the Nook read on to ${JSON.stringify(n.coverage)} with no event`);
      }
      const within = (scope: DumpScope) =>
        scope.entries.map((entry) => JSON.stringify([entry.path, entry.cursor, entry.kind, entry.hash ?? null])).sort();
      const aEntries = within(a);
      const nEntries = within(n);
      const onlyApp = aEntries.filter((entry) => !nEntries.includes(entry));
      const onlyNook = nEntries.filter((entry) => !aEntries.includes(entry));
      if (onlyApp.length || onlyNook.length) {
        problems.push(`${named(key)}: only app ${named(onlyApp.join(' '))} | only nook ${named(onlyNook.join(' '))}`);
      }
    }
    const held = new Set(app.scopes.flatMap((scope) => scope.entries.map((entry) => entry.path)));
    for (const { what, path } of seed.landed as Array<{ what: string; path: string }>) {
      if (!held.has(path)) problems.push(`${what} (${path}) is not in what the device loaded`);
    }
    const report = { outcomes, landed: seed.landed, files: seed.files, problems, notes };
    writeFileSync(join(dir!, 'report.json'), JSON.stringify(report, null, 2));
    console.log(JSON.stringify(report, null, 2));
    expect(outcomes.map(({ refused, pending }) => refused + pending)).toEqual([0, 0, 0]);
    expect(outcomes.reduce((sum, { applied }) => sum + applied, 0)).toBeGreaterThan(0);
    expect(problems).toEqual([]);
  },
  600_000,
);

it.skipIf(!dir || existsSync(join(dir ?? '', 'nook.json')))('needs nook.json from the Rust side', () => {
  throw new Error('run nexus-nook/tests/stage3_testnet.rs first');
});
