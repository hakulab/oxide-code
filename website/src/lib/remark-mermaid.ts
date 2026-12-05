import type { Code, Html, Root } from 'mdast';
import { visit } from 'unist-util-visit';

function escapeHtml(value: string): string {
  return value.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

export function remarkMermaid() {
  return (tree: Root): void => {
    visit(tree, 'code', (node: Code, index, parent) => {
      if (node.lang !== 'mermaid' || index === undefined || !parent) {
        return;
      }

      const htmlNode: Html = {
        type: 'html',
        value: `<pre class="mermaid">${escapeHtml(node.value)}</pre>`,
      };
      parent.children.splice(index, 1, htmlNode);
    });
  };
}
