/**
 * The port of a package's browser-test server, for its `playwright.config.ts`.
 *
 * The environment variable `variable` chooses it, for example `CAIRNDB_JS_TEST_PORT=5000`.
 * Without it, the system gives a free port, and the variable is set to it, so that Playwright's
 * worker processes, which load the config again, use the same port. Each package has its own
 * variable, so packages and checkouts that run their browser tests at the same time on one
 * computer never share a port.
 */
import { spawnSync } from "node:child_process";

/** Asks the system for a free port: a child process listens on port 0 and prints its port. */
function freePort(): number {
  const listen =
    "const s=require('node:net').createServer();" +
    "s.listen(0,'127.0.0.1',()=>{process.stdout.write(String(s.address().port));s.close();});";
  const run = spawnSync(process.execPath, ["-e", listen], { encoding: "utf8", timeout: 10_000 });
  const port = Number(run.stdout);
  if (run.status !== 0 || !Number.isInteger(port) || port <= 0) {
    throw new Error(`no free port for the browser tests: ${run.stderr || run.stdout}`);
  }
  return port;
}

export function testPort(variable: string): number {
  const given = process.env[variable];
  if (given) {
    const port = Number(given);
    if (!Number.isInteger(port) || port <= 0 || port > 65_535) {
      throw new Error(`${variable} must be a port number, not ${JSON.stringify(given)}`);
    }
    return port;
  }
  const port = freePort();
  process.env[variable] = String(port);
  return port;
}
