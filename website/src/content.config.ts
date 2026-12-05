import { docsSchema } from '@astrojs/starlight/schema';
import { defineCollection } from 'astro:content';
import type { Loader } from 'astro/loaders';
import { glob } from 'astro/loaders';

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
  },
};

export const collections = {
  docs: defineCollection({
    loader: docsLoader,
    schema: docsSchema(),
  }),
};
