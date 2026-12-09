// @vitest-environment node
// Stage 2 check, pubky-app side: runs pubky-app's crawler for the seed `nexus-nook/tests/stage2_testnet.rs` wrote on
// the static testnet, and compares what it builds with what the Nook read (`nook.json`). Not run by nexus CI: copy it
// into a pubky-app checkout's src/libs/indexer/ and, while the Rust side waits, run
//
//   NOOK_STAGE2_DIR=<dir> npx vitest run src/libs/indexer/stage2.test.ts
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
import { createSocialDomain } from './social/social.domain';
import type { SocialData } from './social/social.types';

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

const dir = process.env.NOOK_STAGE2_DIR;

beforeAll(() => {
  globalThis.fetch = nativeFetch;
});

afterAll(() => {
  if (dir) writeFileSync(join(dir, 'done'), '');
});

const keyOf = (scope: { author: string; homeserver: string; group: string }) =>
  `${scope.author} ${scope.homeserver} ${scope.group}`;

it.skipIf(!dir)(
  "builds the same index as the Nook for the seed",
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
    const result = await crawler.syncScope(seed.seed);

    const app: Dump & { failedHomeservers: string[]; unresolvedUsers: string[] } = {
      members: Object.fromEntries(result.members),
      failedHomeservers: result.failedHomeservers,
      unresolvedUsers: result.unresolvedUsers,
      scopes: [],
    };
    for (const scope of await store.listScopes()) {
      if (scope.group !== 'graph' && scope.group !== 'activity') continue;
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
    writeFileSync(join(dir!, 'app.json'), JSON.stringify(app, null, 2));

    // Compare: members exactly, and every entry of every scope (path, cursor, record or tombstone, hash), with no
    // cutoff, so a different window start shows as entries one side holds. Coverage is reported: the heads differ by
    // design (the Nook reads to each person's newest event, the app to the homeserver's).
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
      const top = (scope: DumpScope) => scope.coverage[scope.coverage.length - 1] ?? [0, 0];
      const [aTail, aHead] = top(a);
      const [nTail, nHead] = top(n);
      notes.push(`${named(key)}: app (${aTail}, ${aHead}] nook (${nTail}, ${nHead}]`);
      if (a.group === 'graph' && (aTail !== 0 || nTail !== 0)) {
        problems.push(`${named(key)}: graph coverage not from 0: app ${aTail}, nook ${nTail}`);
      }
      const within = (scope: DumpScope) =>
        scope.entries
          .map((entry) => JSON.stringify([entry.path, entry.cursor, entry.kind, entry.hash ?? null]))
          .sort();
      const aEntries = within(a);
      const nEntries = within(n);
      const onlyApp = aEntries.filter((entry) => !nEntries.includes(entry));
      const onlyNook = nEntries.filter((entry) => !aEntries.includes(entry));
      if (onlyApp.length || onlyNook.length) {
        problems.push(`${named(key)}: only app ${named(onlyApp.join(' '))} | only nook ${named(onlyNook.join(' '))}`);
      }
      if (a.group === 'activity' && aTail !== nTail) {
        problems.push(`${named(key)}: window starts differ, app ${aTail} nook ${nTail}`);
      }
    }
    writeFileSync(join(dir!, 'report.json'), JSON.stringify({ problems, notes }, null, 2));
    console.log(JSON.stringify({ problems, notes }, null, 2));
    expect(app.failedHomeservers).toEqual([]);
    expect(problems).toEqual([]);
  },
  600_000,
);

it.skipIf(!dir || existsSync(join(dir ?? '', 'nook.json')))('needs nook.json from the Rust side', () => {
  throw new Error('run nexus-nook/tests/stage2_testnet.rs first');
});
