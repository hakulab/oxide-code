import fs from 'node:fs/promises';
import path from 'node:path';

import type { Loader, LoaderContext } from 'astro/loaders';
import { glob } from 'astro/loaders';

import { isSubPath, toPosixPath } from './paths';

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
  exclude?: readonly string[];

  /** Website root directory used to resolve relative paths. Defaults to process.cwd(). */
  websiteDir?: string;
}

type FenceMarker = '`' | '~';

export function repoDocsLoader(options: RepoDocsLoaderOptions): Loader {
  const websiteDir = options.websiteDir ?? process.cwd();
  const absDocsDir = path.resolve(websiteDir, options.docsDir);
  const repoRoot = options.repoRoot
    ? path.resolve(websiteDir, options.repoRoot)
    : path.dirname(absDocsDir);
  const localDocsDir = options.localDocsDir ?? './src/content/docs';
  const absLocalDocsDir = path.resolve(websiteDir, localDocsDir);
  const branch = options.branch ?? 'main';
  const repoUrl = options.repoUrl.replace(/\/+$/, '');
  const docsRelFromRepo = toPosixPath(path.relative(repoRoot, absDocsDir));
  const editBase = `${[repoUrl, 'edit', branch, docsRelFromRepo].filter(Boolean).join('/')}/`;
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

  const isLocalEntry = (context: LoaderContext, key: string): boolean => {
    const filePath = context.store.get(key)?.filePath;
    if (!filePath) {
      return false;
    }

    const absPath = path.isAbsolute(filePath) ? filePath : path.resolve(websiteDir, filePath);
    return isSubPath(absLocalDocsDir, absPath);
  };

  return {
    name: 'repo-docs-loader',
    async load(context: LoaderContext) {
      const localStore = createScopedStore(context.store, (key) => isLocalEntry(context, key));
      await localLoader.load({
        ...context,
        store: localStore,
      });

      const repoStore = createScopedStore(context.store, (key) => !isLocalEntry(context, key));
      await repoLoader.load({
        ...context,
        store: repoStore,
        parseData: async (props) => {
          const data = await enrichRepoDocData(
            props.data,
            props.id,
            props.filePath,
            websiteDir,
            absDocsDir,
            editBase,
          );
          return context.parseData({ ...props, data } as typeof props);
        },
      });
    },
  };
}

function createScopedStore(
  store: LoaderContext['store'],
  canDelete: (key: string) => boolean,
): LoaderContext['store'] {
  return {
    ...store,
    clear: () => undefined,
    delete: (key: string) => {
      if (canDelete(key)) {
        store.delete(key);
      }
    },
  };
}

async function enrichRepoDocData(
  data: Record<string, unknown>,
  id: string,
  filePath: string | undefined,
  websiteDir: string,
  absDocsDir: string,
  editBase: string,
): Promise<Record<string, unknown>> {
  const enriched: Record<string, unknown> = { ...data };
  if (!filePath) {
    return enriched;
  }

  const absPath = path.isAbsolute(filePath) ? filePath : path.resolve(websiteDir, filePath);
  const rel = toPosixPath(path.relative(absDocsDir, absPath));
  enriched.editUrl ??= `${editBase}${rel}`;

  if (!enriched.title || !enriched.description) {
    const raw = await fs.readFile(absPath, 'utf-8');
    const { title, description } = extractMetadata(raw, path.basename(id));
    enriched.title ??= title;
    if (description) {
      enriched.description ??= description;
    }
  }

  return enriched;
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
  let headingFence: FenceMarker | undefined;

  for (let i = 0; i < lines.length; i++) {
    const trimmed = (lines[i] ?? '').trim();
    const fence = updateFenceMarker(trimmed, headingFence);
    headingFence = fence.activeFence;
    if (fence.isFenceLine || headingFence) {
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
  let bodyFence: FenceMarker | undefined;

  for (const line of bodyLines) {
    const trimmed = line.trim();
    const fence = updateFenceMarker(trimmed, bodyFence);
    bodyFence = fence.activeFence;
    if (fence.isFenceLine) {
      if (paragraphLines.length > 0) {
        break;
      }
      continue;
    }

    if (bodyFence) {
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

function updateFenceMarker(
  trimmedLine: string,
  activeFence: FenceMarker | undefined,
): { activeFence: FenceMarker | undefined; isFenceLine: boolean } {
  const fenceChar: FenceMarker | undefined = trimmedLine.startsWith('```')
    ? '`'
    : trimmedLine.startsWith('~~~')
      ? '~'
      : undefined;

  if (!fenceChar) {
    return { activeFence, isFenceLine: false };
  }

  if (!activeFence) {
    return { activeFence: fenceChar, isFenceLine: true };
  }

  if (activeFence === fenceChar) {
    return { activeFence: undefined, isFenceLine: true };
  }

  return { activeFence, isFenceLine: false };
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
