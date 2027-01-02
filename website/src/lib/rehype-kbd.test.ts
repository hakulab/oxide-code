import assert from 'node:assert/strict';
import { describe, it } from 'node:test';

import { rehypeKbd, splitChord } from './rehype-kbd.ts';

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
