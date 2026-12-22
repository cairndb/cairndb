/**
 * The WebSocket to the relay in Node (`spec/sync.md` section 4). It ends the connection at the
 * header of a message over the limit, before the message is in memory, and takes no compressed
 * message. Node's own WebSocket reads any message whole first, and unpacks a compressed one of
 * any size; it has no options for either.
 */

import { type ClientOptions, WebSocket as WsSocket } from "ws";

/**
 * How long a relay may take to answer that the connection closes, in milliseconds. It is not an
 * option: sync has let the socket go by then and waits for nothing from it, so the time only
 * says how long a silent relay keeps a socket of the process open.
 */
const CLOSE_TIMEOUT = 3_000;

/**
 * How long a connection may take to open, in milliseconds: the longest `replyTimeout`. Sync
 * itself gives it up after `replyTimeout`; this ends the socket if it ever does not.
 */
const HANDSHAKE_TIMEOUT = 600_000;

/** The most parts of one message: at 16,384, one of 6 MiB in parts of 400 bytes still comes. */
const MAX_FRAGMENTS = 16 * 1024;

/** Connects to `url`, with the app's own sign-in token if it gave one. */
export function openNodeSocket(
  url: string,
  appToken: string | undefined,
  maxMessageBytes: number,
): WebSocket {
  // Its types do not have `closeTimeout` yet.
  const options: ClientOptions & { closeTimeout: number } = {
    headers: appToken === undefined ? {} : { "cairndb-app-token": appToken },
    maxPayload: maxMessageBytes,
    maxFragments: MAX_FRAGMENTS,
    perMessageDeflate: false,
    // The headers carry the app's token, which goes to the relay alone.
    followRedirects: false,
    handshakeTimeout: HANDSHAKE_TIMEOUT,
    closeTimeout: CLOSE_TIMEOUT,
  };
  const socket = new WsSocket(url, options);
  // The driver takes its own listeners off a socket it drops, and an error that no one listens
  // to would end the process.
  socket.on("error", () => {});
  return socket as unknown as WebSocket;
}
