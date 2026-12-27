"""Render a standalone HTML report in light and dark schemes via headless Chromium."""

import sys
from pathlib import Path

from playwright.sync_api import sync_playwright


def main() -> int:
    if len(sys.argv) != 4:
        print(
            'usage: render-html-preview.py <html_path> <light_png> <dark_png>',
            file=sys.stderr,
        )
        return 2

    render_report(Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3]))
    return 0


def render_report(html_path: Path, light_png: Path, dark_png: Path) -> None:
    uri = html_path.resolve().as_uri()
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch()
        try:
            for scheme, out_path in (('light', light_png), ('dark', dark_png)):
                context = browser.new_context(
                    viewport={'width': 1440, 'height': 900},
                    device_scale_factor=2,
                    color_scheme=scheme,
                )
                page = context.new_page()
                page.goto(uri, wait_until='networkidle')
                page.evaluate('() => document.fonts.ready')
                page.evaluate(
                    '() => new Promise('
                    'r => requestAnimationFrame(() => requestAnimationFrame(r))'
                    ')'
                )
                page.screenshot(path=str(out_path), full_page=True)
                context.close()
        finally:
            browser.close()


if __name__ == '__main__':
    raise SystemExit(main())
