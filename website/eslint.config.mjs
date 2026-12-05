import base from '@hakula139/eslint-config';
import typescript from '@hakula139/eslint-config/typescript';
import { defineConfig } from 'eslint/config';

export default defineConfig(
  {
    ignores: ['.astro/**', 'dist/**', 'playwright-report/**', 'test-results/**'],
  },
  base,
  typescript,
);
