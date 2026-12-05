import type { Code, Paragraph, Root } from 'mdast';
import { visit } from 'unist-util-visit';

export function remarkMermaid() {
  return (tree: Root): void => {
    visit(tree, 'code', (node: Code, index, parent) => {
      if (node.lang !== 'mermaid' || index === undefined || !parent) {
        return;
      }

      const mermaidNode: Paragraph = {
        type: 'paragraph',
        data: {
          hName: 'pre',
          hProperties: { className: ['mermaid'] },
        },
        children: [{ type: 'text', value: node.value }],
      };

      parent.children.splice(index, 1, mermaidNode);
    });
  };
}
