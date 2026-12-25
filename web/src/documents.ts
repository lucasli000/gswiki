//! 阅读视图：文档列表、章节渲染、大纲跟踪与 frontmatter。

import { state, element, toast, QUALITY_NAMES, KIND_NAMES, shortId, hooks, fileName } from './state';
import { api } from './api';
import { renderMarkdown, anchorFor } from './markdown';
import { sourceMissingReason } from './present';
import type { DocumentDetail, DocumentSummary, QualityReport } from './types';

// [修改内容→影响范围→验证方式] 打开文档时在中央 #center-document-view/#reader-stage 内展示，
// 不隐藏左右栏；来源定位失败显示具体原因（含 404）；阅读器小屏保留文档列表。
// 验证：layout-search.test.mjs 与 tsc --noEmit。

export function revealCenterReader(): void {
  element('center-document-view').classList.remove('hidden');
  element('reader-stage').classList.remove('hidden');
}

export async function loadDocuments(query = '') {
  state.documentQuery = query;
  const container = element('reader-doc-list');
  container.replaceChildren();
  const loading = document.createElement('p');
  loading.className = 'empty-note';
  loading.textContent = '正在加载文档…';
  container.append(loading);
  try {
    const path = query.trim()
      ? `/documents?limit=80&query=${encodeURIComponent(query.trim())}`
      : '/documents?limit=120';
    const [listed, quality] = await Promise.all([
      api<{ documents: DocumentSummary[]; count: number }>(path),
      api<QualityReport>('/quality').catch(() => null),
    ]);
    state.documents = listed.documents;
    element('reader-doc-count').textContent = String(listed.count);
    if (quality) {
      const ok = quality.by_quality.ok ?? 0;
      element('reader-quality').textContent = `文档 ${quality.documents} 篇 · 结构完整 ${ok} 篇`;
    }
    renderDocumentList();
  } catch (error) {
    container.replaceChildren();
    const failed = document.createElement('p');
    failed.className = 'empty-note';
    failed.textContent = error instanceof Error ? error.message : String(error);
    container.append(failed);
  }
}

export function renderDocumentList() {
  const container = element('reader-doc-list');
  container.replaceChildren();
  if (state.documents.length === 0) {
    const empty = document.createElement('p');
    empty.className = 'empty-note';
    empty.textContent = state.documentQuery
      ? '没有匹配的文档。换个关键词试试。'
      : '还没有文档投影。请先运行 gswiki project-documents。';
    container.append(empty);
    return;
  }
  state.documents.forEach((entry) => {
    const button = document.createElement('button');
    button.className = 'reader-doc-item';
    if (state.activeDocument?.document_id === entry.document_id) button.classList.add('active');
    const title = document.createElement('strong');
    title.textContent = entry.title;
    const meta = document.createElement('span');
    meta.textContent = `${entry.section_count} 节 · ${entry.char_count} 字${entry.tags.length ? ' · ' + entry.tags.slice(0, 2).join(' / ') : ''}`;
    button.append(title, meta);
    button.addEventListener('click', () => void openDocument(entry.document_id));
    container.append(button);
  });
}

export async function openDocument(documentId: string, claimedSequence?: number) {
  const sequence = claimedSequence ?? ++state.documentSequence;
  try {
    const detail = await api<DocumentDetail>(`/documents/${encodeURIComponent(documentId)}`);
    if (sequence !== state.documentSequence) return;
    state.activeDocument = detail;
    revealCenterReader();
    renderDocument(detail);
    renderDocumentList();
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error));
  }
}

export function renderDocument(detail: DocumentDetail) {
  revealCenterReader();
  element('reader-empty').classList.add('hidden');
  element('reader-content').classList.remove('hidden');
  // The absolute path is an implementation detail; the file name is what a
  // reader needs to tell documents apart.
  element('reader-doc-file').textContent = fileName(detail.source_path);
  element('reader-doc-file').title = detail.source_path;
  element('reader-doc-title').textContent = detail.title;
  element('reader-doc-summary').textContent = detail.summary || '这篇文档还没有摘要。';
  element('reader-doc-sections').textContent = String(detail.section_count);
  element('reader-doc-chars').textContent = String(detail.char_count);
  element('reader-doc-quality').textContent = QUALITY_NAMES[detail.quality] ?? detail.quality;

  const tags = element('reader-doc-tags');
  tags.replaceChildren();
  detail.tags.forEach((tag) => {
    const chip = document.createElement('i');
    chip.textContent = tag;
    tags.append(chip);
  });

  const outline = element('reader-toc-items');
  outline.replaceChildren();
  const sections = element('reader-sections');
  sections.replaceChildren();
  element('reader-toc-count').textContent = String(detail.sections.length);

  const headings: HTMLElement[] = [];
  // Breadcrumb depth is absolute; what the reader needs is relative nesting.
  // Use the most common level as the baseline so a document whose sections all
  // sit at depth 4 does not indent every entry by three steps.
  const levelCounts = new Map<number, number>();
  detail.sections.forEach((section) => {
    const level = section.level || 2;
    levelCounts.set(level, (levelCounts.get(level) ?? 0) + 1);
  });
  let baseline = 2;
  let best = -1;
  levelCounts.forEach((count, level) => {
    if (count > best || (count === best && level < baseline)) {
      best = count;
      baseline = level;
    }
  });
  detail.sections.forEach((section, index) => {
    const anchor = anchorFor(section.heading, index);
    const body = document.createElement('div');
    const { frontmatter, rest } = splitFrontmatter(section.content);
    if (frontmatter.length > 0) {
      body.append(renderFrontmatter(frontmatter));
    }
    if (rest.trim().length > 0) {
      const prose = document.createElement('div');
      prose.innerHTML = renderMarkdown(rest);
      body.append(prose);
    }
    // Index 0 of many exports is a metadata preamble, not a real heading; label
    // it as such instead of showing a bare document title twice.
    const isPreamble = index === 0 && section.heading === detail.title;
    const heading = document.createElement('h2');
    heading.className = 'section-anchor';
    heading.id = anchor;
    heading.textContent = isPreamble ? '文档说明' : section.heading;
    headings.push(heading);

    const jump = document.createElement('button');
    jump.textContent = isPreamble ? '文档说明' : section.heading;
    const relative = Math.max(0, Math.min(3, (section.level || 2) - baseline));
    jump.className = `depth-${relative + 1}`;
    jump.addEventListener('click', () => {
      heading.scrollIntoView({ behavior: 'smooth', block: 'start' });
    });
    outline.append(jump);
    sections.append(heading, body);
  });

  bindOutlineTracking(headings);
  element('reader-sections').scrollIntoView?.({ block: 'start' });
}

let outlineObserver: IntersectionObserver | null = null;

/// Track which section is in view and highlight it in the outline.
export function bindOutlineTracking(headings: HTMLElement[]) {
  // Reopening a document must not leave the previous observer watching detached nodes.
  outlineObserver?.disconnect();
  if (typeof IntersectionObserver === 'undefined') return;
  const scroller = document.querySelector('.reader-document') as HTMLElement | null;
  const items = Array.from(element('reader-toc-items').querySelectorAll('button'));
  if (headings.length === 0) return;
  const observer = new IntersectionObserver(
    (entries) => {
      const visible = entries
        .filter((entry) => entry.isIntersecting)
        .sort((a, b) => a.boundingClientRect.top - b.boundingClientRect.top)[0];
      if (!visible) return;
      const index = headings.indexOf(visible.target as HTMLElement);
      items.forEach((item, position) => item.classList.toggle('active', position === index));
    },
    { root: scroller, rootMargin: '0px 0px -72% 0px', threshold: 0 },
  );
  headings.forEach((heading) => observer.observe(heading));
  outlineObserver = observer;
}


/// Split leading `key: value` lines and `[context]` blocks off a section body.
///
/// These exports put YAML-ish metadata inside the first paragraph; rendering it
/// as prose makes the opening of every document look like noise.
export function splitFrontmatter(content: string): { frontmatter: [string, string][]; rest: string } {
  const lines = content.split('\n');
  const frontmatter: [string, string][] = [];
  let cursor = 0;
  while (cursor < lines.length) {
    const line = (lines[cursor] ?? '').trim();
    if (line === '') { cursor += 1; continue; }
    const pair = /^([a-zA-Z][\w-]{0,24}):\s*(.+)$/.exec(line);
    const label = /^\[([^\]]{1,40})\]$/.exec(line);
    if (pair) {
      frontmatter.push([pair[1], pair[2].trim()]);
      cursor += 1;
      continue;
    }
    if (label) {
      frontmatter.push(['标记', label[1]]);
      cursor += 1;
      continue;
    }
    break;
  }
  if (frontmatter.length < 2) {
    return { frontmatter: [], rest: content };
  }
  return { frontmatter, rest: lines.slice(cursor).join('\n') };
}

export function renderFrontmatter(entries: [string, string][]): HTMLElement {
  const box = document.createElement('div');
  box.className = 'reader-frontmatter';
  const list = document.createElement('dl');
  entries.forEach(([key, value]) => {
    const term = document.createElement('dt');
    term.textContent = key;
    const detail = document.createElement('dd');
    detail.textContent = value;
    list.append(term, detail);
  });
  box.append(list);
  return box;
}


export async function locateInDocument(knowledgeId: string) {
  // Ask the backend where this knowledge object lives, then open that document.
  const sequence = ++state.documentSequence;
  try {
    const detail = await api<{ document_id: string; section_index: number } | null>(
      `/knowledge/${encodeURIComponent(knowledgeId)}/document`,
    );
    if (sequence !== state.documentSequence) return;
    if (!detail) { toast('该知识对象不在任何文档章节中'); return; }
    await openDocument(detail.document_id, sequence);
    if (sequence !== state.documentSequence) return;
    const anchor = element('reader-sections');
    if (anchor) {
      const heading = anchor.querySelectorAll('h2.section-anchor')[detail.section_index];
      heading?.scrollIntoView?.({ behavior: 'smooth', block: 'start' });
    }
  } catch (error) {
    const status = (error as { status?: number } | null)?.status;
    if (status === 404) toast(sourceMissingReason(404));
    else toast(error instanceof Error ? error.message : String(error));
  }
}


hooks.loadDocuments = () => void loadDocuments();
hooks.openDocument = (id) => openDocument(id);
hooks.locateInDocument = (kid) => void locateInDocument(kid);
