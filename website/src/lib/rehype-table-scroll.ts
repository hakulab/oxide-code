interface HastText {
  type: 'text';
  value: string;
}

type ColumnKind = 'compact' | 'prose';

interface HastElement {
  type: 'element';
  tagName: string;
  properties?: {
    'className'?: string | string[];
    'colSpan'?: number | string;
    'data-col'?: ColumnKind;
    'tabIndex'?: number;
  };
  children?: HastNode[];
}

interface HastParent {
  type: string;
  children?: HastNode[];
}

type HastNode = HastElement | HastText | HastParent;

const COMPACT_MAX_LEN = 20;
const PROSE_MIN_LEN = 45;

export function rehypeTableScroll(): (tree: HastNode) => void {
  return (tree: HastNode): void => {
    wrapTables(tree);
  };
}

function wrapTables(node: HastNode): void {
  if (!hasChildren(node) || isTableScrollWrapper(node)) {
    return;
  }

  for (let i = 0; i < node.children.length; i++) {
    const child = node.children[i];
    if (!child) {
      continue;
    }
    if (isElement(child) && child.tagName === 'table') {
      classifyTableColumns(child);
      node.children[i] = {
        type: 'element',
        tagName: 'div',
        properties: {
          className: ['table-scroll'],
          tabIndex: 0,
        },
        children: [child],
      };
    } else {
      wrapTables(child);
    }
  }
}

function classifyTableColumns(table: HastElement): void {
  const rows = collectTableRows(table);
  const maxLengths: number[] = [];

  for (const row of rows) {
    let col = 0;
    for (const cell of getRowCells(row)) {
      const span = getColSpan(cell);
      if (span === 1) {
        const len = getPlainTextLength(cell);
        if (len > (maxLengths[col] ?? 0)) {
          maxLengths[col] = len;
        }
      }
      col += span;
    }
  }

  const columnKinds = maxLengths.map((len): ColumnKind | undefined => {
    if (len > 0 && len <= COMPACT_MAX_LEN) {
      return 'compact';
    }
    if (len >= PROSE_MIN_LEN) {
      return 'prose';
    }
    return undefined;
  });

  for (const row of rows) {
    let col = 0;
    for (const cell of getRowCells(row)) {
      const span = getColSpan(cell);
      if (span === 1 && cell.tagName === 'td') {
        const kind = columnKinds[col];
        if (kind) {
          cell.properties = {
            ...cell.properties,
            'data-col': kind,
          };
        }
      }
      col += span;
    }
  }
}

function collectTableRows(node: HastElement): HastElement[] {
  const rows: HastElement[] = [];
  for (const child of node.children ?? []) {
    if (!isElement(child)) {
      continue;
    }
    if (child.tagName === 'tr') {
      rows.push(child);
    } else if (
      child.tagName === 'thead' ||
      child.tagName === 'tbody' ||
      child.tagName === 'tfoot'
    ) {
      rows.push(...collectTableRows(child));
    }
  }
  return rows;
}

function getRowCells(row: HastElement): HastElement[] {
  return (row.children ?? []).filter(
    (child): child is HastElement =>
      isElement(child) && (child.tagName === 'th' || child.tagName === 'td'),
  );
}

function getColSpan(cell: HastElement): number {
  const raw = cell.properties?.colSpan;
  const parsed =
    typeof raw === 'number' ? raw : typeof raw === 'string' ? Number.parseInt(raw, 10) : 1;
  return Number.isInteger(parsed) && parsed > 1 ? parsed : 1;
}

function getPlainTextLength(node: HastNode): number {
  return extractPlainText(node).replace(/\s+/g, ' ').trim().length;
}

function extractPlainText(node: HastNode): string {
  if (isText(node)) {
    return node.value;
  }
  if (!hasChildren(node)) {
    return '';
  }
  return node.children.map(extractPlainText).join('');
}

function hasChildren(node: HastNode): node is HastParent & { children: HastNode[] } {
  return 'children' in node && Array.isArray(node.children);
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

function isText(node: HastNode): node is HastText {
  return node.type === 'text' && 'value' in node;
}
