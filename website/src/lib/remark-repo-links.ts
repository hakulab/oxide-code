import path from 'node:path';

import type { Definition, Image, Link, Root } from 'mdast';
import { visit } from 'unist-util-visit';

import { isSubPath, toPosixPath } from './paths';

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

interface VFileLike {
  path?: string;
  history?: string[];
}

interface RepoLinksContext {
  websiteDir: string;
  docsRoot: string;
  repoRoot: string;
  assetsSubdir: string;
  docsAssetsRoot: string;
  contentDocsRoot: string;
  repoUrl: string;
  branch: string;
  docsRelFromRepo: string;
}

export function remarkRepoLinks(options: RemarkRepoLinksOptions) {
  const ctx = resolveConfig(options);

  return (tree: Root, file: VFileLike): void => {
    const filePath = file.path ?? file.history?.[0];
    if (!filePath) {
      return;
    }

    const absFilePath = path.isAbsolute(filePath)
      ? filePath
      : path.resolve(ctx.websiteDir, filePath);
    if (!isSubPath(ctx.docsRoot, absFilePath)) {
      return;
    }

    const fileDir = path.dirname(absFilePath);

    stripFirstH1(tree);

    visit(tree, 'link', (node: Link) => {
      node.url = rewriteLinkUrl(ctx, fileDir, node.url);
    });

    visit(tree, 'definition', (node: Definition) => {
      node.url = rewriteLinkUrl(ctx, fileDir, node.url);
    });

    visit(tree, 'image', (node: Image) => {
      node.url = rewriteImageUrl(ctx, fileDir, node.url);
    });

    // Normalize file.path and file.history into contentDocsRoot so downstream Starlight
    // plugins (such as starlight-links-validator) resolve the same route slug.
    const relFromDocs = path.relative(ctx.docsRoot, absFilePath);
    const normalizedPath = path.join(ctx.contentDocsRoot, relFromDocs);
    file.path = normalizedPath;
    file.history = [normalizedPath];
  };
}

function resolveConfig(options: RemarkRepoLinksOptions): RepoLinksContext {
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

  return {
    websiteDir,
    docsRoot,
    repoRoot,
    assetsSubdir,
    docsAssetsRoot,
    contentDocsRoot,
    repoUrl,
    branch,
    docsRelFromRepo,
  };
}

function stripFirstH1(tree: Root): void {
  // Strip the first H1 heading from repo docs because Starlight renders frontmatter.title as H1.
  const firstH1Index = tree.children.findIndex(
    (child) => child.type === 'heading' && child.depth === 1,
  );
  if (firstH1Index >= 0) {
    tree.children.splice(firstH1Index, 1);
  }
}

function rewriteLinkUrl(ctx: RepoLinksContext, fileDir: string, url: string): string {
  if (!isRelativeUrl(url)) {
    return url;
  }

  const hashIndex = url.indexOf('#');
  const beforeHash = hashIndex >= 0 ? url.slice(0, hashIndex) : url;
  const hash = hashIndex >= 0 ? url.slice(hashIndex) : '';

  const queryIndex = beforeHash.indexOf('?');
  const targetPath = queryIndex >= 0 ? beforeHash.slice(0, queryIndex) : beforeHash;
  const query = queryIndex >= 0 ? beforeHash.slice(queryIndex) : '';
  const suffix = `${query}${hash}`;

  if (!targetPath) {
    return url;
  }

  const absTarget = path.resolve(fileDir, targetPath);

  if (absTarget === ctx.docsRoot) {
    return `/${suffix}`;
  }

  if (isSubPath(ctx.docsRoot, absTarget)) {
    return rewriteDocsSubPath(ctx, absTarget, targetPath, suffix);
  }

  if (absTarget === ctx.repoRoot) {
    return `${ctx.repoUrl}/tree/${ctx.branch}${suffix}`;
  }

  if (!isSubPath(ctx.repoRoot, absTarget)) {
    return url;
  }

  const relFromRepo = toPosixPath(path.relative(ctx.repoRoot, absTarget));
  const kind = targetPath.endsWith('/') ? 'tree' : 'blob';
  return `${ctx.repoUrl}/${kind}/${ctx.branch}/${relFromRepo}${suffix}`;
}

function rewriteDocsSubPath(
  ctx: RepoLinksContext,
  absTarget: string,
  targetPath: string,
  suffix: string,
): string {
  const relFromDocs = toPosixPath(path.relative(ctx.docsRoot, absTarget));
  if (relFromDocs === 'README.md' || relFromDocs === 'index.md') {
    return `/${suffix}`;
  }

  if (relFromDocs.endsWith('/index.md')) {
    return `/${relFromDocs.slice(0, -'index.md'.length)}${suffix}`;
  }

  if (relFromDocs.endsWith('.md')) {
    return `/${relFromDocs.slice(0, -3)}/${suffix}`;
  }

  if (relFromDocs.startsWith(`${ctx.assetsSubdir}/`)) {
    return `/${relFromDocs}${suffix}`;
  }

  const kind = targetPath.endsWith('/') ? 'tree' : 'blob';
  const repoPath = [ctx.docsRelFromRepo, relFromDocs].filter(Boolean).join('/');
  return `${ctx.repoUrl}/${kind}/${ctx.branch}/${repoPath}${suffix}`;
}

function rewriteImageUrl(ctx: RepoLinksContext, fileDir: string, url: string): string {
  if (!isRelativeUrl(url)) {
    return url;
  }

  const absTarget = path.resolve(fileDir, url);
  if (!isSubPath(ctx.docsAssetsRoot, absTarget)) {
    return url;
  }

  const relFromDocs = toPosixPath(path.relative(ctx.docsRoot, absTarget));
  return `/${relFromDocs}`;
}

function isRelativeUrl(url: string): boolean {
  return (
    url.length > 0 &&
    !url.startsWith('#') &&
    !url.startsWith('/') &&
    !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(url)
  );
}
