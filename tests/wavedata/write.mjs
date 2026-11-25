import { writeFile } from 'node:fs/promises';
import { writeSourceWavedata } from '/pkg/dist/node.js';

const [source, name] = process.argv.slice(2);
const { facts, file } = await writeSourceWavedata({ hasBands: true, mode: 'overall', source });
await writeFile(`${name}.wavedata`, file);
await writeFile(`${name}.json`, `${JSON.stringify(facts, null, 1)}\n`);
