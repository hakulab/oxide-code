import { hasChildren, hasClass, isElement, isRaw, isText } from './hast.ts';
import type { HastElement, HastNode } from './hast.ts';

// Match plain opening and closing <kbd> tags without attributes.
const OPEN_KBD_RE = /^<kbd>$/i;
const CLOSE_KBD_RE = /^<\/kbd>$/i;
const INLINE_KBD_RE = /<kbd>([^<]+)<\/kbd>/gi;

const HTML_ENTITY_RE = /&(?:lt|gt|amp|quot|#39);/g;
const HTML_ENTITIES: Readonly<Record<string, string>> = {
  '&lt;': '<',
  '&gt;': '>',
  '&amp;': '&',
  '&quot;': '"',
  '&#39;': "'",
};

/**
 * Split keyboard chord notation inside `<kbd>` elements into individual keycap pills separated by
 * `<span class="kbd-sep" aria-hidden="true">+</span>`.
 *
 * Runs before `rehype-raw` in Astro's markdown pipeline, so it handles both raw HTML node sequences
 * (`<kbd>` + text + `</kbd>` or single raw nodes) and already-parsed HAST `kbd` elements.
 */
export function rehypeKbd(): (tree: HastNode) => void {
  return (tree: HastNode): void => {
    transformNode(tree);
  };
}

/**
 * Split a chord string like `Ctrl+Shift+P` into keycap tokens while preserving single keys
 * (`Esc`, `+`) and trailing literal `+` keys (`Ctrl++`).
 */
export function splitChord(raw: string): string[] {
  if (raw.length === 0) {
    return [];
  }

  const parts: string[] = [];
  let current = '';

  for (let i = 0; i < raw.length; i++) {
    const ch = raw[i];
    if (ch === '+' && current.length > 0 && i < raw.length - 1) {
      parts.push(current);
      current = '';
    } else if (ch !== undefined) {
      current += ch;
    }
  }

  if (current.length > 0) {
    parts.push(current);
  }

  return parts;
}

function transformNode(node: HastNode): void {
  if (
    !hasChildren(node) ||
    (isElement(node) && node.tagName === 'span' && hasClass(node, 'kbd-chord'))
  ) {
    return;
  }

  const children = node.children;
  const nextChildren: HastNode[] = [];
  let mutated = false;

  for (let i = 0; i < children.length; i++) {
    const child = children[i];
    if (!child) {
      continue;
    }

    if (isRaw(child) && OPEN_KBD_RE.test(child.value)) {
      const closingIndex = findClosingRawKbd(children, i + 1);
      if (closingIndex !== -1) {
        const text = collectTextValues(children, i + 1, closingIndex);
        nextChildren.push(buildKbdNode(text));
        i = closingIndex;
        mutated = true;
        continue;
      }
    }

    if (isRaw(child)) {
      const expanded = expandInlineRawKbd(child.value);
      if (expanded) {
        nextChildren.push(...expanded);
        mutated = true;
        continue;
      }
    }

    if (isElement(child) && child.tagName === 'kbd') {
      const text = extractTextOnlyChildren(child);
      if (text !== undefined) {
        const chord = buildChordIfMultiple(text);
        if (chord) {
          nextChildren.push(chord);
          mutated = true;
          continue;
        }
      }
      nextChildren.push(child);
      continue;
    }

    transformNode(child);
    nextChildren.push(child);
  }

  if (mutated) {
    node.children = nextChildren;
  }
}

function findClosingRawKbd(children: readonly HastNode[], start: number): number {
  let i = start;
  while (i < children.length) {
    const node = children[i];
    if (!node) {
      return -1;
    }
    if (isText(node)) {
      i++;
      continue;
    }
    if (isRaw(node) && CLOSE_KBD_RE.test(node.value)) {
      return i > start ? i : -1;
    }
    return -1;
  }
  return -1;
}

function collectTextValues(children: readonly HastNode[], start: number, end: number): string {
  let text = '';
  for (let i = start; i < end; i++) {
    const node = children[i];
    if (node && isText(node)) {
      text += node.value;
    }
  }
  return text;
}

function expandInlineRawKbd(raw: string): HastNode[] | undefined {
  INLINE_KBD_RE.lastIndex = 0;
  const nodes: HastNode[] = [];
  let lastIndex = 0;
  let matched = false;

  for (let match = INLINE_KBD_RE.exec(raw); match !== null; match = INLINE_KBD_RE.exec(raw)) {
    matched = true;
    if (match.index > lastIndex) {
      nodes.push({
        type: 'raw',
        value: raw.slice(lastIndex, match.index),
      });
    }
    nodes.push(buildKbdNode(decodeHtmlEntities(match[1] ?? '')));
    lastIndex = match.index + match[0].length;
  }

  if (!matched) {
    return undefined;
  }

  if (lastIndex < raw.length) {
    nodes.push({
      type: 'raw',
      value: raw.slice(lastIndex),
    });
  }

  return nodes;
}

function decodeHtmlEntities(value: string): string {
  return value.replace(HTML_ENTITY_RE, (entity) => HTML_ENTITIES[entity] ?? entity);
}

function extractTextOnlyChildren(element: HastElement): string | undefined {
  const children = element.children;
  if (!children || children.length === 0) {
    return undefined;
  }

  let text = '';
  for (const child of children) {
    if (!isText(child)) {
      return undefined;
    }
    text += child.value;
  }
  return text;
}

function buildKbdNode(text: string): HastElement {
  return buildChordIfMultiple(text) ?? kbdElement(text);
}

function buildChordIfMultiple(text: string): HastElement | undefined {
  const parts = splitChord(text);
  if (parts.length <= 1) {
    return undefined;
  }

  const children: HastNode[] = [];
  for (let i = 0; i < parts.length; i++) {
    if (i > 0) {
      children.push({
        type: 'element',
        tagName: 'span',
        properties: {
          className: ['kbd-sep'],
          ariaHidden: 'true',
        },
        children: [
          {
            type: 'text',
            value: '+',
          },
        ],
      });
    }
    children.push(kbdElement(parts[i] ?? ''));
  }

  return {
    type: 'element',
    tagName: 'span',
    properties: {
      className: ['kbd-chord'],
    },
    children,
  };
}

function kbdElement(value: string): HastElement {
  return {
    type: 'element',
    tagName: 'kbd',
    properties: {},
    children: [
      {
        type: 'text',
        value,
      },
    ],
  };
}
