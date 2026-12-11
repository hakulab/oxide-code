interface HastElement {
  type: 'element';
  tagName: string;
  properties?: {
    className?: string | string[];
    tabIndex?: number;
  };
  children?: HastNode[];
}

interface HastParent {
  type: string;
  children?: HastNode[];
}

type HastNode = HastElement | HastParent;

export function rehypeTableScroll() {
  return (tree: HastNode): void => {
    wrapTables(tree);
  };
}

function wrapTables(node: HastNode): void {
  if (!node.children || isTableScrollWrapper(node)) {
    return;
  }

  for (let i = 0; i < node.children.length; i++) {
    const child = node.children[i];
    if (!child) {
      continue;
    }
    if (isElement(child) && child.tagName === 'table') {
      node.children[i] = {
        type: 'element',
        tagName: 'div',
        properties: { className: ['table-scroll'], tabIndex: 0 },
        children: [child],
      };
    } else {
      wrapTables(child);
    }
  }
}

function isTableScrollWrapper(node: HastNode): boolean {
  if (!isElement(node)) {
    return false;
  }
  const className = node.properties?.className;
  if (Array.isArray(className)) {
    return className.includes('table-scroll');
  }
  if (typeof className === 'string') {
    return className.split(/\s+/).includes('table-scroll');
  }
  return false;
}

function isElement(node: HastNode): node is HastElement {
  return node.type === 'element' && 'tagName' in node;
}
