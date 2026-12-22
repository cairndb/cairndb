/// <reference types="@docusaurus/theme-classic" />
/**
 * Adds one element to those the pages may use: `<tabs>`, for code where the reader picks one of
 * several. Pages stay plain Markdown, so on GitHub, which ignores the tags, the choices follow
 * each other. Leave a blank line around each code block:
 *
 *     <tabs>
 *     <tab label="Browser">
 *
 *     (code block)
 *
 *     </tab>
 *     </tabs>
 */

import TabItem from "@theme/TabItem";
import Tabs from "@theme/Tabs";
import MDXComponents from "@theme-original/MDXComponents";
import { Children, isValidElement, type ReactNode } from "react";

function PageTabs({ children }: { children: ReactNode }) {
  const items = Children.toArray(children).filter((child) =>
    isValidElement<{ label?: string; children: ReactNode }>(child),
  );
  return (
    <Tabs groupId={items.map((item) => item.props.label).join("/")}>
      {items.map((item) => {
        const label = item.props.label;
        if (!label) throw new Error("a <tab> needs a label");
        return (
          <TabItem key={label} value={label} label={label}>
            {item.props.children}
          </TabItem>
        );
      })}
    </Tabs>
  );
}

export default { ...MDXComponents, tabs: PageTabs };
