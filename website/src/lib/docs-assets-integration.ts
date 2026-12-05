import fs from 'node:fs/promises';
import type { IncomingMessage, ServerResponse } from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import type { AstroIntegration, AstroUserConfig } from 'astro';

import { isSubPath } from './paths';

export interface DocsAssetsOptions {
  /** Directory containing static docs assets (relative to websiteDir or absolute). */
  assetsDir: string;

  /** URL route prefix to serve and copy assets under. Defaults to '/assets'. */
  routePrefix?: string;

  /** Website root directory used to resolve relative paths. Defaults to process.cwd(). */
  websiteDir?: string;
}

type VitePluginOption = NonNullable<NonNullable<AstroUserConfig['vite']>['plugins']>[number];
type VitePlugin = Extract<VitePluginOption, { name: string }>;

const MIME_TYPES: Record<string, string> = {
  '.svg': 'image/svg+xml',
  '.webp': 'image/webp',
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.gif': 'image/gif',
  '.sha256': 'text/plain; charset=utf-8',
};

export function docsAssetsIntegration(options: DocsAssetsOptions): AstroIntegration {
  const websiteDir = options.websiteDir ?? process.cwd();
  const absAssetsDir = path.resolve(websiteDir, options.assetsDir);
  const routePrefix = `/${(options.routePrefix ?? '/assets').replace(/^\/+|\/+$/g, '')}`;
  const outSubdir = routePrefix.slice(1);

  return {
    name: 'docs-assets-integration',
    hooks: {
      'astro:config:setup': ({ updateConfig }) => {
        updateConfig({
          vite: {
            plugins: [createServeAssetsPlugin(routePrefix, absAssetsDir)],
          },
        });
      },

      'astro:build:done': async ({ dir }) => {
        await copyDocsAssets(absAssetsDir, dir, outSubdir);
      },
    },
  };
}

function createServeAssetsPlugin(routePrefix: string, absAssetsDir: string): VitePlugin {
  return {
    name: 'serve-docs-assets',
    configureServer(server) {
      server.middlewares.use(routePrefix, (req, res, next) => {
        serveDocsAsset(absAssetsDir, req, res, next);
      });
    },
  };
}

function serveDocsAsset(
  absAssetsDir: string,
  req: IncomingMessage,
  res: ServerResponse,
  next: () => void,
): void {
  const rawUrl = req.url?.split('?')[0];
  if (!rawUrl) {
    next();
    return;
  }

  let rel: string;
  try {
    rel = decodeURIComponent(rawUrl).replace(/^\/+/, '');
  } catch {
    next();
    return;
  }

  const filePath = path.resolve(absAssetsDir, rel);
  if (!isSubPath(absAssetsDir, filePath)) {
    next();
    return;
  }

  void fs
    .readFile(filePath)
    .then((content) => {
      const ext = path.extname(filePath).toLowerCase();
      res.setHeader('Content-Type', MIME_TYPES[ext] ?? 'application/octet-stream');
      res.end(content);
    })
    .catch(() => {
      next();
    });
}

async function copyDocsAssets(absAssetsDir: string, dir: URL, outSubdir: string): Promise<void> {
  try {
    await fs.access(absAssetsDir);
  } catch {
    return;
  }

  const outDir = fileURLToPath(dir);
  const dest = path.join(outDir, outSubdir);
  await fs.cp(absAssetsDir, dest, { recursive: true });
}
