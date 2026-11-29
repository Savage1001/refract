import assert = require('node:assert/strict');
import fs = require('node:fs/promises');
import path = require('node:path');

const versionDates = {
  previous: '2025-12-31T12:00:00.000Z',
  current: '2026-01-01T12:00:00.000Z',
};

interface Snapshot {
  id: string;
  created: string;
}

const { ProjectStore } = require('../../src/project-store.cjs') as {
  ProjectStore: new (root: string) => object;
};
const { Versions } = require('../../src/versions.cjs') as {
  Versions: new (store: object) => { snapshot(id: string): Promise<Snapshot> };
};

async function seedVersions(directory: string): Promise<void> {
  assert.ok(path.isAbsolute(directory), 'Pass the absolute path of the disposable project');
  const id = path.basename(directory);
  const metadata = JSON.parse(await fs.readFile(path.join(directory, '.refract.json'), 'utf8'));
  assert.equal(metadata.id, id);
  assert.equal(metadata.name, 'Spectral methods for fluid dynamics');
  const versions = new Versions(new ProjectStore(path.dirname(directory)));
  const sourceFile = path.join(directory, 'main.tex');
  const source = await fs.readFile(sourceFile, 'utf8');
  const previousSource = source.replace('Introduction', 'Background and scope');
  assert.notEqual(previousSource, source);
  let previous: Snapshot;
  try {
    await fs.writeFile(sourceFile, previousSource);
    previous = await versions.snapshot(id);
  } finally {
    await fs.writeFile(sourceFile, source);
  }
  const current = await versions.snapshot(id);
  assert.notEqual(current.id, previous.id);
  for (const [snapshot, created] of [
    [previous, versionDates.previous],
    [current, versionDates.current],
  ] as const) {
    await fs.writeFile(path.join(directory, '.refract-versions', `${snapshot.id}.json`),
      JSON.stringify({ ...snapshot, created }));
  }
}

if (require.main === module) {
  void seedVersions(process.argv[2]).catch(error => {
    console.error(error);
    process.exitCode = 1;
  });
}

export = { versionDates };
