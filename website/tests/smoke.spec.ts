import { expect, test } from '@playwright/test';

test.describe('oxide-code docs smoke tests', () => {
  test('landing page renders hero demo and toggles theme', async ({ page }) => {
    const errors: string[] = [];
    page.on('console', (msg) => {
      if (msg.type() === 'error') {
        errors.push(msg.text());
      }
    });
    page.on('pageerror', (err) => errors.push(err.message));

    await page.goto('/');
    await expect(page).toHaveTitle(/oxide-code/);

    const heroImg = page.locator('img[src="/assets/demo/ox-demo.webp"]');
    await expect(heroImg).toBeVisible();
    await expect
      .poll(() => heroImg.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0))
      .toBe(true);

    const themeSelect = page.locator('starlight-theme-select select').first();
    await expect(themeSelect).toHaveValue('auto');

    await themeSelect.selectOption('dark');
    await expect(themeSelect).toHaveValue('dark');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');

    await themeSelect.selectOption('light');
    await expect(themeSelect).toHaveValue('light');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');

    await themeSelect.selectOption('auto');
    await expect(themeSelect).toHaveValue('auto');

    expect(errors).toEqual([]);
  });

  test('pagefind search finds configuration docs', async ({ page }) => {
    await page.goto('/');

    const searchButton = page.locator('site-search button[data-open-modal]').first();
    await searchButton.click();

    const searchInput = page.locator('site-search input').first();
    await searchInput.fill('configuration');

    await expect(
      page.locator('site-search a[href*="reference/core/configuration"]').first(),
    ).toBeVisible({
      timeout: 10_000,
    });
  });

  test('getting-started and themes pages load with WebP previews, source links, and editUrl', async ({
    page,
  }) => {
    const errors: string[] = [];
    page.on('console', (msg) => {
      if (msg.type() === 'error') {
        errors.push(msg.text());
      }
    });
    page.on('pageerror', (err) => errors.push(err.message));

    await page.goto('/guides/getting-started/');
    await expect(page.locator('h1')).toContainText('Getting Started');

    await page.goto('/reference/tui/themes/');
    await expect(page.locator('h1')).toContainText('Themes');

    const themePreviews = page.locator('img[src^="/assets/themes/"]');
    await expect(themePreviews).toHaveCount(4);

    for (let i = 0; i < 4; i++) {
      const img = themePreviews.nth(i);
      await expect
        .poll(() => img.evaluate((el: HTMLImageElement) => el.complete && el.naturalWidth > 0))
        .toBe(true);
    }

    await expect(
      page
        .locator(
          'a[href="https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/themes/catppuccin-mocha.toml"]',
        )
        .first(),
    ).toBeVisible();

    await expect(
      page.locator(
        'a[href="https://github.com/hakulab/oxide-code/edit/main/docs/reference/tui/themes.md"]',
      ),
    ).toBeVisible();

    expect(errors).toEqual([]);
  });

  test('architecture overview renders Mermaid SVG across dark and light theme toggles', async ({
    page,
  }) => {
    const errors: string[] = [];
    page.on('console', (msg) => {
      if (msg.type() === 'error') {
        errors.push(msg.text());
      }
    });
    page.on('pageerror', (err) => errors.push(err.message));

    await page.goto('/architecture/overview/');
    await expect(page.locator('h1')).toContainText('Architecture Overview');

    const expectRenderedMermaid = async () => {
      const svg = page.locator('pre.mermaid[data-processed="true"] svg').first();
      await expect(svg).toBeVisible({ timeout: 15_000 });
      await expect
        .poll(async () => {
          const box = await svg.boundingBox();
          return box ? Math.min(box.width, box.height) : 0;
        })
        .toBeGreaterThan(0);
    };

    await expectRenderedMermaid();

    const themeSelect = page.locator('starlight-theme-select select').first();
    for (const nextTheme of ['dark', 'light'] as const) {
      await themeSelect.selectOption(nextTheme);
      await expect(themeSelect).toHaveValue(nextTheme);
      await expect(page.locator('html')).toHaveAttribute('data-theme', nextTheme);
      await expectRenderedMermaid();
    }

    await themeSelect.selectOption('auto');
    await expect(themeSelect).toHaveValue('auto');
    await expectRenderedMermaid();

    await expect(
      page.locator(
        'a[href="https://github.com/hakulab/oxide-code/edit/main/docs/architecture/overview.md"]',
      ),
    ).toBeVisible();

    expect(errors).toEqual([]);
  });

  test('official plugin README pages render natively with single h1, WebP previews, and editUrl', async ({
    page,
  }) => {
    const errors: string[] = [];
    page.on('console', (msg) => {
      if (msg.type() === 'error') {
        errors.push(msg.text());
      }
    });
    page.on('pageerror', (err) => errors.push(err.message));

    await page.goto('/reference/plugins/');
    await expect(page.locator('h1')).toHaveCount(1);
    await expect(page.locator('h1')).toHaveText('Official Plugins');
    await expect(page.locator('a[href="/reference/plugins/compaction/"]').first()).toBeVisible();
    await expect(
      page.locator('a[href="https://github.com/hakulab/oxide-code/edit/main/plugins/README.md"]'),
    ).toBeVisible();

    const plugins = [
      { short: 'compaction' },
      { short: 'mcp' },
      { short: 'stats', preview: '/assets/plugins/stats-command.webp' },
      { short: 'statusline', preview: '/assets/plugins/statusline-styles.webp' },
    ] as const;

    for (const plugin of plugins) {
      await page.goto(`/reference/plugins/${plugin.short}/`);
      await expect(page.locator('h1')).toHaveCount(1);
      await expect(page.locator('h1')).toHaveText(`ox-plugin-${plugin.short}`);

      if ('preview' in plugin) {
        const img = page.locator(`img[src="${plugin.preview}"]`);
        await expect(img).toBeVisible();
        await expect
          .poll(() => img.evaluate((el: HTMLImageElement) => el.complete && el.naturalWidth > 0))
          .toBe(true);
      }

      await expect(
        page.locator(
          `a[href="https://github.com/hakulab/oxide-code/edit/main/plugins/ox-plugin-${plugin.short}/README.md"]`,
        ),
      ).toBeVisible();
    }

    expect(errors).toEqual([]);
  });
});
