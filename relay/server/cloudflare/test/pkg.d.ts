// What the tests use of the Worker's built module, so that types are checked before it is built too.
declare module "*/pkg/cairndb_relay_cloudflare.js" {
  export function initSync(module: { module: BufferSource }): unknown;
  /** The number that the relay's side throws for a refusal. */
  export function code(name: string): number;
  export function ping(id: number): Uint8Array;
  export function pong(message: Uint8Array): number | undefined;
  /** The HTTP status and the body of a refusal. */
  export function refusal(code: number, value?: number): [number, Uint8Array];
}
