// Custom migration functions, as a module a database's Worker imports.
export const migrations = {
  // Cuts a name at its first space.
  split: ({ name }) => {
    const at = name.indexOf(" ");
    return at < 0 ? { first: name } : { first: name.slice(0, at), last: name.slice(at + 1) };
  },
  // Reads an integer exactly, as a bigint, and gives one more.
  older: ({ age }) => {
    if (typeof age !== "bigint") throw new Error(`age is a ${typeof age}`);
    return { next: age + 1n };
  },
  // Keeps the database's Worker busy for two seconds, then copies the name.
  slow: ({ name }) => {
    const end = Date.now() + 2000;
    while (Date.now() < end) {
      // Busy: the Worker answers nothing meanwhile.
    }
    return { first: name };
  },
};
