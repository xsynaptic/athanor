// etherloom's own band reducer and overview over a base in the toolbox container, so the comparison runs its code and not a port
// usage: node etherloom-measures.ts <etherloom worker dir> <container> <base in container> <channels> <bands out> <peaks .dat>
import { spawn } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";

const [workerDirectory, container, base, channels, bandsOut, datPath] =
  process.argv.slice(2);
if (!workerDirectory || !container || !base || !channels || !bandsOut || !datPath) {
  throw new Error("missing arguments");
}

const bands = await import(`${workerDirectory}/src/tools/ffmpeg-bands.ts`);
const waveform = await import(`${workerDirectory}/src/tools/audiowaveform.ts`);

const filter: string = bands.bandsFilter(Number(channels));
const reducer = bands.createBandReducer();
const started = performance.now();
const child = spawn("docker", [
  "exec",
  container,
  "ffmpeg",
  "-nostdin",
  "-v",
  "error",
  "-vn",
  "-i",
  base,
  "-filter_complex",
  filter,
  "-map",
  "[bands]",
  "-f",
  "f32le",
  "-",
]);
child.stdout.on("data", (chunk: Buffer) => reducer.push(chunk));
let errors = "";
child.stderr.on("data", (chunk: Buffer) => (errors += chunk.toString()));
const code = await new Promise((resolve) => child.on("close", resolve));
if (code !== 0) throw new Error(`ffmpeg exited ${String(code)}: ${errors}`);
const levels: Buffer = reducer.finish();
await writeFile(bandsOut, bands.buildBands(levels, 44_100));
const seconds = (performance.now() - started) / 1000;

const overview: Array<number> = waveform.overviewFromDat(await readFile(datPath));
process.stdout.write(JSON.stringify({ filter, overview, seconds }));
