/**
 * The app's custom merge rules, migration functions and key generator, as `createDatabase` takes
 * them: functions, or the URL of a module that exports them. Where they must cross to a Worker or a
 * worker thread, only a URL can.
 */

import { InvalidValueError } from "./errors.ts";

/**
 * Functions given as an object, or as the URL of a module that exports them under `name` (or as
 * its default export, for rules).
 */
export async function loadFunctions<F>(
  given: unknown,
  name: "rules" | "migrations",
): Promise<Record<string, F> | undefined> {
  if (given === undefined) return undefined;
  if (given instanceof URL || typeof given === "string") {
    const module = (await import(given instanceof URL ? given.href : given)) as Record<
      string,
      Record<string, F> | undefined
    >;
    return module[name] ?? (name === "rules" ? module.default : undefined);
  }
  if (typeof given === "object" && given !== null) {
    for (const [key, value] of Object.entries(given)) {
      if (typeof value !== "function") {
        throw new InvalidValueError("invalidValue", `\`${name}.${key}\` is not a function`);
      }
    }
    return given as Record<string, F>;
  }
  throw new InvalidValueError(
    "invalidValue",
    `\`${name}\` is an object of functions or a module URL`,
  );
}

/** A `keyGenerator`: given a collection's name, the key of a record inserted there without one. */
export type KeyGenerator = (collection: string) => string;

/**
 * `keyGenerator` as `createDatabase` takes it: a function, or the URL of a module that exports
 * it as `keyGenerator` (or as its default export).
 */
export async function loadKeyGenerator(given: unknown): Promise<KeyGenerator | undefined> {
  if (given === undefined) return undefined;
  let found: unknown = given;
  if (given instanceof URL || typeof given === "string") {
    const module = (await import(given instanceof URL ? given.href : given)) as Record<
      string,
      unknown
    >;
    found = module.keyGenerator ?? module.default;
  }
  if (typeof found !== "function") {
    throw new InvalidValueError(
      "invalidValue",
      "`keyGenerator` is a function or the URL of a module that exports one",
    );
  }
  return found as KeyGenerator;
}

/**
 * `rules`, `migrations` and `keyGenerator` as module addresses, for a Worker or worker thread they cannot reach
 * as functions; a relative address is read against `base` (the page's address in browsers).
 *
 * @throws {InvalidValueError} for functions, naming `where` they cannot reach.
 */
export function functionsAsUrls(
  given: { rules?: unknown; migrations?: unknown; keyGenerator?: unknown },
  where: string,
  base?: string,
): {
  rules?: string | undefined;
  migrations?: string | undefined;
  keyGenerator?: string | undefined;
} {
  const address = (name: "rules" | "migrations" | "keyGenerator"): string | undefined => {
    const value = given[name];
    if (value === undefined) return undefined;
    if (value instanceof URL) return value.href;
    if (typeof value === "string") return base === undefined ? value : new URL(value, base).href;
    throw new InvalidValueError(
      "invalidValue",
      `${where}, \`${name}\` is the URL of a module that exports ${name === "keyGenerator" ? "it" : "them"}: functions cannot reach it`,
    );
  };
  return {
    rules: address("rules"),
    migrations: address("migrations"),
    keyGenerator: address("keyGenerator"),
  };
}
