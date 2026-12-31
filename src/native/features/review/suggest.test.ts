import { describe, expect, it } from 'vitest';
import { blockLines } from './compose';
import { editedRegion, suggestionBlock } from './suggest';

describe('suggestionBlock', () => {
  it('covers the anchored line and the lines above it', () => {
    expect(suggestionBlock('a\nb', 1)).toBe('```suggestion:-1+0\na\nb\n```');
    expect(suggestionBlock('x', 0)).toBe('```suggestion:-0+0\nx\n```');
  });

  it('has no body when the lines are removed', () => {
    expect(suggestionBlock(null, 2)).toBe('```suggestion:-2+0\n```');
  });

  it('has one blank body line for a blank line', () => {
    expect(suggestionBlock('', 0)).toBe('```suggestion:-0+0\n\n```');
  });

  it('outgrows the fences in the replacement', () => {
    expect(suggestionBlock('```sh\nls\n```', 0)).toBe('````suggestion:-0+0\n```sh\nls\n```\n````');
    expect(suggestionBlock('a ```` b', 0)).toBe('```suggestion:-0+0\na ```` b\n```');
  });
});

describe('blockLines', () => {
  const selected = (text: string | null) => {
    const block = suggestionBlock(text, 0);
    const [from, to] = blockLines(block, 3);
    return [`hi\n${block}`.slice(from, to), `hi\n${block}`.slice(to)];
  };

  it('spans the suggested lines', () => {
    expect(selected('a\nb')).toEqual(['a\nb', '\n```']);
    expect(selected('```')).toEqual(['```', '\n````']);
  });

  it('is a caret on the blank line, or before the closing fence without a body', () => {
    expect(selected('')).toEqual(['', '\n```']);
    expect(selected(null)).toEqual(['', '```']);
  });
});

describe('editedRegion', () => {
  it('is null when nothing changed, CRLF included', () => {
    expect(editedRegion('a\nb\nc', 'a\nb\nc')).toBeNull();
    expect(editedRegion('a\r\nb', 'a\nb')).toBeNull();
  });

  it('finds a changed block', () => {
    expect(editedRegion('a\nb\nc\nd', 'a\nX\nY\nd')).toEqual({ startLine: 2, endLine: 3, replacement: 'X\nY' });
  });

  it('finds a block that grows or shrinks', () => {
    expect(editedRegion('a\nb\nc', 'a\nX\nY\nZ\nc')).toEqual({ startLine: 2, endLine: 2, replacement: 'X\nY\nZ' });
    expect(editedRegion('a\nb\nc\nd', 'a\nd')).toEqual({ startLine: 2, endLine: 3, replacement: null });
  });

  it('tells a blanked line from a deleted one', () => {
    expect(editedRegion('a\nb\nc', 'a\n\nc')).toEqual({ startLine: 2, endLine: 2, replacement: '' });
    expect(editedRegion('a\nb\nc', 'a\nc')).toEqual({ startLine: 2, endLine: 2, replacement: null });
    expect(editedRegion('a\nb', '')).toEqual({ startLine: 1, endLine: 2, replacement: null });
  });

  it('spans disjoint edits', () => {
    expect(editedRegion('a\nb\nc\nd', 'A\nb\nc\nD')).toEqual({ startLine: 1, endLine: 4, replacement: 'A\nb\nc\nD' });
  });

  it('grows a pure insertion to an existing line', () => {
    expect(editedRegion('a\nb\nc', 'a\nX\nb\nc')).toEqual({ startLine: 1, endLine: 1, replacement: 'a\nX' });
    expect(editedRegion('a\nb', 'X\na\nb')).toEqual({ startLine: 1, endLine: 1, replacement: 'X\na' });
  });
});
