import { docsSchema } from '@astrojs/starlight/schema';
import { defineCollection } from 'astro:content';

import { repoDocsLoader } from './lib/repo-docs-loader';
import { SITE_CONFIG } from './site.config';

export const collections = {
  docs: defineCollection({
    loader: repoDocsLoader({
      docsDir: SITE_CONFIG.docsDir,
      repoRoot: SITE_CONFIG.repoRoot,
      repoUrl: SITE_CONFIG.repoUrl,
      branch: SITE_CONFIG.branch,
      exclude: SITE_CONFIG.exclude,
    }),
    schema: docsSchema(),
  }),
};
