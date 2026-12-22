/**
 * The documentation site. `pnpm --filter cairndb-site build` writes it to `build/`; any broken
 * link or anchor fails the build. See README.md.
 */
import type { Config } from "@docusaurus/types";
import { includeCode } from "./src/remark/include-code.ts";
import { inlinePictures } from "./src/remark/inline-pictures.ts";

/** The repository on GitHub, for links to files that are not pages of the site. */
const repoUrl = "https://github.com/cairndb/cairndb";

const config: Config = {
  title: "CairnDB",
  tagline: "A local-first database: records stay on the device and merge by field rules.",
  // Served by GitHub Pages from the cairndb/cairndb repository.
  url: "https://cairndb.github.io",
  baseUrl: "/cairndb/",
  trailingSlash: false,
  onBrokenLinks: "throw",
  onBrokenAnchors: "throw",
  markdown: {
    // `.md` files are CommonMark, so specs copied in need no MDX escaping.
    format: "detect",
    hooks: { onBrokenMarkdownLinks: "throw", onBrokenMarkdownImages: "throw" },
  },
  i18n: { defaultLocale: "en", locales: ["en"] },
  plugins: [
    // This package is "type": "module", which would make webpack read the files Docusaurus
    // generates in `.docusaurus/` as strict ES modules, where their `require.resolveWeak`
    // calls do not work. Read them as webpack's default, mixed modules.
    () => ({
      name: "generated-files-not-strict",
      configureWebpack: () => ({
        module: { rules: [{ test: /[\\/]\.docusaurus[\\/].*\.js$/, type: "javascript/auto" }] },
      }),
    }),
    [
      "@docusaurus/plugin-content-docs",
      {
        path: "docs",
        routeBasePath: "/",
        sidebarPath: "./sidebars.ts",
        beforeDefaultRemarkPlugins: [inlinePictures],
        remarkPlugins: [includeCode],
      },
    ],
  ],
  themes: [["@docusaurus/theme-classic", { customCss: "./src/css/custom.css" }]],
  themeConfig: {
    colorMode: { respectPrefersColorScheme: true },
    navbar: {
      title: "CairnDB",
      items: [
        { type: "docSidebar", sidebarId: "docs", label: "Docs", position: "left" },
        { to: "/reference", label: "Reference", position: "left" },
        { href: repoUrl, label: "GitHub", position: "right" },
      ],
    },
    footer: {
      style: "dark",
      copyright: "CairnDB is licensed under MIT or Apache-2.0, at your option.",
    },
    prism: { additionalLanguages: ["bash", "json"] },
  },
};

export default config;
