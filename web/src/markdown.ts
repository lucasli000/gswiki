/**
 * Markdown renderer for the reading view.
 *
 * Content is the user's own files, but it is still untrusted input: every text
 * node is escaped before markup is applied, so a document can never inject HTML
 * or script into the workbench.
 *
 * The grammar is deliberately small and predictable rather than fully
 * CommonMark: the corpus comes from real notes and exports, so what matters is
 * handling the constructs that actually appear (tables, nested lists, task
 * lists, fenced code, images, autolinks) without ever producing broken markup.
 */

const ESCAPES: Record<string, string> = {
  '&': '&amp;',
  '<': '&lt;',
  '>': '&gt;',
  '"': '&quot;',
  "'": '&#39;',
};

export function escapeHtml(text: string): string {
  return text.replace(/[&<>"']/g, (char) => ESCAPES[char] ?? char);
}

/** Render inline markdown: code, emphasis, links, images, strikethrough. */
function inline(text: string): string {
  // Inline code first so its content is not re-processed as emphasis.
  const codes: string[] = [];
  let out = text.replace(/`([^`]+)`/g, (_match, code: string) => {
    codes.push(`<code>${escapeHtml(code)}</code>`);
    return `\u0000${codes.length - 1}\u0000`;
  });

  out = escapeHtml(out);

  // Images before links: `![alt](src)` would otherwise match the link pattern.
  out = out.replace(
    /!\[([^\]]*)\]\(([^)\s]+)(?:\s+&quot;([^&]*)&quot;)?\)/g,
    (_match, alt: string, src: string, title?: string) =>
      `<img src="${src}" alt="${alt}"${title ? ` title="${title}"` : ''} loading="lazy">`,
  );

  out = out.replace(
    /\[([^\]]+)\]\(([^)\s]+)(?:\s+&quot;([^&]*)&quot;)?\)/g,
    (_match, label: string, href: string, title?: string) => {
      const safe = /^(https?:|mailto:|#|\/|\.)/.test(href) ? href : '#';
      return `<a href="${safe}"${title ? ` title="${title}"` : ''} target="_blank" rel="noreferrer noopener">${label}</a>`;
    },
  );

  // Autolinks: bare <https://...> that survived escaping as &lt;https://...&gt;
  out = out.replace(
    /&lt;(https?:\/\/[^\s&]+)&gt;/g,
    '<a href="$1" target="_blank" rel="noreferrer noopener">$1</a>',
  );

  out = out.replace(/\*\*\*([^*]+)\*\*\*/g, '<strong><em>$1</em></strong>');
  out = out.replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>');
  out = out.replace(/(^|[^*])\*([^*\n]+)\*/g, '$1<em>$2</em>');
  out = out.replace(/(^|[^_])_([^_\n]+)_/g, '$1<em>$2</em>');
  out = out.replace(/~~([^~]+)~~/g, '<del>$1</del>');
  out = out.replace(/==([^=]+)==/g, '<mark>$1</mark>');

  // Restore inline code placeholders.
  out = out.replace(/\u0000(\d+)\u0000/g, (_match, index: string) => codes[Number(index)] ?? '');
  return out;
}

/** A table cell may contain inline markup; keep it single-line. */
function splitRow(row: string): string[] {
  let body = row.trim();
  if (body.startsWith('|')) body = body.slice(1);
  if (body.endsWith('|')) body = body.slice(0, -1);
  return body.split('|').map((cell) => cell.trim());
}

/** A separator row like `|---|:--:|` confirms the previous line is a header. */
function isTableSeparator(line: string): boolean {
  const trimmed = line.trim();
  if (!trimmed.includes('-')) return false;
  return /^\|?[\s:|-]+\|?$/.test(trimmed) && trimmed.includes('|');
}

/** A table row needs at least one pipe and must not be a separator. */
function looksLikeTableRow(line: string): boolean {
  const trimmed = line.trim();
  return trimmed.includes('|') && !isTableSeparator(trimmed);
}

interface ListContext {
  ordered: boolean;
  indents: number[];
}

const LIST_ITEM = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/;

/**
 * Render one markdown block into HTML.
 *
 * Headings shift down one or two levels so they nest under the section title the
 * reader already shows, and never escape the h2–h6 range.
 */
export function renderMarkdown(source: string): string {
  const lines = source.split('\n');
  const output: string[] = [];
  let index = 0;

  const flushParagraph = (buffer: string[]) => {
    if (buffer.length === 0) return;
    // Two trailing spaces mark a hard break.
    const html = buffer
      .map((line) =>
        line.endsWith('  ') ? `${inline(line.trimEnd())}<br>` : inline(line),
      )
      .join('\n');
    output.push(`<p>${html}</p>`);
    buffer.length = 0;
  };

  const paragraph: string[] = [];
  const lists: ListContext[] = [];

  const closeLists = (toIndent = -1) => {
    while (lists.length > 0) {
      const current = lists[lists.length - 1];
      const depth = current.indents.length;
      if (toIndent >= 0 && depth > toIndent) {
        output.push(current.ordered ? '</li></ol>' : '</li></ul>');
        lists.pop();
      } else {
        break;
      }
    }
  };

  while (index < lines.length) {
    const line = lines[index] ?? '';
    const trimmed = line.trim();

    // Fenced code block
    if (trimmed.startsWith('```') || trimmed.startsWith('~~~')) {
      flushParagraph(paragraph);
      closeLists();
      const marker = trimmed.slice(0, 3);
      const language = trimmed.slice(3).trim();
      const code: string[] = [];
      index += 1;
      while (index < lines.length && !(lines[index] ?? '').trim().startsWith(marker)) {
        code.push(lines[index] ?? '');
        index += 1;
      }
      index += 1;
      output.push(
        `<pre class="md-code"${language ? ` data-lang="${escapeHtml(language)}"` : ''}><code>${escapeHtml(code.join('\n'))}</code></pre>`,
      );
      continue;
    }

    // ATX heading
    const heading = /^(#{1,6})\s+(.*)$/.exec(trimmed);
    if (heading) {
      flushParagraph(paragraph);
      closeLists();
      const level = Math.min(heading[1].length + 1, 6);
      output.push(`<h${level}>${inline(heading[2].replace(/\s+#+\s*$/, ''))}</h${level}>`);
      index += 1;
      continue;
    }

    // Setext heading: text underlined by === or ---
    const next = lines[index + 1] ?? '';
    if (trimmed.length > 0 && /^={2,}\s*$/.test(next.trim())) {
      flushParagraph(paragraph);
      closeLists();
      output.push(`<h2>${inline(trimmed)}</h2>`);
      index += 2;
      continue;
    }
    if (trimmed.length > 0 && /^-{2,}\s*$/.test(next.trim())) {
      flushParagraph(paragraph);
      closeLists();
      output.push(`<h3>${inline(trimmed)}</h3>`);
      index += 2;
      continue;
    }

    // Horizontal rule
    if (/^(-{3,}|\*{3,}|_{3,})$/.test(trimmed)) {
      flushParagraph(paragraph);
      closeLists();
      output.push('<hr>');
      index += 1;
      continue;
    }

    // Blockquote (may contain nested markdown, rendered as its own block)
    if (trimmed.startsWith('>')) {
      flushParagraph(paragraph);
      closeLists();
      const quote: string[] = [];
      while (index < lines.length && (lines[index] ?? '').trim().startsWith('>')) {
        quote.push((lines[index] ?? '').trim().replace(/^>\s?/, ''));
        index += 1;
      }
      output.push(`<blockquote>${renderMarkdown(quote.join('\n'))}</blockquote>`);
      continue;
    }

    // Table: header row followed by a separator row. Pipes at the edges are
    // optional — many exports omit them, and requiring them silently dropped
    // whole tables into paragraphs.
    if (looksLikeTableRow(line) && isTableSeparator(next)) {
      flushParagraph(paragraph);
      closeLists();
      const header = splitRow(line);
      const alignments = splitRow(next).map((cell) => {
        const left = cell.startsWith(':');
        const right = cell.endsWith(':');
        if (left && right) return 'center';
        if (right) return 'right';
        if (left) return 'left';
        return '';
      });
      const rows: string[][] = [];
      index += 2;
      while (index < lines.length && looksLikeTableRow(lines[index] ?? '')) {
        rows.push(splitRow(lines[index] ?? ''));
        index += 1;
      }
      const cell = (tag: string, value: string, column: number) => {
        const align = alignments[column];
        return `<${tag}${align ? ` style="text-align:${align}"` : ''}>${inline(value)}</${tag}>`;
      };
      const head = header.map((value, column) => cell('th', value, column)).join('');
      const body = rows
        .map(
          (row) =>
            `<tr>${row.map((value, column) => cell('td', value, column)).join('')}</tr>`,
        )
        .join('');
      output.push(
        `<div class="md-table-wrap"><table><thead><tr>${head}</tr></thead><tbody>${body}</tbody></table></div>`,
      );
      continue;
    }

    // Lists, including nesting by indentation and task-list checkboxes.
    const item = LIST_ITEM.exec(line);
    if (item) {
      flushParagraph(paragraph);
      const indent = item[1].length;
      const ordered = /\d/.test(item[2]);
      const content = item[3];
      const depthIndex = lists.length === 0 ? 0 : undefined;

      if (lists.length === 0) {
        output.push(`<${ordered ? 'ol' : 'ul'}>`);
        lists.push({ ordered, indents: [indent] });
      } else {
        const current = lists[lists.length - 1];
        const lastIndent = current.indents[current.indents.length - 1] ?? 0;
        if (indent >= lastIndent + 2) {
          // Nested list: keep the parent <li> open and start a child list.
          output.push(`<${ordered ? 'ol' : 'ul'}>`);
          current.indents.push(indent);
        } else if (indent < lastIndent) {
          while (
            lists.length > 0 &&
            ((lists[lists.length - 1].indents[lists[lists.length - 1].indents.length - 1]) ?? 0) > indent
          ) {
            const closing = lists[lists.length - 1];
            output.push(closing.ordered ? '</li></ol>' : '</li></ul>');
            lists.pop();
          }
          if (lists.length === 0) {
            output.push(`<${ordered ? 'ol' : 'ul'}>`);
            lists.push({ ordered, indents: [indent] });
          } else {
            output.push('</li>');
          }
        } else {
          output.push('</li>');
        }
      }

      const task = /^\[([ xX])\]\s+(.*)$/.exec(content);
      if (task) {
        const checked = task[1].toLowerCase() === 'x';
        output.push(
          `<li class="md-task"><input type="checkbox" disabled${checked ? ' checked' : ''}> ${inline(task[2])}`,
        );
      } else {
        output.push(`<li>${inline(content)}`);
      }
      void depthIndex;
      index += 1;
      continue;
    }

    if (trimmed === '') {
      flushParagraph(paragraph);
      // A blank line ends a list only at the outermost level.
      if (lists.length > 0) {
        const following = lines[index + 1] ?? '';
        if (!LIST_ITEM.test(following) && following.trim() !== '') {
          closeLists(0);
          output.push('</li>');
        }
      }
      index += 1;
      continue;
    }

    if (lists.length > 0 && !LIST_ITEM.test(line)) {
      // Continuation line of the current list item.
      output.push(`<br>${inline(trimmed)}`);
      index += 1;
      continue;
    }

    paragraph.push(line);
    index += 1;
  }

  flushParagraph(paragraph);
  while (lists.length > 0) {
    const closing = lists.pop();
    if (closing) output.push(closing.ordered ? '</li></ol>' : '</li></ul>');
  }
  return output.join('\n');
}

/** Slug used for in-page anchors. */
export function anchorFor(heading: string, index: number): string {
  const ascii = heading
    .toLowerCase()
    .replace(/[^\p{L}\p{N}]+/gu, '-')
    .replace(/^-+|-+$/g, '');
  const slug = ascii.length > 0 ? ascii.slice(0, 40) : 'section';
  return `s${index}-${slug}`;
}
