/**
 * `cairndb/encryption` in Node: encryption at rest, and the copies that turn it on or off and
 * change the key, for a database file no process has open.
 */

import { copies } from "./encryption.ts";
import { nodeConnector } from "./node-connector.ts";

export {
  type AnswerFunction,
  type ChallengeKey,
  type DatabaseLocation,
  type Encryption,
  type EncryptionOptions,
  encryption,
} from "./encryption.ts";

export const { encryptDatabase, decryptDatabase, changeEncryptionKey } = copies(
  nodeConnector,
  "file",
);
