/**
 * Draws the site's pictures into `docs/img/`, one SVG each (committed, so that the pages also
 * read well on GitHub). `pnpm --filter cairndb-site run pictures` draws them again.
 *
 * Every picture must be true of the version the pages describe, and the page must say the same
 * in words. See "Pictures" in `../STYLE.md`.
 */
import { mkdirSync, writeFileSync } from "node:fs";
import {
  arrow,
  card,
  database,
  laptop,
  Picture,
  phone,
  relay,
  sealed,
  step,
  text,
  value,
  windowFrame,
} from "./kit.ts";

/** Two devices write apart, then meet through the relay. */
function twoDevices(): Picture {
  const p = new Picture(
    "two-devices",
    "Two devices write offline, then sync through a relay",
    430,
    16,
  );
  p.add(
    text(36, 34, "Laptop", "b"),
    laptop(36, 46, 236, 150),
    text(54, 76, "Green tea", "b"),
    text(404, 34, "Phone", "b"),
    phone(404, 46, 200, 190),
    text(424, 82, "Green tea", "b"),
    relay(240, 334, 160, 66),
    text(256, 356, "Relay", "b"),
    text(256, 390, "cannot read it", "s"),
    arrow([150, 218], [234, 340], "dash"),
    arrow([500, 242], [406, 340], "dash"),
    p.appear(6, value(48, 114, 206, "price 4.50 → 5.00", "laptop")),
    p.appear(10, value(418, 120, 172, "stock 12 → 11", "phone")),
    p.appear(14, step(20, 258, 1, "write offline")),
    p.pass(30, 40, [-52, -60], [40, 62], sealed(172, 262, "laptop")),
    p.pass(34, 44, [40, -54], [-44, 60], sealed(432, 262, "phone")),
    p.travel(48, 58, 60, 70, sealed(196, 280, "phone")),
    p.travel(48, 58, -60, 70, sealed(400, 280, "laptop")),
    p.appear(38, step(430, 372, 2, "send sealed")),
    p.appear(60, value(48, 150, 206, "stock 12 → 11", "phone")),
    p.appear(60, value(418, 156, 172, "price → 5.00", "laptop")),
    p.appear(66, step(20, 372, 3, "both have both")),
  );
  return p;
}

/** Reads and writes stay on the device; sync runs behind them. */
function localFirst(): Picture {
  const p = new Picture(
    "local-first",
    "An app reads and writes its database on the device; sync runs in the background",
    300,
    12,
  );
  p.add(
    card(20, 48, 390, 180),
    text(36, 34, "Your device", "b"),
    windowFrame(40, 86, 130, 110, "Your app"),
    text(54, 146, "Green tea"),
    text(54, 174, "5.00"),
    database(270, 84, 120, 114),
    text(330, 140, "CairnDB", "b mid"),
    text(330, 164, "all the data", "s mid"),
    arrow([176, 126], [264, 126]),
    arrow([264, 160], [176, 160]),
    text(220, 114, "write", "s mid"),
    text(220, 184, "read", "s mid"),
    relay(490, 106, 124, 70),
    text(504, 130, "Relay", "b"),
    arrow([396, 141], [484, 141], "dash"),
    p.pass(2, 7, [-40, 0], [36, 0], `<circle cx="220" cy="126" r="7" class="laptop"/>`),
    p.pass(8, 13, [40, 0], [-36, 0], `<circle cx="220" cy="160" r="7" class="laptop"/>`),
    p.pass(26, 31, [-40, 0], [36, 0], `<circle cx="220" cy="126" r="7" class="laptop"/>`),
    p.pass(32, 37, [40, 0], [-36, 0], `<circle cx="220" cy="160" r="7" class="laptop"/>`),
    p.pass(50, 66, [-34, 0], [34, 0], sealed(418, 124, "laptop")),
    text(40, 262, "At once, with or without a network", "laptop b"),
    text(418, 262, "Later, when it can", "s b"),
  );
  return p;
}

/** A merge, field by field: what each device changed, and what both end with. */
function merge(): Picture {
  const p = new Picture(
    "merge",
    "Two devices change one record while apart; the changes merge field by field",
    430,
    16,
  );
  const row = (x: number, y: number, name: string) => text(x, y, name, "s");
  p.add(
    text(320, 34, "Before: Green tea, 4.50, stock 12", "mid s"),
    text(24, 72, "Laptop, offline", "b"),
    card(24, 84, 280, 122),
    row(40, 114, "name"),
    text(104, 114, "Green tea"),
    row(40, 150, "price"),
    p.appear(6, value(96, 150, 130, "4.50 → 5.00", "laptop")),
    row(40, 186, "stock"),
    p.appear(10, value(96, 186, 130, "− 1 sold", "laptop")),
    text(336, 72, "Phone, offline", "b"),
    card(336, 84, 280, 122),
    row(352, 114, "name"),
    p.appear(16, value(408, 114, 150, "→ Sencha", "phone")),
    row(352, 150, "price"),
    text(416, 150, "4.50"),
    row(352, 186, "stock"),
    p.appear(20, value(408, 186, 150, "− 3 sold", "phone")),
    arrow([164, 212], [240, 262]),
    arrow([476, 212], [400, 262]),
    card(150, 292, 340, 122),
    text(320, 280, "Both devices, after syncing", "b mid"),
    row(166, 322, "name"),
    p.appear(38, value(222, 322, 90, "Sencha", "phone")),
    row(166, 358, "price"),
    p.appear(46, value(222, 358, 60, "5.00", "laptop")),
    row(166, 394, "stock"),
    p.appear(54, `${text(230, 394, "8", "b")}${text(254, 394, "= 12 − 1 − 3, both count", "s")}`),
  );
  return p;
}

/** The same field changed on both devices: both values are kept until the app picks one. */
function conflict(): Picture {
  const p = new Picture(
    "conflict",
    "Two devices rename one record; both names are kept until the app picks one",
    330,
    14,
  );
  p.add(
    text(24, 36, "Laptop, offline", "b"),
    p.appear(5, value(24, 70, 210, "name → Sencha", "laptop")),
    text(24, 116, "Phone, offline", "b"),
    p.appear(12, value(24, 150, 210, "name → Loose green tea", "phone")),
    arrow([242, 64], [326, 92]),
    arrow([242, 144], [326, 116]),
    p.appear(
      28,
      `${card(334, 30, 282, 148)}${text(350, 60, "In conflict", "warn b")}${value(350, 98, 90, "Sencha", "laptop")}${value(350, 134, 150, "Loose green tea", "phone")}${text(350, 164, "shown for now: the later one", "s")}`,
    ),
    arrow([474, 184], [474, 224]),
    p.appear(46, text(488, 210, "your app picks", "s")),
    p.appear(
      58,
      `${card(334, 232, 282, 74)}${text(350, 262, "Resolved, on every device", "b")}${value(350, 294, 90, "Sencha", "laptop")}`,
    ),
    text(24, 262, "keepBoth, the default:", "b"),
    text(24, 288, "no value is lost silently", "s"),
  );
  return p;
}

/** A live query: a write that changes the result calls the function again. */
function liveQuery(): Picture {
  const p = new Picture(
    "live-query",
    "A write changes the result of a live query, and the list updates",
    290,
    12,
  );
  p.add(
    text(24, 34, "Anywhere in your app", "b"),
    windowFrame(24, 46, 270, 130, "a write"),
    text(38, 108, "products.add(", "m"),
    text(38, 132, '  "matcha",', "m"),
    text(38, 156, '  "stock", -1)', "m"),
    database(116, 212, 86, 64),
    text(214, 252, "CairnDB", "b"),
    arrow([158, 180], [158, 208]),
    arrow([296, 246], [420, 246]),
    arrow([480, 232], [480, 204]),
    p.pass(8, 14, [0, -14], [0, 14], `<circle cx="158" cy="194" r="7" class="laptop"/>`),
    p.pass(18, 26, [-50, 0], [50, 0], `<circle cx="358" cy="246" r="7" class="laptop"/>`),
    text(434, 252, "the new result", "s"),
    text(346, 34, "Live query: stock below 5", "b"),
    windowFrame(346, 46, 270, 152, "To reorder"),
    text(362, 110, "Coffee"),
    text(560, 110, "2"),
    p.travel(28, 34, 0, 16, value(354, 148, 254, "Matcha", "laptop")),
    p.appear(30, text(560, 148, "4", "laptop b")),
  );
  return p;
}

/** Several tabs of one site: one of them holds the database for all. */
function tabs(): Picture {
  const p = new Picture(
    "tabs",
    "A write in one tab reaches the lists of every tab through one database",
    350,
    14,
  );
  p.add(
    windowFrame(24, 24, 280, 142, "Tab A"),
    text(40, 88, "Green tea"),
    text(40, 116, "Coffee"),
    windowFrame(336, 24, 280, 142, "Tab B"),
    text(352, 88, "Green tea"),
    text(352, 116, "Coffee"),
    p.appear(4, value(344, 144, 264, "+ Matcha, added here", "phone")),
    card(24, 212, 176, 56),
    text(112, 246, "Tab A's Worker", "b mid"),
    database(254, 204, 132, 76),
    text(320, 250, "one database", "mid s"),
    arrow([204, 240], [248, 240]),
    arrow([112, 206], [112, 172]),
    `<path d="M476 172V312H112V276" class="wire"/>`,
    arrow([112, 290], [112, 274]),
    p.pass(16, 24, [140, 0], [-140, 0], `<circle cx="300" cy="312" r="7" class="phone"/>`),
    p.pass(28, 33, [-18, 0], [18, 0], `<circle cx="226" cy="240" r="7" class="phone"/>`),
    p.appear(38, value(32, 144, 264, "+ Matcha", "phone")),
    text(320, 338, "One tab's Worker holds the database for all tabs", "mid s"),
  );
  return p;
}

/** What the devices see beside what the relay sees. */
function relaySees(): Picture {
  const p = new Picture(
    "relay-sees",
    "Devices see records; the relay sees sealed boxes, their sizes and times",
    340,
    14,
  );
  p.add(
    text(24, 36, "Your devices see", "b"),
    card(24, 50, 240, 234),
    text(42, 84, "products / tea", "s"),
    text(42, 118, "name"),
    value(104, 118, 90, "Sencha", "phone"),
    text(42, 154, "price"),
    value(104, 154, 60, "5.00", "laptop"),
    text(42, 190, "photo"),
    `<rect x="104" y="170" width="76" height="52" rx="5" class="laptop-bg"/><path d="M108 218l22-24 14 13 12-10 20 21z" class="laptop"/><circle cx="162" cy="184" r="6" class="laptop"/>`,
    text(42, 262, "every record and file", "s"),
    text(336, 36, "The relay sees", "b"),
    card(336, 50, 280, 234),
    p.travel(
      8,
      18,
      -120,
      0,
      `${sealed(352, 66, "phone")}${text(410, 81, "device 8c1f, no. 41", "s")}${text(410, 101, "4 KB, 10:02", "s")}`,
    ),
    p.travel(
      24,
      34,
      -120,
      0,
      `${sealed(352, 122, "laptop")}${text(410, 137, "device 2ae0, no. 17", "s")}${text(410, 157, "4 KB, 10:05", "s")}`,
    ),
    p.travel(
      40,
      50,
      -120,
      0,
      `${sealed(352, 178, "laptop")}${text(410, 193, "a file from 2ae0", "s")}${text(410, 213, "210 KB, 10:05", "s")}`,
    ),
    text(352, 262, "who, when and how much", "s"),
    arrow([270, 166], [330, 166]),
    text(320, 318, "Sealed on the device, with keys the relay never gets", "mid b"),
  );
  return p;
}

/** Adding a phone with a scanned code. */
function pairing(): Picture {
  const p = new Picture(
    "pairing",
    "Pairing: the phone scans a code, both screens show the same digits, the person confirms",
    392,
    18,
  );
  const dots = [
    [0, 0],
    [1, 0],
    [2, 0],
    [4, 0],
    [6, 0],
    [0, 1],
    [2, 1],
    [3, 1],
    [5, 1],
    [0, 2],
    [1, 2],
    [2, 2],
    [4, 2],
    [6, 2],
    [1, 3],
    [3, 3],
    [5, 3],
    [0, 4],
    [2, 4],
    [3, 4],
    [6, 4],
    [1, 5],
    [4, 5],
    [5, 5],
    [0, 6],
    [2, 6],
    [4, 6],
    [6, 6],
  ]
    .map(([x = 0, y = 0]) => `M${70 + x * 11} ${80 + y * 11}h11v11h-11z`)
    .join("");
  p.add(
    text(44, 34, "Laptop, already syncing", "b"),
    laptop(44, 46, 250, 172),
    p.appear(4, `<path d="${dots}" fill="var(--ink)"/>`),
    text(410, 34, "New phone, empty", "b"),
    phone(410, 46, 190, 216),
    p.pass(14, 26, [0, 0], [0, 60], `<path d="M426 84h158" class="phone-line" stroke-width="4"/>`),
    arrow([404, 118], [306, 118], "dash"),
    p.appear(
      30,
      `${text(166, 92, "Same digits?", "s")}${value(166, 120, 112, "3f9a 01c2", "phone")}${value(166, 147, 112, "77de b450", "phone")}`,
    ),
    p.appear(
      30,
      `${text(430, 106, "This phone:", "s")}${value(430, 134, 112, "3f9a 01c2", "phone")}${value(430, 161, 112, "77de b450", "phone")}`,
    ),
    p.appear(
      50,
      `<rect x="166" y="164" width="112" height="34" rx="8" class="laptop"/>${text(222, 187, "Confirm", "on mid")}`,
    ),
    p.travel(64, 76, -130, 0, value(430, 204, 150, "all records", "laptop")),
    p.appear(5, step(24, 292, 1, "show a code")),
    p.appear(18, step(24, 328, 2, "scan it")),
    p.appear(34, step(24, 364, 3, "compare the screens")),
    p.appear(52, step(340, 292, 4, "confirm on the laptop")),
    p.appear(76, step(340, 328, 5, "the phone syncs")),
  );
  return p;
}

/** A change made under an old schema version, read through the migration. */
function migration(): Picture {
  const p = new Picture(
    "migration",
    "A change made under schema version 1 is translated when a device on version 2 reads it",
    310,
    12,
  );
  p.add(
    text(24, 36, "Stored under version 1", "b"),
    card(24, 50, 210, 84),
    text(40, 82, "name", "s"),
    text(40, 112, "Ada Lovelace", "b"),
    text(262, 170, "Migration to version 2", "b"),
    card(262, 184, 170, 60),
    text(278, 220, "split the name", "m"),
    arrow([150, 140], [256, 206]),
    p.pass(8, 20, [-46, -28], [40, 24], `<circle cx="203" cy="173" r="8" class="laptop"/>`),
    arrow([438, 206], [474, 142]),
    text(406, 36, "Read by version 2", "b"),
    card(406, 50, 210, 84),
    text(422, 82, "first", "s"),
    p.appear(32, value(470, 82, 60, "Ada", "laptop")),
    text(422, 118, "last", "s"),
    p.appear(38, value(470, 118, 100, "Lovelace", "laptop")),
    text(24, 176, "stays as it was", "s"),
    text(320, 286, "The stored change is never rewritten, only translated", "mid s"),
  );
  return p;
}

/** How an encrypted database is unlocked. */
function unlock(): Picture {
  const p = new Picture(
    "unlock",
    "A secret opens the key file, whose key opens the encrypted database file",
    210,
  );
  p.add(
    card(20, 46, 160, 104, "laptop-bg"),
    text(100, 34, "Your secret", "b mid"),
    text(100, 80, "a passphrase,", "mid"),
    text(100, 104, "a key,", "mid"),
    text(100, 128, "or a passkey", "mid"),
    arrow([186, 98], [234, 98]),
    text(320, 34, "Key file", "b mid"),
    card(240, 46, 160, 104),
    sealed(298, 60, "laptop"),
    text(320, 120, "holds the file's", "mid s"),
    text(320, 140, "key, locked", "mid s"),
    arrow([406, 98], [454, 98]),
    text(540, 34, "Database file", "b mid"),
    database(460, 44, 160, 108),
    text(540, 94, "every page", "mid"),
    text(540, 118, "encrypted", "mid"),
    text(320, 188, "Lose every secret, and nobody can open the file", "warn b mid"),
  );
  return p;
}

/** The parts of a relay on the internet. */
function relaySetup(): Picture {
  const p = new Picture(
    "relay-setup",
    "Devices reach a proxy over HTTPS; the proxy passes requests to the relay, which keeps one file",
    220,
  );
  p.add(
    text(67, 34, "Devices", "b mid"),
    laptop(26, 50, 82, 50),
    phone(40, 124, 54, 78),
    arrow([128, 82], [212, 104]),
    arrow([102, 162], [212, 126]),
    text(172, 126, "HTTPS", "s mid"),
    `<rect x="194" y="16" width="432" height="190" rx="12" class="wire dash"/>`,
    text(212, 40, "Your server", "s b"),
    card(218, 80, 118, 70),
    text(277, 110, "Proxy", "b mid"),
    text(277, 134, "certificate", "s mid"),
    arrow([338, 115], [378, 115]),
    text(357, 100, "HTTP", "s mid"),
    relay(384, 80, 116, 70),
    text(398, 105, "Relay", "b"),
    arrow([506, 115], [534, 115]),
    database(540, 76, 70, 78),
    text(575, 121, "one file", "s mid"),
    text(404, 188, "Only the proxy is open to the internet", "s mid"),
  );
  return p;
}

const pictures = [
  twoDevices,
  localFirst,
  merge,
  conflict,
  liveQuery,
  tabs,
  relaySees,
  pairing,
  migration,
  unlock,
  relaySetup,
];

const out = new URL("../docs/img/", import.meta.url);
mkdirSync(out, { recursive: true });
for (const draw of pictures) {
  const picture = draw();
  writeFileSync(new URL(`${picture.name}.svg`, out), picture.toString());
}
console.log(`site: drew ${pictures.length} pictures`);
