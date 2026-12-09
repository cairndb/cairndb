/** Custom migration functions as a module, the way an app gives them by URL. */
export const migrations = {
  /** Cuts a name at its first space. */
  splitName: ({ name }: Record<string, unknown>) => {
    const text = String(name);
    const at = text.indexOf(" ");
    return at < 0 ? { first: text } : { first: text.slice(0, at), last: text.slice(at + 1) };
  },
};
