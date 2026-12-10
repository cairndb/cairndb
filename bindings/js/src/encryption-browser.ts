/**
 * `cairndb/encryption` in browsers: encryption at rest, and the copies that turn it on or off
 * and change the key, run in a Worker of their own for a database no tab has open.
 */

import { browserConnector } from "./browser-connector.ts";
import { copies } from "./encryption.ts";

export {
  type AnswerFunction,
  type ChallengeKey,
  type DatabaseLocation,
  type Encryption,
  type EncryptionOptions,
  encryption,
} from "./encryption.ts";

export const { encryptDatabase, decryptDatabase, changeEncryptionKey } = copies(
  browserConnector,
  "opfs",
);
