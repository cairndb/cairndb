/**
 * Records the to-do app in two tabs of one browser, for the documentation's page "Web": what is
 * added and ticked in one tab shows in the other. The app is the built one, as it is; only a
 * style sheet is added, so that its text is large enough to read. It writes numbered PNG frames,
 * which `site/pictures/encode.py` turns into the recording.
 *
 * Run, after `pnpm run build`: node scripts/record.ts <an empty folder for the frames>
 */
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { chromium, type Page } from "@playwright/test";
import { preview } from "vite";

const frames = process.argv[2];
if (!frames) throw new Error("give the folder to write the frames to");

const STYLE = `
  body { margin: 0; font: 17px/1.5 system-ui, sans-serif; color: #1c1e21; background: #fff; }
  main { padding: 12px 18px; }
  h1 { font-size: 21px; margin: 0 0 8px; }
  form { display: flex; gap: 8px; }
  input:not([type]) { flex: 1; min-width: 0; font: inherit; padding: 3px 8px; }
  button { font: inherit; font-size: 15px; }
  ul { list-style: none; padding: 0; margin: 10px 0; }
  li { display: flex; justify-content: space-between; padding: 3px 0; }
  input[type="checkbox"] { width: 17px; height: 17px; accent-color: #1a6b4f; }
`;
const FRAME = `
  body { margin: 0; padding: 12px; display: flex; gap: 12px; background: #f2f5f4;
         font: 600 15px system-ui, sans-serif; color: #1c1e21; width: 776px; }
  div { flex: 1; border: 2px solid #7f9a90; border-radius: 8px; overflow: hidden; background: #fff; }
  p { margin: 0; padding: 5px 14px; border-bottom: 2px solid #7f9a90; background: #e4ebe8; }
  img { display: block; width: 100%; }
`;

const server = await preview({ preview: { port: 0 }, logLevel: "error" });
const address = server.resolvedUrls?.local[0];
if (!address) throw new Error("the preview server gave no address");
const browser = await chromium.launch();
try {
  const context = await browser.newContext({ viewport: { width: 378, height: 262 } });
  const open = async () => {
    const page = await context.newPage();
    await page.goto(address);
    await page.addStyleTag({ content: STYLE });
    await page.getByText("Nothing to do.").waitFor();
    return page;
  };
  const left = await open();
  const right = await open();
  const sheet = await browser.newPage({ viewport: { width: 800, height: 324 } });

  // both tabs, side by side, again and again until the story below has ended
  const shots: [Buffer, Buffer][] = [];
  let recording = true;
  const camera = (async () => {
    while (recording) {
      const next = new Promise((resolve) => setTimeout(resolve, 125));
      shots.push(await Promise.all([left.screenshot(), right.screenshot()]));
      await next;
    }
  })();
  const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
  const add = async (page: Page, title: string) => {
    await page.getByLabel("New item").pressSequentially(title, { delay: 90 });
    await page.getByRole("button", { name: "Add" }).click();
  };
  await pause(700);
  await add(left, "Order green tea");
  await pause(1300);
  await add(right, "Call the bakery");
  await pause(1300);
  await left.getByRole("checkbox").nth(1).click();
  await pause(1300);
  await right.getByRole("checkbox").nth(0).click();
  await pause(2200);
  recording = false;
  await camera;

  for (const [index, pair] of shots.entries()) {
    const [a, b] = pair.map((shot) => `data:image/png;base64,${shot.toString("base64")}`);
    await sheet.setContent(
      `<style>${FRAME}</style><div><p>Tab A</p><img src="${a}"></div><div><p>Tab B</p><img src="${b}"></div>`,
    );
    const name = `${String(index).padStart(4, "0")}.png`;
    writeFileSync(join(frames, name), await sheet.screenshot());
  }
  console.log(`${shots.length} frames in ${frames}`);
} finally {
  await browser.close();
  await server.close();
}
