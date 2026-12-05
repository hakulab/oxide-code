import fs from 'node:fs/promises';
import path from 'node:path';

import type { Loader, LoaderContext } from 'astro/loaders';
import { glob } from 'astro/loaders';

export interface RepoDocsLoaderOptions {
  /** Directory containing repository Markdown docs (relative to website root or absolute). */
  docsDir: string;
  /** Repository root directory (relative to websiteDir or absolute). Defaults to parent of docsDir. */
  repoRoot?: string;
  /** Directory containing local Starlight pages such as index.mdx. Defaults to './src/content/docs'. */
  localDocsDir?: string;
  /** Repository web URL used to build editUrl links (e.g. 'https://github.com/owner/repo'). */
  repoUrl: string;
  /** Default branch name for editUrl links. Defaults to 'main'. */
  branch?: string;
  /** Glob patterns (without leading '!') to exclude from docsDir. Defaults to ['README.md']. */
  exclude?: string[];
  /** Website root directory used to resolve relative paths. Defaults to process.cwd(). */
  websiteDir?: string;
}

function toPosixPath(p: string): string {
  return p.split(path.sep).join('/');
}

function stripInlineMarkdown(text: string): string {
  return text
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
    .replace(/`([^`]+)`/g, '$1')
    .replace(/\*\*([^*]+)\*\*/g, '$1')
    .replace(/__([^_]+)__/g, '$1')
    .replace(/\*([^*]+)\*/g, '$1')
    .replace(/_([^_]+)_/g, '$1')
    .replace(/\s+/g, ' ')
    .trim();
}

function extractMetadata(
  raw: string,
  fallbackTitle: string,
): {
  title: string;
  description: string;
} {
  const normalized = raw.replace(/\r\n/g, '\n');
  const allLines = normalized.split('\n');

  let contentStart = 0;
  if (allLines[0]?.trim() === '---') {
    for (let i = 1; i < allLines.length; i++) {
      if (allLines[i]?.trim() === '---') {
        contentStart = i + 1;
        break;
      }
    }
  }
  const lines = allLines.slice(contentStart);

  let title = fallbackTitle;
  let h1Index = -1;
  let inHeadingFence = false;

  for (let i = 0; i < lines.length; i++) {
    const trimmed = (lines[i] ?? '').trim();
    if (trimmed.startsWith('```') || trimmed.startsWith('~~~')) {
      inHeadingFence = !inHeadingFence;
      continue;
    }
    if (inHeadingFence) {
      continue;
    }
    const match = /^#\s+(.+?)\s*$/.exec(lines[i] ?? '');
    if (match?.[1]) {
      title = stripInlineMarkdown(match[1]);
      h1Index = i;
      break;
    }
  }

  const bodyLines =
    h1Index >= 0 ? [...lines.slice(0, h1Index), ...lines.slice(h1Index + 1)] : lines;
  const paragraphLines: string[] = [];
  let inCodeFence = false;

  for (const line of bodyLines) {
    const trimmed = line.trim();
    if (trimmed.startsWith('```')) {
      inCodeFence = !inCodeFence;
      if (paragraphLines.length > 0) {
        break;
      }
      continue;
    }
    if (inCodeFence) {
      continue;
    }
    if (trimmed === '') {
      if (paragraphLines.length > 0) {
        break;
      }
      continue;
    }
    if (
      trimmed.startsWith('#') ||
      trimmed.startsWith('|') ||
      trimmed.startsWith('>') ||
      trimmed.startsWith('- ') ||
      trimmed.startsWith('* ') ||
      trimmed.startsWith('![')
    ) {
      if (paragraphLines.length > 0) {
        break;
      }
      continue;
    }
    paragraphLines.push(trimmed);
  }

  return {
    title,
    description: stripInlineMarkdown(paragraphLines.join(' ')),
  };
}

export function repoDocsLoader(options: RepoDocsLoaderOptions): Loader {
  const websiteDir = options.websiteDir ?? process.cwd();
  const absDocsDir = path.resolve(websiteDir, options.docsDir);
  const repoRoot = options.repoRoot
    ? path.resolve(websiteDir, options.repoRoot)
    : path.dirname(absDocsDir);
  const localDocsDir = options.localDocsDir ?? './src/content/docs';
  const branch = options.branch ?? 'main';
  const repoUrl = options.repoUrl.replace(/\/+$/, '');
  const docsRelFromRepo = toPosixPath(path.relative(repoRoot, absDocsDir));
  const editBase = `${repoUrl}/edit/${branch}/${docsRelFromRepo}/`;
  const excludePatterns = (options.exclude ?? ['README.md']).map((pattern) =>
    pattern.startsWith('!') ? pattern : `!${pattern}`,
  );

  const localLoader = glob({
    pattern: '**/*.{md,mdx}',
    base: localDocsDir,
  });

  const repoLoader = glob({
    pattern: ['**/*.md', ...excludePatterns],
    base: options.docsDir,
  });

  return {
    name: 'repo-docs-loader',
    async load(context: LoaderContext) {
      await localLoader.load(context);

      const localKeys = new Set(context.store.keys());

      const wrappedStore: LoaderContext['store'] = {
        ...context.store,
        clear: () => undefined,
        delete: (key: string) => {
          if (localKeys.has(key)) {
            return;
          }
          context.store.delete(key);
        },
      };

      const wrappedContext: LoaderContext = {
        ...context,
        store: wrappedStore,
        parseData: async (props) => {
          const data: Record<string, unknown> = { ...props.data };
          if (props.filePath) {
            const absPath = path.isAbsolute(props.filePath)
              ? props.filePath
              : path.resolve(websiteDir, props.filePath);
            const rel = toPosixPath(path.relative(absDocsDir, absPath));
            data.editUrl ??= `${editBase}${rel}`;

            if (!data.title) {
              const raw = await fs.readFile(absPath, 'utf-8');
              const { title, description } = extractMetadata(raw, path.basename(props.id));
              data.title = title;
              if (description) {
                data.description ??= description;
              }
            }
          }
          return context.parseData({ ...props, data } as typeof props);
        },
      };

      await repoLoader.load(wrappedContext);
    },
  };
}
