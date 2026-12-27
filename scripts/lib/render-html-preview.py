"""Render a standalone HTML report in light and dark schemes via headless Chromium."""

import argparse
from pathlib import Path


WAIT_TWO_FRAMES_JS = """\
() =>
  new Promise((resolve) =>
    requestAnimationFrame(() => requestAnimationFrame(resolve)),
  )
"""


def main() -> int:
    args = parse_args()
    render_report(args.input, args.light_out, args.dark_out)
    return 0


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        '--input',
        type=Path,
        required=True,
        help='Path to the input HTML report.',
    )
    parser.add_argument(
        '--light-out',
        type=Path,
        required=True,
        help='Output PNG path for the light color scheme.',
    )
    parser.add_argument(
        '--dark-out',
        type=Path,
        required=True,
        help='Output PNG path for the dark color scheme.',
    )
    return parser.parse_args()


def render_report(html_path: Path, light_png: Path, dark_png: Path) -> None:
    from playwright.sync_api import sync_playwright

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
                page.evaluate(WAIT_TWO_FRAMES_JS)
                page.screenshot(path=str(out_path), full_page=True)
                context.close()
        finally:
            browser.close()


if __name__ == '__main__':
    raise SystemExit(main())
