import base from '@hakula139/eslint-config';
import typescript from '@hakula139/eslint-config/typescript';
import astro from 'eslint-plugin-astro';
import { defineConfig } from 'eslint/config';

export default defineConfig(
  {
    ignores: ['.astro/**', 'dist/**', 'playwright-report/**', 'test-results/**'],
  },
  base,
  typescript,
  {
    languageOptions: {
      parserOptions: {
        tsconfigRootDir: import.meta.dirname,
      },
    },
  },
  ...astro.configs.recommended,
);
