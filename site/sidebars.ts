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
        "getting-started/concepts",
        "getting-started/right-for-you",
        "getting-started/glossary",
      ],
    },
    {
      type: "category",
      label: "The database",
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
        "attachments",
        "core/database-options",
      ],
    },
    {
      type: "category",
      label: "Where it runs",
      collapsed: false,
      items: ["platforms/web", "platforms/node", "integrations/react"],
    },
    {
      type: "category",
      label: "Sync",
      collapsed: false,
      items: [
        "sync",
        "sync/first-sync",
        "sync/devices",
        "attachments/sync",
        "sync/options",
        {
          type: "category",
          label: "Relay",
          items: [
            "relay",
            "relay/cloudflare",
            "relay/access",
            "relay/accounts",
            "relay/object-storage",
            "relay/operate",
            "relay/options",
          ],
        },
      ],
    },
    {
      type: "category",
      label: "Security",
      collapsed: false,
      items: ["security", "encryption-at-rest", "encryption-at-rest/unlock", "security/claims"],
    },
    {
      type: "category",
      label: "In practice",
      items: [
        "core/errors",
        "core/events-and-logs",
        "core/testing",
        "core/export-import",
        "core/copied-databases",
        "core/local-only",
        "core/several-databases",
        {
          type: "category",
          label: "Performance",
          link: { type: "doc", id: "performance" },
          items: ["generated/benchmarks"],
        },
      ],
    },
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
