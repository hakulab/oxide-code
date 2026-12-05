import path from 'node:path';

import type { Image, Link, Root } from 'mdast';
import { visit } from 'unist-util-visit';

export interface RemarkRepoLinksOptions {
  /** Directory containing repository Markdown docs (relative to websiteDir or absolute). */
  docsDir: string;
  /** Repository root directory (relative to websiteDir or absolute). Defaults to parent of docsDir. */
  repoRoot?: string;
  /** Repository web URL for out-of-docs source links (e.g. 'https://github.com/owner/repo'). */
  repoUrl: string;
  /** Default branch name for out-of-docs source links. Defaults to 'main'. */
  branch?: string;
  /** Subdirectory inside docsDir containing static assets. Defaults to 'assets'. */
  assetsSubdir?: string;
  /** Starlight content docs directory used to normalize vfile paths. Defaults to './src/content/docs'. */
  contentDocsDir?: string;
  /** Website root directory used to resolve relative paths. Defaults to process.cwd(). */
  websiteDir?: string;
}

function toPosixPath(p: string): string {
  return p.split(path.sep).join('/');
}

function isRelativeUrl(url: string): boolean {
  return (
    url.length > 0 &&
    !url.startsWith('#') &&
    !url.startsWith('/') &&
    !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(url)
  );
}

function isSubPath(parent: string, child: string): boolean {
  const rel = path.relative(parent, child);
  return rel !== '' && !rel.startsWith('..') && !path.isAbsolute(rel);
}

interface VFileLike {
  path?: string;
  history?: string[];
}

export function remarkRepoLinks(options: RemarkRepoLinksOptions) {
  const websiteDir = options.websiteDir ?? process.cwd();
  const docsRoot = path.resolve(websiteDir, options.docsDir);
  const repoRoot = options.repoRoot
    ? path.resolve(websiteDir, options.repoRoot)
    : path.dirname(docsRoot);
  const assetsSubdir = (options.assetsSubdir ?? 'assets').replace(/^\/+|\/+$/g, '');
  const docsAssetsRoot = path.join(docsRoot, assetsSubdir);
  const contentDocsRoot = path.resolve(websiteDir, options.contentDocsDir ?? './src/content/docs');
  const repoUrl = options.repoUrl.replace(/\/+$/, '');
  const branch = options.branch ?? 'main';
  const docsRelFromRepo = toPosixPath(path.relative(repoRoot, docsRoot));

  return (tree: Root, file: VFileLike): void => {
    const filePath = file.path ?? file.history?.[0];
    if (!filePath) {
      return;
    }

    const absFilePath = path.isAbsolute(filePath) ? filePath : path.resolve(websiteDir, filePath);
    if (!isSubPath(docsRoot, absFilePath)) {
      return;
    }

    const fileDir = path.dirname(absFilePath);

    // Strip the first H1 heading from repo docs because Starlight renders frontmatter.title as H1.
    const firstH1Index = tree.children.findIndex(
      (child) => child.type === 'heading' && child.depth === 1,
    );
    if (firstH1Index >= 0) {
      tree.children.splice(firstH1Index, 1);
    }

    visit(tree, 'link', (node: Link) => {
      if (!isRelativeUrl(node.url)) {
        return;
      }

      const hashIndex = node.url.indexOf('#');
      const beforeHash = hashIndex >= 0 ? node.url.slice(0, hashIndex) : node.url;
      const hash = hashIndex >= 0 ? node.url.slice(hashIndex) : '';

      const queryIndex = beforeHash.indexOf('?');
      const targetPath = queryIndex >= 0 ? beforeHash.slice(0, queryIndex) : beforeHash;
      const query = queryIndex >= 0 ? beforeHash.slice(queryIndex) : '';
      const suffix = `${query}${hash}`;

      if (!targetPath) {
        return;
      }

      const absTarget = path.resolve(fileDir, targetPath);

      if (isSubPath(docsRoot, absTarget)) {
        const relFromDocs = toPosixPath(path.relative(docsRoot, absTarget));
        if (relFromDocs === 'README.md' || relFromDocs === 'index.md') {
          node.url = `/${suffix}`;
          return;
        }
        if (relFromDocs.endsWith('/index.md')) {
          node.url = `/${relFromDocs.slice(0, -'index.md'.length)}${suffix}`;
          return;
        }
        if (relFromDocs.endsWith('.md')) {
          node.url = `/${relFromDocs.slice(0, -3)}/${suffix}`;
          return;
        }
        if (relFromDocs.startsWith(`${assetsSubdir}/`)) {
          node.url = `/${relFromDocs}${suffix}`;
          return;
        }
        node.url = `${repoUrl}/blob/${branch}/${docsRelFromRepo}/${relFromDocs}${suffix}`;
        return;
      }

      if (!isSubPath(repoRoot, absTarget)) {
        return;
      }

      const relFromRepo = toPosixPath(path.relative(repoRoot, absTarget));
      const kind = targetPath.endsWith('/') ? 'tree' : 'blob';
      node.url = `${repoUrl}/${kind}/${branch}/${relFromRepo}${suffix}`;
    });

    visit(tree, 'image', (node: Image) => {
      if (!isRelativeUrl(node.url)) {
        return;
      }

      const absTarget = path.resolve(fileDir, node.url);
      if (isSubPath(docsAssetsRoot, absTarget)) {
        const relFromDocs = toPosixPath(path.relative(docsRoot, absTarget));
        node.url = `/${relFromDocs}`;
      }
    });

    // Normalize file.path and file.history into contentDocsRoot so downstream Starlight
    // plugins (such as starlight-links-validator) resolve the same route slug.
    const relFromDocs = path.relative(docsRoot, absFilePath);
    const normalizedPath = path.join(contentDocsRoot, relFromDocs);
    file.path = normalizedPath;
    file.history = [normalizedPath];
  };
}
