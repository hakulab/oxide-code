import path from 'node:path';

import type { Definition, Image, Link, Root } from 'mdast';
import { visit } from 'unist-util-visit';

export interface RemarkRepoLinksOptions {
  docsDir: string;
}

interface VFileLike {
  path?: string;
  history?: string[];
}

export function remarkRepoLinks({ docsDir }: RemarkRepoLinksOptions) {
  const docsRoot = path.resolve(docsDir);

  return (tree: Root, file: VFileLike): void => {
    const filePath = file.path ?? file.history?.[0];
    if (!filePath) {
      return;
    }

    const fileDir = path.dirname(path.resolve(filePath));

    const rewrite = (url: string): string => {
      if (
        !url ||
        url.startsWith('#') ||
        url.startsWith('/') ||
        /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(url)
      ) {
        return url;
      }

      const suffixIndex = url.search(/[?#]/);
      const targetPath = suffixIndex >= 0 ? url.slice(0, suffixIndex) : url;
      const suffix = suffixIndex >= 0 ? url.slice(suffixIndex) : '';
      if (!targetPath) {
        return url;
      }

      const rel = path
        .relative(docsRoot, path.resolve(fileDir, targetPath))
        .split(path.sep)
        .join('/');
      if (rel === '..' || rel.startsWith('../') || path.isAbsolute(rel)) {
        return url;
      }
      if (rel === '' || rel === 'README.md' || rel === 'index.md') {
        return `/${suffix}`;
      }
      if (rel.endsWith('/index.md')) {
        return `/${rel.slice(0, -'index.md'.length)}${suffix}`;
      }
      if (rel.endsWith('.md')) {
        return `/${rel.slice(0, -3)}/${suffix}`;
      }
      if (rel.startsWith('assets/')) {
        return `/${rel}${suffix}`;
      }
      return url;
    };

    visit(tree, ['link', 'definition', 'image'], (node) => {
      const target = node as Link | Definition | Image;
      target.url = rewrite(target.url);
    });
  };
}
