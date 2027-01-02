export interface HastText {
  type: 'text';
  value: string;
}

export interface HastRaw {
  type: 'raw';
  value: string;
}

export interface HastElementProperties {
  'ariaHidden'?: string;
  'className'?: string | string[];
  'colSpan'?: number | string;
  'data-col'?: 'compact' | 'prose';
  'tabIndex'?: number;
}

export interface HastElement {
  type: 'element';
  tagName: string;
  properties?: HastElementProperties;
  children?: HastNode[];
}

export interface HastParent {
  type: string;
  children?: HastNode[];
}

export type HastNode = HastElement | HastRaw | HastText | HastParent;

export function hasChildren(node: HastNode): node is HastParent & { children: HastNode[] } {
  return 'children' in node && Array.isArray(node.children);
}

export function isElement(node: HastNode): node is HastElement {
  return node.type === 'element' && 'tagName' in node;
}

export function isRaw(node: HastNode): node is HastRaw {
  return node.type === 'raw' && 'value' in node;
}

export function isText(node: HastNode): node is HastText {
  return node.type === 'text' && 'value' in node;
}

export function hasClass(node: HastNode, target: string): boolean {
  if (!isElement(node)) {
    return false;
  }
  const className = node.properties?.className;
  if (Array.isArray(className)) {
    return className.includes(target);
  }
  if (typeof className === 'string') {
    return className.split(/\s+/).includes(target);
  }
  return false;
}
