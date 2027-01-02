import assert from 'node:assert/strict';
import { describe, it } from 'node:test';

import type { HastElement, HastNode, HastRaw, HastText } from './hast.ts';
import { rehypeKbd } from './rehype-kbd.ts';

await describe('rehypeKbd', async () => {
  const cases: readonly {
    name: string;
    input: HastNode[];
    expected: HastNode[];
  }[] = [
    {
      name: 'raw-node triple chord nested in an element',
      input: [el('p', [raw('<kbd>'), text('Ctrl+Shift+P'), raw('</kbd>')])],
      expected: [el('p', [chord('Ctrl', 'Shift', 'P')])],
    },
    {
      name: 'single-key raw-node triple without .kbd-chord wrapper',
      input: [raw('<kbd>'), text('Esc'), raw('</kbd>')],
      expected: [kbd('Esc')],
    },
    {
      name: 'inline raw node with multiple tags, HTML entity, and literal plus',
      input: [raw('Press <kbd>Ctrl++</kbd>, <kbd>Ctrl+&lt;</kbd>, or <kbd>Esc</kbd>.')],
      expected: [
        raw('Press '),
        chord('Ctrl', '+'),
        raw(', '),
        chord('Ctrl', '<'),
        raw(', or '),
        kbd('Esc'),
        raw('.'),
      ],
    },
    {
      name: 'parsed HAST kbd elements preserving single literal plus',
      input: [kbd('Alt+O'), kbd('+')],
      expected: [chord('Alt', 'O'), kbd('+')],
    },
  ];

  for (const { name, input, expected } of cases) {
    await it(`transforms ${name}`, () => {
      assert.deepStrictEqual(run(input), expected);
    });
  }

  await it('leaves non-kbd, unmatched, empty, attributed, and nested kbd nodes untouched', () => {
    const input: HastNode[] = [
      el('code', [text('Ctrl+Shift+P')]),
      raw('<kbd>'),
      text('Ctrl+C'),
      raw('<kbd>'),
      raw('</kbd>'),
      raw('<kbd class="custom">Ctrl+C</kbd>'),
      el('kbd', [el('span', [text('Ctrl+C')])]),
    ];
    const expected = structuredClone(input);

    assert.deepStrictEqual(run(input), expected);
  });

  await it('is idempotent when run twice over transformed chords', () => {
    const once = run([raw('<kbd>Ctrl+Shift+P</kbd>')]);
    const expected = structuredClone(once);

    assert.deepStrictEqual(run(once), expected);
  });
});

function run(children: HastNode[]): HastNode[] {
  const tree = {
    type: 'root',
    children,
  };
  rehypeKbd()(tree);
  return tree.children;
}

function chord(...keys: string[]): HastElement {
  const sep: HastElement = {
    type: 'element',
    tagName: 'span',
    properties: {
      className: ['kbd-sep'],
      ariaHidden: 'true',
    },
    children: [text('+')],
  };

  return {
    type: 'element',
    tagName: 'span',
    properties: {
      className: ['kbd-chord'],
    },
    children: keys.flatMap((key, index) => (index > 0 ? [sep, kbd(key)] : [kbd(key)])),
  };
}

function kbd(value: string): HastElement {
  return el('kbd', [text(value)]);
}

function el(tagName: string, children: HastNode[]): HastElement {
  return {
    type: 'element',
    tagName,
    properties: {},
    children,
  };
}

function raw(value: string): HastRaw {
  return {
    type: 'raw',
    value,
  };
}

function text(value: string): HastText {
  return {
    type: 'text',
    value,
  };
}
