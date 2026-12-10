import path from 'node:path';

import type { Definition, Image, Link, Root } from 'mdast';
import { visit } from 'unist-util-visit';

export interface RemarkRepoLinksOptions {
  /** Directory containing repository Markdown docs (relative to websiteDir or absolute). */
  docsDir: string;

  /** Directory containing official plugin crates (relative to websiteDir or absolute). */
  pluginsDir?: string;

  /** Route prefix for official plugin docs. Defaults to 'reference/plugins'. */
  pluginsRoutePrefix?: string;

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

export function remarkRepoLinks(options: RemarkRepoLinksOptions) {
  const websiteDir = options.websiteDir ?? process.cwd();
  const docsRoot = path.resolve(websiteDir, options.docsDir);
  const pluginsRoot = options.pluginsDir ? path.resolve(websiteDir, options.pluginsDir) : undefined;
  const pluginsRoutePrefix = (options.pluginsRoutePrefix ?? 'reference/plugins').replace(
    /^\/+|\/+$/g,
    '',
  );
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
    const isInDocs = isSubPath(docsRoot, absFilePath);
    const isPluginsOverview =
      pluginsRoot !== undefined && isPluginsOverviewPath(pluginsRoot, absFilePath);
    const sourcePluginShort = pluginsRoot
      ? resolvePluginShortName(pluginsRoot, absFilePath)
      : undefined;

    if (!isInDocs && !isPluginsOverview && !sourcePluginShort) {
      return;
    }

    const fileDir = path.dirname(absFilePath);

    const rewriteLinkUrl = (url: string): string => {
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

      if (pluginsRoot) {
        if (absTarget === pluginsRoot || isPluginsOverviewPath(pluginsRoot, absTarget)) {
          return `/${pluginsRoutePrefix}/${suffix}`;
        }

        const targetPluginShort = resolvePluginShortName(pluginsRoot, absTarget);
        if (targetPluginShort) {
          return `/${pluginsRoutePrefix}/${targetPluginShort}/${suffix}`;
        }
      }

      if (absTarget === docsRoot) {
        return `/${suffix}`;
      }

      if (isSubPath(docsRoot, absTarget)) {
        const relFromDocs = toPosixPath(path.relative(docsRoot, absTarget));
        if (relFromDocs === 'README.md' || relFromDocs === 'index.md') {
          return `/${suffix}`;
        }

        if (relFromDocs.endsWith('/index.md')) {
          return `/${relFromDocs.slice(0, -'index.md'.length)}${suffix}`;
        }

        if (relFromDocs.endsWith('.md')) {
          return `/${relFromDocs.slice(0, -3)}/${suffix}`;
        }

        if (relFromDocs.startsWith(`${assetsSubdir}/`)) {
          return `/${relFromDocs}${suffix}`;
        }

        const kind = targetPath.endsWith('/') ? 'tree' : 'blob';
        const repoPath = [docsRelFromRepo, relFromDocs].filter(Boolean).join('/');
        return `${repoUrl}/${kind}/${branch}/${repoPath}${suffix}`;
      }

      if (absTarget === repoRoot) {
        return `${repoUrl}/tree/${branch}${suffix}`;
      }

      if (!isSubPath(repoRoot, absTarget)) {
        return url;
      }

      const relFromRepo = toPosixPath(path.relative(repoRoot, absTarget));
      const kind = targetPath.endsWith('/') ? 'tree' : 'blob';
      return `${repoUrl}/${kind}/${branch}/${relFromRepo}${suffix}`;
    };

    visit(tree, 'link', (node: Link) => {
      node.url = rewriteLinkUrl(node.url);
    });

    visit(tree, 'definition', (node: Definition) => {
      node.url = rewriteLinkUrl(node.url);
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
    const normalizedPath = sourcePluginShort
      ? path.join(contentDocsRoot, pluginsRoutePrefix, `${sourcePluginShort}.md`)
      : isPluginsOverview
        ? path.join(contentDocsRoot, pluginsRoutePrefix, 'index.md')
        : path.join(contentDocsRoot, path.relative(docsRoot, absFilePath));
    file.path = normalizedPath;
    file.history = [normalizedPath];
  };
}

function isPluginsOverviewPath(pluginsRoot: string, absPath: string): boolean {
  return absPath === path.join(pluginsRoot, 'README.md');
}

function resolvePluginShortName(pluginsRoot: string, absPath: string): string | undefined {
  if (!isSubPath(pluginsRoot, absPath)) {
    return undefined;
  }

  const rel = toPosixPath(path.relative(pluginsRoot, absPath));
  const match = /^ox-plugin-([^/]+)\/README\.md$/.exec(rel);
  return match?.[1];
}

function toPosixPath(p: string): string {
  return p.split(path.sep).join('/');
}

function isSubPath(parent: string, child: string): boolean {
  const rel = path.relative(parent, child);
  return rel !== '' && !rel.startsWith('..') && !path.isAbsolute(rel);
}

function isRelativeUrl(url: string): boolean {
  return (
    url.length > 0 &&
    !url.startsWith('#') &&
    !url.startsWith('/') &&
    !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(url)
  );
}
