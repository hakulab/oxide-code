import { docsSchema } from '@astrojs/starlight/schema';
import { defineCollection } from 'astro:content';

import { repoDocsLoader } from './lib/repo-docs-loader';

export const collections = {
  docs: defineCollection({
    loader: repoDocsLoader({
      docsDir: '../docs',
      repoUrl: 'https://github.com/hakulab/oxide-code',
      branch: 'main',
      exclude: ['README.md'],
    }),
    schema: docsSchema(),
  }),
};
