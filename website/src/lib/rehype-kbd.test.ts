import assert from 'node:assert/strict';
import { describe, it } from 'node:test';

import { rehypeKbd, splitChord } from './rehype-kbd.ts';

await describe('rehypeKbd', async () => {
  const transform = rehypeKbd();

  await it('splits chord syntax inside raw-node triples', () => {
    const tree = {
      type: 'root',
      children: [
        {
          type: 'element',
          tagName: 'p',
          properties: {},
          children: [
            { type: 'raw', value: '<kbd>' },
            { type: 'text', value: 'Ctrl+Shift+P' },
            { type: 'raw', value: '</kbd>' },
          ],
        },
      ],
    };

    transform(tree);

    assert.deepStrictEqual(tree.children[0]?.children, [
      {
        type: 'element',
        tagName: 'span',
        properties: { className: ['kbd-chord'] },
        children: [
          {
            type: 'element',
            tagName: 'kbd',
            properties: {},
            children: [{ type: 'text', value: 'Ctrl' }],
          },
          {
            type: 'element',
            tagName: 'span',
            properties: { className: ['kbd-sep'], ariaHidden: 'true' },
            children: [{ type: 'text', value: '+' }],
          },
          {
            type: 'element',
            tagName: 'kbd',
            properties: {},
            children: [{ type: 'text', value: 'Shift' }],
          },
          {
            type: 'element',
            tagName: 'span',
            properties: { className: ['kbd-sep'], ariaHidden: 'true' },
            children: [{ type: 'text', value: '+' }],
          },
          {
            type: 'element',
            tagName: 'kbd',
            properties: {},
            children: [{ type: 'text', value: 'P' }],
          },
        ],
      },
    ]);
  });

  await it('converts single-key raw-node triples without wrapping in .kbd-chord', () => {
    const tree = {
      type: 'root',
      children: [
        { type: 'raw', value: '<kbd>' },
        { type: 'text', value: 'Esc' },
        { type: 'raw', value: '</kbd>' },
      ],
    };

    transform(tree);

    assert.deepStrictEqual(tree.children, [
      {
        type: 'element',
        tagName: 'kbd',
        properties: {},
        children: [{ type: 'text', value: 'Esc' }],
      },
    ]);
  });

  await it('handles single raw nodes containing literal plus chords', () => {
    const tree = {
      type: 'root',
      children: [{ type: 'raw', value: '<kbd>Ctrl++</kbd>' }],
    };

    transform(tree);

    assert.deepStrictEqual(tree.children, [
      {
        type: 'element',
        tagName: 'span',
        properties: { className: ['kbd-chord'] },
        children: [
          {
            type: 'element',
            tagName: 'kbd',
            properties: {},
            children: [{ type: 'text', value: 'Ctrl' }],
          },
          {
            type: 'element',
            tagName: 'span',
            properties: { className: ['kbd-sep'], ariaHidden: 'true' },
            children: [{ type: 'text', value: '+' }],
          },
          {
            type: 'element',
            tagName: 'kbd',
            properties: {},
            children: [{ type: 'text', value: '+' }],
          },
        ],
      },
    ]);
  });

  await it('expands mixed inline raw nodes containing multiple kbd tags', () => {
    const tree = {
      type: 'root',
      children: [{ type: 'raw', value: 'Press <kbd>Ctrl+C</kbd> or <kbd>Esc</kbd>.' }],
    };

    transform(tree);

    assert.deepStrictEqual(tree.children, [
      { type: 'raw', value: 'Press ' },
      {
        type: 'element',
        tagName: 'span',
        properties: { className: ['kbd-chord'] },
        children: [
          {
            type: 'element',
            tagName: 'kbd',
            properties: {},
            children: [{ type: 'text', value: 'Ctrl' }],
          },
          {
            type: 'element',
            tagName: 'span',
            properties: { className: ['kbd-sep'], ariaHidden: 'true' },
            children: [{ type: 'text', value: '+' }],
          },
          {
            type: 'element',
            tagName: 'kbd',
            properties: {},
            children: [{ type: 'text', value: 'C' }],
          },
        ],
      },
      { type: 'raw', value: ' or ' },
      {
        type: 'element',
        tagName: 'kbd',
        properties: {},
        children: [{ type: 'text', value: 'Esc' }],
      },
      { type: 'raw', value: '.' },
    ]);
  });

  await it('decodes HTML character references inside inline raw kbd tags', () => {
    const tree = {
      type: 'root',
      children: [{ type: 'raw', value: '<div><kbd>Ctrl+&lt;</kbd></div>' }],
    };

    transform(tree);

    assert.deepStrictEqual(tree.children, [
      { type: 'raw', value: '<div>' },
      {
        type: 'element',
        tagName: 'span',
        properties: { className: ['kbd-chord'] },
        children: [
          {
            type: 'element',
            tagName: 'kbd',
            properties: {},
            children: [{ type: 'text', value: 'Ctrl' }],
          },
          {
            type: 'element',
            tagName: 'span',
            properties: { className: ['kbd-sep'], ariaHidden: 'true' },
            children: [{ type: 'text', value: '+' }],
          },
          {
            type: 'element',
            tagName: 'kbd',
            properties: {},
            children: [{ type: 'text', value: '<' }],
          },
        ],
      },
      { type: 'raw', value: '</div>' },
    ]);
  });

  await it('splits parsed HAST kbd elements and preserves single literal plus', () => {
    const tree = {
      type: 'root',
      children: [
        {
          type: 'element',
          tagName: 'kbd',
          properties: {},
          children: [{ type: 'text', value: 'Alt+O' }],
        },
        {
          type: 'element',
          tagName: 'kbd',
          properties: {},
          children: [{ type: 'text', value: '+' }],
        },
      ],
    };

    transform(tree);

    assert.deepStrictEqual(tree.children, [
      {
        type: 'element',
        tagName: 'span',
        properties: { className: ['kbd-chord'] },
        children: [
          {
            type: 'element',
            tagName: 'kbd',
            properties: {},
            children: [{ type: 'text', value: 'Alt' }],
          },
          {
            type: 'element',
            tagName: 'span',
            properties: { className: ['kbd-sep'], ariaHidden: 'true' },
            children: [{ type: 'text', value: '+' }],
          },
          {
            type: 'element',
            tagName: 'kbd',
            properties: {},
            children: [{ type: 'text', value: 'O' }],
          },
        ],
      },
      {
        type: 'element',
        tagName: 'kbd',
        properties: {},
        children: [{ type: 'text', value: '+' }],
      },
    ]);
  });

  await it('leaves unmatched, empty, attributed, and non-text kbd nodes untouched', () => {
    const unmatched = [
      { type: 'raw', value: '<kbd>' },
      { type: 'text', value: 'Ctrl+C' },
    ];
    const emptyRaw = [
      { type: 'raw', value: '<kbd>' },
      { type: 'raw', value: '</kbd>' },
    ];
    const attributed = { type: 'raw', value: '<kbd class="custom">Ctrl+C</kbd>' };
    const nestedKbd = {
      type: 'element',
      tagName: 'kbd',
      properties: {},
      children: [
        {
          type: 'element',
          tagName: 'span',
          properties: {},
          children: [{ type: 'text', value: 'Ctrl+C' }],
        },
      ],
    };
    const tree = {
      type: 'root',
      children: [...unmatched, ...emptyRaw, attributed, nestedKbd],
    };

    const expected = structuredClone(tree.children);
    transform(tree);

    assert.deepStrictEqual(tree.children, expected);
  });

  await it('is idempotent when run twice over transformed chords', () => {
    const tree = {
      type: 'root',
      children: [{ type: 'raw', value: '<kbd>Ctrl+Shift+P</kbd>' }],
    };

    transform(tree);
    const afterFirst = structuredClone(tree.children);
    transform(tree);

    assert.deepStrictEqual(tree.children, afterFirst);
  });

  await it('leaves non-kbd elements untouched', () => {
    const codeNode = {
      type: 'element',
      tagName: 'code',
      properties: {},
      children: [{ type: 'text', value: 'Ctrl+Shift+P' }],
    };
    const tree = {
      type: 'root',
      children: [codeNode],
    };

    transform(tree);

    assert.deepStrictEqual(tree.children, [codeNode]);
  });
});

await describe('splitChord', async () => {
  const cases = [
    { input: 'Esc', expected: ['Esc'] },
    { input: '+', expected: ['+'] },
    { input: 'Ctrl+C', expected: ['Ctrl', 'C'] },
    { input: 'Ctrl+Shift+P', expected: ['Ctrl', 'Shift', 'P'] },
    { input: 'Ctrl++', expected: ['Ctrl', '+'] },
    { input: 'Ctrl+Shift++', expected: ['Ctrl', 'Shift', '+'] },
    { input: 'Ctrl+Shift+-', expected: ['Ctrl', 'Shift', '-'] },
    { input: 'Ctrl+_', expected: ['Ctrl', '_'] },
  ] as const;

  for (const { input, expected } of cases) {
    await it(`splits "${input}"`, () => {
      assert.deepStrictEqual(splitChord(input), [...expected]);
    });
  }
});
