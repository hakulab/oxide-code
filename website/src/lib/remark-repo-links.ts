import fs from 'node:fs';
import path from 'node:path';

import type { Definition, Image, Link, Root } from 'mdast';
import { visit } from 'unist-util-visit';

export interface RemarkRepoLinksOptions {
  docsDir: string;
  repoDir?: string;
  repoUrl?: string;
  repoRef?: string;
}

interface VFileLike {
  path?: string;
  history?: string[];
}

export function remarkRepoLinks({
  docsDir,
  repoDir,
  repoUrl,
  repoRef = 'main',
}: RemarkRepoLinksOptions) {
  const docsRoot = path.resolve(docsDir);
  const repoRoot = repoDir ? path.resolve(repoDir) : undefined;
  const normalizedRepoUrl = repoUrl?.replace(/\/+$/, '');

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

      const resolvedTarget = path.resolve(fileDir, targetPath);
      const rel = path.relative(docsRoot, resolvedTarget).split(path.sep).join('/');
      if (rel === '..' || rel.startsWith('../') || path.isAbsolute(rel)) {
        if (repoRoot && normalizedRepoUrl) {
          const repoRel = path.relative(repoRoot, resolvedTarget).split(path.sep).join('/');
          if (repoRel !== '..' && !repoRel.startsWith('../') && !path.isAbsolute(repoRel)) {
            if (repoRel === '') {
              return `${normalizedRepoUrl}${suffix}`;
            }
            let isDir = targetPath.endsWith('/');
            if (!isDir) {
              try {
                isDir = fs.statSync(resolvedTarget).isDirectory();
              } catch {
                isDir = false;
              }
            }
            return `${normalizedRepoUrl}/${isDir ? 'tree' : 'blob'}/${repoRef}/${repoRel}${suffix}`;
          }
        }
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
