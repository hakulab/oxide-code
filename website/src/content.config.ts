import { readdir, readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { docsSchema } from '@astrojs/starlight/schema';
import { defineCollection } from 'astro:content';
import type { Loader, LoaderContext } from 'astro/loaders';
import { glob } from 'astro/loaders';

const REPO_URL = 'https://github.com/hakulab/oxide-code';
const BRANCH = 'main';
const PLUGINS_ROUTE_PREFIX = 'reference/plugins';
const PLUGIN_DIR_PREFIX = 'ox-plugin-';
const PLUGINS_OVERVIEW_DESCRIPTION =
  'Shipped official plugins, auto-enable rules, and configuration for oxide-code.';

const localDocs = glob({ pattern: '**/*.{md,mdx}', base: './src/content/docs' });
const repoDocs = glob({ pattern: ['**/*.md', '!README.md'], base: '../docs' });

const docsLoader: Loader = {
  name: 'oxide-docs-loader',
  async load(context) {
    await localDocs.load(context);
    const localIds = new Set(context.store.keys());

    await repoDocs.load({
      ...context,
      store: {
        ...context.store,
        clear: () => undefined,
        delete: (key) => {
          if (!localIds.has(key)) {
            context.store.delete(key);
          }
        },
      },
    });

    await loadPluginReadmes(context, localIds);
  },
};

async function loadPluginReadmes(context: LoaderContext, localIds: Set<string>): Promise<void> {
  const pluginsRoot = fileURLToPath(new URL('../plugins', context.config.root));
  const entries = await readdir(pluginsRoot, { withFileTypes: true });
  const pluginDirs = entries
    .filter((entry) => entry.isDirectory() && entry.name.startsWith(PLUGIN_DIR_PREFIX))
    .map((entry) => entry.name)
    .sort((a, b) => a.localeCompare(b));

  const loadedPluginIds = new Set<string>();

  const absOverviewPath = path.join(pluginsRoot, 'README.md');
  const rawOverview = await readOptionalFile(absOverviewPath);
  if (rawOverview !== undefined) {
    const { title, body } = extractLeadingHeading(rawOverview, 'Official Plugins');
    const id = PLUGINS_ROUTE_PREFIX;
    const filePath = '../plugins/README.md';
    const editUrl = `${REPO_URL}/edit/${BRANCH}/plugins/README.md`;
    const digest = context.generateDigest(rawOverview);

    const data = await context.parseData({
      id,
      data: {
        title,
        description: PLUGINS_OVERVIEW_DESCRIPTION,
        sidebar: {
          label: 'Overview',
          order: 0,
        },
        editUrl,
      },
      filePath,
    });
    const rendered = await context.renderMarkdown(body, {
      fileURL: pathToFileURL(absOverviewPath),
    });

    context.store.set({
      id,
      data,
      body,
      filePath,
      rendered,
      digest,
    });
    loadedPluginIds.add(id);
  }

  for (const dirName of pluginDirs) {
    const short = dirName.slice(PLUGIN_DIR_PREFIX.length);
    const absReadmePath = path.join(pluginsRoot, dirName, 'README.md');
    const absCargoPath = path.join(pluginsRoot, dirName, 'Cargo.toml');

    const rawReadme = await readOptionalFile(absReadmePath);
    if (rawReadme === undefined) {
      continue;
    }

    const rawCargoToml = (await readOptionalFile(absCargoPath)) ?? '';
    const { title, body } = extractLeadingHeading(rawReadme, dirName);
    const description = extractCargoDescription(rawCargoToml);

    const id = `${PLUGINS_ROUTE_PREFIX}/${short}`;
    const filePath = `../plugins/${dirName}/README.md`;
    const editUrl = `${REPO_URL}/edit/${BRANCH}/plugins/${dirName}/README.md`;
    const digest = context.generateDigest(`${rawReadme}\0${rawCargoToml}`);

    const data = await context.parseData({
      id,
      data: {
        title,
        ...(description ? { description } : {}),
        editUrl,
      },
      filePath,
    });
    const rendered = await context.renderMarkdown(body, {
      fileURL: pathToFileURL(absReadmePath),
    });

    context.store.set({
      id,
      data,
      body,
      filePath,
      rendered,
      digest,
    });
    loadedPluginIds.add(id);
  }

  for (const [key, entry] of context.store.entries()) {
    if (
      (key === PLUGINS_ROUTE_PREFIX || key.startsWith(`${PLUGINS_ROUTE_PREFIX}/`)) &&
      !localIds.has(key) &&
      !loadedPluginIds.has(key) &&
      entry.filePath?.startsWith('../plugins/')
    ) {
      context.store.delete(key);
    }
  }
}

async function readOptionalFile(absPath: string): Promise<string | undefined> {
  try {
    return await readFile(absPath, 'utf8');
  } catch (error) {
    if (error instanceof Error && 'code' in error && error.code === 'ENOENT') {
      return undefined;
    }

    throw error;
  }
}

function extractLeadingHeading(
  markdown: string,
  fallbackTitle: string,
): { title: string; body: string } {
  const match = /^\uFEFF?#\s+(.+?)\r?\n/.exec(markdown);
  const heading = match?.[1]?.trim();
  if (!match || !heading) {
    return { title: fallbackTitle, body: markdown };
  }

  const title = heading.replace(/^`(.+)`$/, '$1');
  const body = markdown.slice(match[0].length).replace(/^(?:\r?\n)+/, '');
  return { title, body };
}

function extractCargoDescription(cargoToml: string): string | undefined {
  let inPackage = false;

  for (const line of cargoToml.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (trimmed.startsWith('[')) {
      inPackage = trimmed === '[package]';
      continue;
    }

    if (inPackage) {
      const doubleQuoted = /^description\s*=\s*"((?:\\.|[^"\\])*)"/.exec(trimmed);
      if (doubleQuoted?.[1] !== undefined) {
        const parsed: unknown = JSON.parse(`"${doubleQuoted[1]}"`);
        return typeof parsed === 'string' && parsed.length > 0 ? parsed : undefined;
      }

      const singleQuoted = /^description\s*=\s*'([^']*)'/.exec(trimmed);
      if (singleQuoted?.[1]) {
        return singleQuoted[1];
      }
    }
  }

  return undefined;
}

export const collections = {
  docs: defineCollection({
    loader: docsLoader,
    schema: docsSchema(),
  }),
};
