import fs from 'node:fs';
import path from 'node:path';

import type { Definition, Image, Link, Root } from 'mdast';
import { visit } from 'unist-util-visit';

export interface RemarkRepoLinksOptions {
  docsDir: string;
  repoDir: string;
  repoUrl: string;
  repoRef: string;
}

interface VFileLike {
  path?: string;
  history?: string[];
}

type UrlNode = Link | Definition | Image;

export function remarkRepoLinks({
  docsDir,
  repoDir,
  repoUrl,
  repoRef,
}: RemarkRepoLinksOptions): (tree: Root, file: VFileLike) => void {
  const docsRoot = path.resolve(docsDir);
  const repoRoot = path.resolve(repoDir);
  const normalizedRepoUrl = repoUrl.replace(/\/+$/, '');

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
      const docsRel = relativeWithin(docsRoot, resolvedTarget);
      if (docsRel === undefined) {
        const repoRel = relativeWithin(repoRoot, resolvedTarget);
        if (repoRel !== undefined) {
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
        return url;
      }
      if (docsRel === '' || docsRel === 'README.md' || docsRel === 'index.md') {
        return `/${suffix}`;
      }
      if (docsRel.endsWith('/index.md')) {
        return `/${docsRel.slice(0, -'index.md'.length)}${suffix}`;
      }
      if (docsRel.endsWith('.md')) {
        return `/${docsRel.slice(0, -3)}/${suffix}`;
      }
      if (docsRel.startsWith('assets/')) {
        return `/${docsRel}${suffix}`;
      }
      if (hasIndexPage(resolvedTarget)) {
        return `/${docsRel}/${suffix}`;
      }
      return url;
    };

    visit(tree, ['link', 'definition', 'image'], (node) => {
      if (isUrlNode(node)) {
        node.url = rewrite(node.url);
      }
    });
  };
}

function relativeWithin(root: string, target: string): string | undefined {
  const rel = path.relative(root, target).split(path.sep).join('/');
  if (rel === '..' || rel.startsWith('../') || path.isAbsolute(rel)) {
    return undefined;
  }
  return rel;
}

function hasIndexPage(dirPath: string): boolean {
  try {
    return fs.statSync(path.join(dirPath, 'index.md')).isFile();
  } catch {
    return false;
  }
}

function isUrlNode(node: unknown): node is UrlNode {
  return (
    typeof node === 'object' &&
    node !== null &&
    'type' in node &&
    (node.type === 'link' || node.type === 'definition' || node.type === 'image') &&
    'url' in node &&
    typeof node.url === 'string'
  );
}
