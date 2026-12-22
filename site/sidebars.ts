/** The site's sidebar. Each entry is a page's path under `docs/`, without `.md`. */
import type { SidebarsConfig } from "@docusaurus/plugin-content-docs";

const sidebars: SidebarsConfig = {
  docs: [
    {
      type: "category",
      label: "Getting started",
      collapsed: false,
      items: [
        "getting-started/overview",
        "getting-started/quickstart",
        "getting-started/right-for-you",
        "getting-started/concepts",
        "getting-started/glossary",
      ],
    },
    {
      type: "category",
      label: "Core",
      collapsed: false,
      items: [
        "core/database",
        "core/schema",
        "core/collections",
        "core/records",
        "core/queries",
        "core/live-queries",
        "core/transactions",
        "core/conflicts",
        "core/schema-changes",
        "core/local-only",
        "core/export-import",
        "core/copied-databases",
        "core/several-databases",
        "core/errors",
        "core/events-and-logs",
        "core/testing",
      ],
    },
    { type: "category", label: "Platforms", items: ["platforms/web", "platforms/node"] },
    { type: "category", label: "Integrations", items: ["integrations/react"] },
    {
      type: "category",
      label: "Performance",
      link: { type: "doc", id: "performance" },
      items: ["generated/benchmarks"],
    },
    "security",
    "encryption-at-rest",
    "sync",
    "attachments",
    "relay",
    {
      type: "category",
      label: "Reference",
      link: { type: "doc", id: "reference/index" },
      items: [
        "generated/errors",
        {
          type: "category",
          label: "Specification",
          items: [
            "generated/spec/data-model",
            "generated/spec/merge-rules",
            "generated/spec/query",
            "generated/spec/storage",
            "generated/spec/migrations",
          ],
        },
      ],
    },
    "releases",
    "contribute",
  ],
};

export default sidebars;
