/** A `keyGenerator` as a module, the way an app gives it by URL. */
let next = 0;

/** Keys named after the collection, numbered from 1. */
export function keyGenerator(collection: string): string {
  next += 1;
  return `${collection}-${next}`;
}
