/** A database's log (`spec/data-model.md` section 13): its settings, and passing entries on. */

import { InvalidValueError, reportListenerError } from "./errors.ts";
import type { EngineEvent, LogLevel } from "./protocol.ts";

/** One log entry. It holds no record data unless `recordData` is on. */
export interface LogEntry {
  level: LogLevel;
  /** The database's name. */
  database: string;
  /** What happened, as a fixed word to filter on, such as `opened` or `committed`. */
  event: string;
  /** What happened, for people. */
  message: string;
}

/** The log settings of a database. */
export interface LogOptions {
  /** Gets each entry, as it happens in Node and browsers alike. It must not throw. */
  callback: (entry: LogEntry) => void;
  /**
   * The most detailed level wanted: `"error"`, `"warn"`, `"info"` (the default) or `"debug"`,
   * which adds every transaction and exchange of entries. In browsers every tab should give the
   * same level: the tab that holds the database decides which entries are made.
   */
  level?: LogLevel;
  /**
   * Lets entries quote error messages, which can hold keys and values. Off by default; turn it
   * on only where logs are as private as the database.
   */
  recordData?: boolean;
}

/** The levels of log entries, most important first. */
const LOG_LEVELS: readonly LogLevel[] = ["error", "warn", "info", "debug"];

/** @throws {InvalidValueError} if `log` is not log settings. */
export function checkLogOptions(log: LogOptions | undefined): void {
  if (log !== undefined && typeof log.callback !== "function") {
    throw new InvalidValueError("invalidValue", "`log.callback` must be a function");
  }
  if (log?.level !== undefined && !LOG_LEVELS.includes(log.level)) {
    throw new InvalidValueError(
      "invalidValue",
      `\`${log.level}\` is not a log level: error, warn, info or debug`,
    );
  }
}

/** Gives the engine's log entry to the app's callback, if its level is wanted. */
export function passLogEntry(
  log: LogOptions | undefined,
  event: Extract<EngineEvent, { type: "log" }>,
): void {
  if (!log || LOG_LEVELS.indexOf(event.level) > LOG_LEVELS.indexOf(log.level ?? "info")) {
    return;
  }
  try {
    log.callback({
      level: event.level,
      database: event.database,
      event: event.event,
      message: event.message,
    });
  } catch (e) {
    reportListenerError(e);
  }
}
