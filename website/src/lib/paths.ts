import path from 'node:path';

export function toPosixPath(p: string): string {
  return p.split(path.sep).join('/');
}

export function isSubPath(parent: string, child: string): boolean {
  const rel = path.relative(parent, child);
  return rel !== '' && !rel.startsWith('..') && !path.isAbsolute(rel);
}
