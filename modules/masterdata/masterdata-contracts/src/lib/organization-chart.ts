import { z } from 'zod';

/**
 * Organization chart. The stored definition describes the STRUCTURE (groups, columns, rows, boxes, links, bindings);
 * `layoutChart` computes the positions (the LAYOUT) into a `ChartScene` that the SVG renderer draws. A definition
 * imported from draw.io (`kind: 'imported'`) carries its scene directly (stored x/y), so both kinds render the same way.
 */

/** User-defined text: one language is enough, the other falls back. */
export const ChartText = z.object({ de: z.string().max(300).optional(), en: z.string().max(300).optional() });
export type ChartText = z.infer<typeof ChartText>;

export function chartText(text: ChartText | null | undefined, language: string): string {
  if (!text) return '';
  const preferred = language === 'en' ? text.en : text.de;
  return (preferred ?? text.de ?? text.en ?? '').trim() || (text.de ?? text.en ?? '');
}

/** The function (office of the catalog) a box shows the current holders of; `departmentId: null` = brigade-wide. */
export const ChartBinding = z.object({ office: z.string().min(1).max(255), departmentId: z.string().nullable().default(null) });
export type ChartBinding = z.infer<typeof ChartBinding>;

/** Palette key or free colour `#rrggbb`. */
export const ChartColor = z.string().regex(/^(blue|green|red|orange|purple|teal|grey|#[0-9a-fA-F]{6})$/);

export const ChartGroup = z.object({ id: z.string().min(1).max(64), title: ChartText, color: ChartColor });
export type ChartGroup = z.infer<typeof ChartGroup>;

/** Column of the matrix: a department (or free title); `departmentId` binds the cells of its rows. */
export const ChartColumn = z.object({ id: z.string().min(1).max(64), title: ChartText, departmentId: z.string().nullable().default(null) });
export type ChartColumn = z.infer<typeof ChartColumn>;

/** Row of the matrix: one office, `scope` says where it appears (brigade-wide column and/or every department column). */
export const ChartRow = z.object({
  id: z.string().min(1).max(64),
  office: z.string().min(1).max(255),
  title: ChartText.optional(),
  group: z.string(),
  scope: z.enum(['department', 'brigade', 'all']).default('department'),
});
export type ChartRow = z.infer<typeof ChartRow>;

/** Box of the top tree (leadership, committees); `parent` draws the reporting link. */
export const ChartBox = z.object({
  id: z.string().min(1).max(64),
  title: ChartText,
  group: z.string(),
  parent: z.string().nullable().default(null),
  binding: ChartBinding.nullable().default(null),
  /** Fixed text instead of holders (e.g. an external role). */
  text: ChartText.optional(),
  description: ChartText.optional(),
});
export type ChartBox = z.infer<typeof ChartBox>;

/** Colour of a scene element: `#rrggbb` or `none` (the server checks the same format). */
const SceneColor = z.string().regex(/^(#[0-9a-fA-F]{6}|none)$/);
const COORD = 1_000_000;

export const ChartNode = z.object({
  id: z.string().min(1).max(64),
  kind: z.enum(['band', 'title', 'holder', 'label']),
  x: z.number().min(-COORD).max(COORD),
  y: z.number().min(-COORD).max(COORD),
  w: z.number().min(0).max(COORD),
  h: z.number().min(0).max(COORD),
  text: ChartText.optional(),
  fill: SceneColor,
  stroke: SceneColor,
  color: SceneColor,
  fontSize: z.number().min(6).max(40).default(11),
  bold: z.boolean().default(false),
  binding: ChartBinding.nullable().optional(),
  /** Import: function the catalog lacks; becomes the binding once the entry has been created. */
  suggested: ChartBinding.optional(),
  /** Holder box: id of the title box it belongs to. */
  holderOf: z.string().optional(),
  description: ChartText.optional(),
  /** Imported charts: department column or group the box was found in (for the binding table). */
  column: z.string().max(300).optional(),
  /** Imported charts: area header (e.g. "Technik & Ausrüstung") above the box; a function in several areas is one office per area. */
  area: z.string().max(300).optional(),
  /** Import: free text of the file that the admin has to keep explicitly (it may contain a name). */
  review: z.boolean().optional(),
});
export type ChartNode = z.infer<typeof ChartNode>;

export const ChartEdge = z.object({
  id: z.string().min(1).max(64),
  points: z.array(z.tuple([z.number().min(-COORD).max(COORD), z.number().min(-COORD).max(COORD)])).min(2).max(40),
  color: SceneColor,
  dashed: z.boolean().default(false),
  width: z.number().min(0.5).max(8).default(2),
});
export type ChartEdge = z.infer<typeof ChartEdge>;

export const ChartScene = z.object({
  width: z.number().min(0).max(COORD),
  height: z.number().min(0).max(COORD),
  nodes: z.array(ChartNode).max(3000),
  edges: z.array(ChartEdge).max(3000),
  /** Legend entries: colour with name. */
  legend: z.array(z.object({ color: z.string().regex(/^#[0-9a-fA-F]{6}$/), title: ChartText })).max(50).default([]),
});
export type ChartScene = z.infer<typeof ChartScene>;

export const StructuredChart = z.object({
  version: z.literal(1),
  kind: z.literal('structured'),
  groups: z.array(ChartGroup).max(50),
  /** Title of the brigade-wide column of the matrix; default "Gesamtwehr". */
  brigadeColumn: ChartText.optional(),
  columns: z.array(ChartColumn).max(60),
  rows: z.array(ChartRow).max(200),
  boxes: z.array(ChartBox).max(500),
  /** Box whose bottom the column headers hang under. */
  columnsParent: z.string().nullable().default(null),
});
export type StructuredChart = z.infer<typeof StructuredChart>;

export const ImportedChart = z.object({
  version: z.literal(1),
  kind: z.literal('imported'),
  scene: ChartScene,
  /** Where the definition came from (file name), for the admin. */
  source: z.string().max(300).optional(),
});
export type ImportedChart = z.infer<typeof ImportedChart>;

export const ChartDefinition = z.discriminatedUnion('kind', [StructuredChart, ImportedChart]);
export type ChartDefinition = z.infer<typeof ChartDefinition>;

export const ChartAssignment = z.object({
  office: z.string(),
  departmentId: z.string().nullable(),
  persons: z.array(z.object({ id: z.string(), firstName: z.string(), lastName: z.string() })),
});
export type ChartAssignment = z.infer<typeof ChartAssignment>;

/** Answer of `GET /api/masterdata/organization-chart`. */
export const OrganizationChartResponse = z.object({
  /** Parsed with `ChartDefinition.safeParse` by the page, so one bad document never blocks the page. */
  definition: z.unknown().nullable(),
  /** Version of the stored setting, sent back with `PUT` (409 when somebody saved in between). */
  version: z.number(),
  assignments: z.array(ChartAssignment),
  namesVisible: z.boolean(),
  canManage: z.boolean(),
  on: z.string(),
});
export type OrganizationChartResponse = z.infer<typeof OrganizationChartResponse>;

// ---------------------------------------------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------------------------------------------

export interface ChartPalette {
  /** Title bar. */
  title: string;
  titleText: string;
  /** Background of the group band. */
  light: string;
  stroke: string;
}

const PALETTE: Record<string, ChartPalette> = {
  blue: { title: '#1ba1e2', titleText: '#ffffff', light: '#dae8fc', stroke: '#6c8ebf' },
  green: { title: '#60a917', titleText: '#ffffff', light: '#d5e8d4', stroke: '#82b366' },
  red: { title: '#a20025', titleText: '#ffffff', light: '#f8cecc', stroke: '#b85450' },
  orange: { title: '#f0a30a', titleText: '#000000', light: '#fff2cc', stroke: '#d79b00' },
  purple: { title: '#76608a', titleText: '#ffffff', light: '#e1d5e7', stroke: '#9673a6' },
  teal: { title: '#0e8088', titleText: '#ffffff', light: '#d0e8ea', stroke: '#0e8088' },
  grey: { title: '#647687', titleText: '#ffffff', light: '#eceff1', stroke: '#647687' },
};
export const CHART_PALETTE_KEYS = Object.keys(PALETTE);

function mix(hex: string, amount: number): string {
  const n = (i: number) => parseInt(hex.slice(1 + i * 2, 3 + i * 2), 16);
  const part = (v: number) => Math.round(v + (255 - v) * amount).toString(16).padStart(2, '0');
  return `#${part(n(0))}${part(n(1))}${part(n(2))}`;
}

export function chartPalette(color: string): ChartPalette {
  const known = PALETTE[color];
  if (known) return known;
  if (!/^#[0-9a-fA-F]{6}$/.test(color)) return PALETTE['grey'];
  const luminance = (0.299 * parseInt(color.slice(1, 3), 16) + 0.587 * parseInt(color.slice(3, 5), 16) + 0.114 * parseInt(color.slice(5, 7), 16)) / 255;
  return { title: color, titleText: luminance > 0.6 ? '#000000' : '#ffffff', light: mix(color, 0.8), stroke: color };
}

// ---------------------------------------------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------------------------------------------

export const BOX_WIDTH = 190;
const TITLE_HEIGHT = 20;
const HOLDER_HEIGHT = 20;
const LINE_HEIGHT = 12;
const GAP_X = 20;
const GAP_Y = 36;
const ROW_GAP = 10;
const MARGIN = 20;
const HOLDER_FILL = '#f5f5f5';
const LINE_COLOR = '#555555';

export interface LayoutOptions {
  /** Name of an office per key (default title of a row). */
  officeNames?: Record<string, ChartText>;
  /** Number of holder lines of a binding (default 1); the holder box grows. */
  holderLines?: (binding: ChartBinding) => number;
  language?: string;
}

const brigadeTitle: ChartText = { de: 'Gesamtwehr', en: 'Whole brigade' };

function holderHeight(lines: number): number {
  return HOLDER_HEIGHT + Math.max(0, lines - 1) * LINE_HEIGHT;
}

interface Placed {
  x: number;
  y: number;
  w: number;
  h: number;
}

/** Computes positions from the structure. Deterministic: same definition and options give the same scene. */
export function layoutChart(definition: StructuredChart, options: LayoutOptions = {}): ChartScene {
  const nodes: ChartNode[] = [];
  const edges: ChartEdge[] = [];
  const lines = options.holderLines ?? (() => 1);
  const group = (id: string) => definition.groups.find((g) => g.id === id);
  const palette = (id: string) => chartPalette(group(id)?.color ?? 'grey');

  const pair = (id: string, x: number, y: number, title: ChartText, paletteOf: ChartPalette, binding: ChartBinding | null, text: ChartText | undefined, description: ChartText | undefined, lineCount: number, w = BOX_WIDTH): Placed => {
    nodes.push({ id, kind: 'title', x, y, w, h: TITLE_HEIGHT, text: title, fill: paletteOf.title, stroke: paletteOf.stroke, color: paletteOf.titleText, fontSize: 11, bold: true, binding, description });
    const h = holderHeight(lineCount);
    nodes.push({ id: `${id}:holder`, kind: 'holder', x, y: y + TITLE_HEIGHT, w, h, text, fill: HOLDER_FILL, stroke: paletteOf.stroke, color: '#222222', fontSize: 10, bold: false, holderOf: id });
    return { x, y, w, h: TITLE_HEIGHT + h };
  };
  const link = (id: string, from: Placed, to: Placed, color = LINE_COLOR) => {
    const x1 = from.x + from.w / 2;
    const y1 = from.y + from.h;
    const x2 = to.x + to.w / 2;
    const y2 = to.y;
    const mid = y1 + (y2 - y1) / 2;
    edges.push({ id, points: [[x1, y1], [x1, mid], [x2, mid], [x2, y2]], color, dashed: false, width: 2 });
  };

  // --- Top tree: boxes in levels, parents centred above their children.
  const byParent = new Map<string | null, ChartBox[]>();
  const ids = new Set(definition.boxes.map((b) => b.id));
  for (const box of definition.boxes) {
    const parent = box.parent && ids.has(box.parent) && box.parent !== box.id ? box.parent : null;
    byParent.set(parent, [...(byParent.get(parent) ?? []), box]);
  }
  const widthOf = (box: ChartBox, seen: Set<string>): number => {
    if (seen.has(box.id)) return BOX_WIDTH;
    seen.add(box.id);
    const children = byParent.get(box.id) ?? [];
    const sum = children.reduce((acc, c) => acc + widthOf(c, seen), 0) + Math.max(0, children.length - 1) * GAP_X;
    return Math.max(BOX_WIDTH, sum);
  };
  const placed = new Map<string, Placed>();
  const place = (box: ChartBox, left: number, y: number, seen: Set<string>): number => {
    const width = widthOf(box, new Set());
    seen.add(box.id);
    const children = (byParent.get(box.id) ?? []).filter((c) => !seen.has(c.id));
    let cursor = left;
    let height = 0;
    const childBoxes: Placed[] = [];
    const own = holderHeight(box.binding ? lines(box.binding) : 1) + TITLE_HEIGHT;
    for (const child of children) {
      const w = widthOf(child, new Set());
      place(child, cursor, y + own + GAP_Y, seen);
      const p = placed.get(child.id);
      if (p) childBoxes.push(p);
      cursor += w + GAP_X;
    }
    const x = left + (width - BOX_WIDTH) / 2;
    const box1 = pair(box.id, x, y, box.title, palette(box.group), box.binding, box.text, box.description, box.binding ? lines(box.binding) : 1);
    placed.set(box.id, box1);
    for (const child of childBoxes) link(`${box.id}->${[...placed.entries()].find(([, v]) => v === child)?.[0]}`, box1, child);
    height = box1.h;
    return height;
  };
  let treeLeft = MARGIN;
  let treeBottom = MARGIN;
  const seen = new Set<string>();
  for (const root of byParent.get(null) ?? []) {
    if (seen.has(root.id)) continue;
    const w = widthOf(root, new Set());
    place(root, treeLeft, MARGIN, seen);
    treeLeft += w + GAP_X * 2;
  }
  for (const p of placed.values()) treeBottom = Math.max(treeBottom, p.y + p.h);
  let width = Math.max(treeLeft - GAP_X * 2 + MARGIN, 2 * MARGIN);

  // --- Matrix: brigade column (if a row needs it) and the department columns.
  const needsBrigade = definition.rows.some((r) => r.scope !== 'department');
  const needsDepartments = definition.rows.some((r) => r.scope !== 'brigade');
  const columns: { id: string; title: ChartText; departmentId: string | null; brigade: boolean }[] = [];
  if (needsBrigade) columns.push({ id: 'brigade', title: definition.brigadeColumn ?? brigadeTitle, departmentId: null, brigade: true });
  if (needsDepartments || !needsBrigade) for (const c of definition.columns) columns.push({ ...c, brigade: false });
  const colWidth = BOX_WIDTH + 2 * 14;
  if (columns.length > 0) {
    const matrixTop = treeBottom + (treeBottom > MARGIN ? GAP_Y * 1.5 : 0);
    const headerPalette = chartPalette('blue');
    const headers: Placed[] = [];
    columns.forEach((column, index) => {
      const x = MARGIN + index * (colWidth + GAP_X);
      headers.push({ x, y: matrixTop, w: colWidth, h: TITLE_HEIGHT });
      nodes.push({ id: `column:${column.id}`, kind: 'title', x, y: matrixTop, w: colWidth, h: TITLE_HEIGHT + 4, text: column.title, fill: '#37474f', stroke: '#263238', color: '#ffffff', fontSize: 12, bold: true });
    });
    void headerPalette;
    const matrixWidth = columns.length * colWidth + (columns.length - 1) * GAP_X;
    // Row heights: the highest holder box of the row.
    let y = matrixTop + TITLE_HEIGHT + 4 + ROW_GAP;
    const bands: ChartNode[] = [];
    const cells: ChartNode[] = [];
    let bandStart: { group: string; y: number } | null = null;
    const closeBand = (end: number) => {
      if (!bandStart) return;
      const p = palette(bandStart.group);
      const g = group(bandStart.group);
      bands.push({ id: `band:${bands.length}`, kind: 'band', x: MARGIN - 6, y: bandStart.y - 6, w: matrixWidth + 12, h: end - bandStart.y + 6, fill: p.light, stroke: p.stroke, color: p.stroke, fontSize: 10, bold: false, text: g?.title });
      bandStart = null;
    };
    const rails = columns.map(() => ({ from: 0, to: 0 }));
    for (const row of definition.rows) {
      if (bandStart && bandStart.group !== row.group) closeBand(y - ROW_GAP / 2);
      bandStart ??= { group: row.group, y };
      const p = palette(row.group);
      const title = row.title ?? options.officeNames?.[row.office] ?? { de: row.office };
      let rowHeight = TITLE_HEIGHT + HOLDER_HEIGHT;
      const members = columns.filter((c) => (c.brigade ? row.scope !== 'department' : row.scope !== 'brigade'));
      const bindings = members.map((c) => ({ column: c, binding: { office: row.office, departmentId: c.departmentId } }));
      for (const { binding } of bindings) rowHeight = Math.max(rowHeight, TITLE_HEIGHT + holderHeight(lines(binding)));
      for (const { column, binding } of bindings) {
        const index = columns.indexOf(column);
        const x = MARGIN + index * (colWidth + GAP_X) + 14;
        const id = `cell:${row.id}:${column.id}`;
        const before = nodes.length;
        pair(id, x, y, title, p, binding, undefined, undefined, lines(binding));
        const added = nodes.splice(before);
        // Fit the holder box to the row so the cells of a row line up.
        const holder = added[1];
        if (holder) holder.h = rowHeight - TITLE_HEIGHT;
        cells.push(...added);
        const rail = rails[index];
        if (rail) {
          if (rail.from === 0) rail.from = y + TITLE_HEIGHT / 2;
          rail.to = y + TITLE_HEIGHT / 2;
        }
        edges.push({ id: `tick:${id}`, points: [[x - 14 + 5, y + TITLE_HEIGHT / 2], [x, y + TITLE_HEIGHT / 2]], color: p.stroke, dashed: false, width: 1.5 });
      }
      y += rowHeight + ROW_GAP;
    }
    closeBand(y - ROW_GAP / 2);
    // Bands behind the cells.
    nodes.push(...bands, ...cells);
    columns.forEach((column, index) => {
      const x = MARGIN + index * (colWidth + GAP_X);
      const rail = rails[index];
      if (rail && rail.from > 0) edges.push({ id: `rail:${column.id}`, points: [[x + 5, matrixTop + TITLE_HEIGHT + 4], [x + 5, rail.to]], color: '#37474f', dashed: false, width: 1.5 });
    });
    // Column headers hang under `columnsParent` (or the first root box).
    const parent = placed.get(definition.columnsParent ?? '') ?? [...placed.values()][0];
    if (parent) {
      const busY = matrixTop - GAP_Y / 2;
      const px = parent.x + parent.w / 2;
      const xs = headers.map((h) => h.x + h.w / 2);
      edges.push({ id: 'bus', points: [[px, parent.y + parent.h], [px, busY]], color: '#37474f', dashed: false, width: 2 });
      edges.push({ id: 'bus-line', points: [[Math.min(px, ...xs), busY], [Math.max(px, ...xs), busY]], color: '#37474f', dashed: false, width: 2 });
      xs.forEach((x, i) => edges.push({ id: `bus:${i}`, points: [[x, busY], [x, matrixTop]], color: '#37474f', dashed: false, width: 2 }));
    }
    width = Math.max(width, matrixWidth + 2 * MARGIN);
    const height = y + MARGIN - ROW_GAP;
    return { width, height, nodes, edges, legend: definition.groups.map((g) => ({ color: chartPalette(g.color).title, title: g.title })) };
  }
  return { width, height: treeBottom + MARGIN, nodes, edges, legend: definition.groups.map((g) => ({ color: chartPalette(g.color).title, title: g.title })) };
}

/** The scene to draw, for either kind of definition. */
export function sceneOf(definition: ChartDefinition, options: LayoutOptions = {}): ChartScene {
  return definition.kind === 'imported' ? definition.scene : layoutChart(definition, options);
}

// ---------------------------------------------------------------------------------------------------------------
// Holders
// ---------------------------------------------------------------------------------------------------------------

export function assignmentKey(binding: ChartBinding): string {
  return `${binding.office}@${binding.departmentId ?? '*'}`;
}

export type HolderIndex = Map<string, { id: string; firstName: string; lastName: string }[]>;

export function indexAssignments(assignments: ChartAssignment[]): HolderIndex {
  const index: HolderIndex = new Map();
  for (const a of assignments) index.set(assignmentKey({ office: a.office, departmentId: a.departmentId }), a.persons);
  return index;
}

/** All bindings of a scene (for the line count of the holder boxes and the binding table). */
export function sceneBindings(scene: ChartScene): ChartBinding[] {
  return scene.nodes.flatMap((n) => (n.binding ? [n.binding] : []));
}

// ---------------------------------------------------------------------------------------------------------------
// Editor operations (pure, structured charts)
// ---------------------------------------------------------------------------------------------------------------

export function newId(prefix: string, existing: readonly { id: string }[]): string {
  let n = existing.length + 1;
  while (existing.some((e) => e.id === `${prefix}${n}`)) n++;
  return `${prefix}${n}`;
}

/** Moves the item with `id` by `delta` places; out of range keeps the list. */
export function moveItem<T extends { id: string }>(items: readonly T[], id: string, delta: number): T[] {
  const from = items.findIndex((i) => i.id === id);
  const to = from + delta;
  if (from < 0 || to < 0 || to >= items.length) return [...items];
  const next = [...items];
  const [item] = next.splice(from, 1);
  if (item) next.splice(to, 0, item);
  return next;
}

export function addGroup(chart: StructuredChart, title: ChartText, color: string): StructuredChart {
  return { ...chart, groups: [...chart.groups, { id: newId('g', chart.groups), title, color }] };
}

export function updateGroup(chart: StructuredChart, id: string, patch: Partial<Omit<ChartGroup, 'id'>>): StructuredChart {
  return { ...chart, groups: chart.groups.map((g) => (g.id === id ? { ...g, ...patch } : g)) };
}

/** Removes a group; its rows and boxes move to the first remaining group (or are removed when none is left). */
export function removeGroup(chart: StructuredChart, id: string): StructuredChart {
  const groups = chart.groups.filter((g) => g.id !== id);
  const fallback = groups[0]?.id;
  if (!fallback) return { ...chart, groups, rows: [], boxes: chart.boxes.map((b) => ({ ...b, group: '' })) };
  return {
    ...chart,
    groups,
    rows: chart.rows.map((r) => (r.group === id ? { ...r, group: fallback } : r)),
    boxes: chart.boxes.map((b) => (b.group === id ? { ...b, group: fallback } : b)),
  };
}

export function addColumn(chart: StructuredChart, title: ChartText, departmentId: string | null): StructuredChart {
  return { ...chart, columns: [...chart.columns, { id: newId('c', chart.columns), title, departmentId }] };
}

export function updateColumn(chart: StructuredChart, id: string, patch: Partial<Omit<ChartColumn, 'id'>>): StructuredChart {
  return { ...chart, columns: chart.columns.map((c) => (c.id === id ? { ...c, ...patch } : c)) };
}

export function removeColumn(chart: StructuredChart, id: string): StructuredChart {
  return { ...chart, columns: chart.columns.filter((c) => c.id !== id) };
}

export function addRow(chart: StructuredChart, row: Omit<ChartRow, 'id'>): StructuredChart {
  return { ...chart, rows: [...chart.rows, { ...row, id: newId('r', chart.rows) }] };
}

export function updateRow(chart: StructuredChart, id: string, patch: Partial<Omit<ChartRow, 'id'>>): StructuredChart {
  return { ...chart, rows: chart.rows.map((r) => (r.id === id ? { ...r, ...patch } : r)) };
}

export function removeRow(chart: StructuredChart, id: string): StructuredChart {
  return { ...chart, rows: chart.rows.filter((r) => r.id !== id) };
}

export function addBox(chart: StructuredChart, box: Omit<ChartBox, 'id'>): StructuredChart {
  return { ...chart, boxes: [...chart.boxes, { ...box, id: newId('b', chart.boxes) }] };
}

export function updateBox(chart: StructuredChart, id: string, patch: Partial<Omit<ChartBox, 'id'>>): StructuredChart {
  return {
    ...chart,
    // A box can not become its own ancestor.
    boxes: chart.boxes.map((b) => (b.id === id ? { ...b, ...patch, parent: patch.parent !== undefined && isDescendantOrSelf(chart.boxes, id, patch.parent) ? b.parent : patch.parent !== undefined ? patch.parent : b.parent } : b)),
  };
}

function isDescendantOrSelf(boxes: readonly ChartBox[], ancestor: string, candidate: string | null): boolean {
  let current = candidate;
  for (let i = 0; i <= boxes.length && current; i++) {
    if (current === ancestor) return true;
    current = boxes.find((b) => b.id === current)?.parent ?? null;
  }
  return false;
}

/** Removes a box; its children move to its parent. */
export function removeBox(chart: StructuredChart, id: string): StructuredChart {
  const removed = chart.boxes.find((b) => b.id === id);
  return {
    ...chart,
    boxes: chart.boxes.filter((b) => b.id !== id).map((b) => (b.parent === id ? { ...b, parent: removed?.parent ?? null } : b)),
    columnsParent: chart.columnsParent === id ? null : chart.columnsParent,
  };
}

// ---------------------------------------------------------------------------------------------------------------
// Generator and starter template
// ---------------------------------------------------------------------------------------------------------------

export interface GeneratorDepartment {
  id: string;
  name: string;
  type: string;
  parentId: string | null;
}

export interface GeneratorOffice {
  key: string;
  name: ChartText;
}

export interface GeneratorRow {
  office: string;
  group: string;
  scope: ChartRow['scope'];
}

export interface GeneratorInput {
  groups: ChartGroup[];
  departments: GeneratorDepartment[];
  rows: GeneratorRow[];
  /** Offices shown as boxes of the top tree (first = root; the others hang under it). */
  leadership: { office: string; group: string; parent?: string }[];
  offices: GeneratorOffice[];
}

const COLUMN_TYPE_ORDER = ['operational', 'youth', 'veterans', 'music', 'children'];

/** Departments that become columns: types of the brigade structure, ordered by type, then name. */
export function columnDepartments(departments: readonly GeneratorDepartment[]): GeneratorDepartment[] {
  return departments
    .filter((d) => COLUMN_TYPE_ORDER.includes(d.type))
    .toSorted((a, b) => COLUMN_TYPE_ORDER.indexOf(a.type) - COLUMN_TYPE_ORDER.indexOf(b.type) || a.name.localeCompare(b.name, 'de'));
}

/** Builds a structured chart without any drawing: leadership on top, departments as columns, offices as rows. */
export function generateChart(input: GeneratorInput): StructuredChart {
  const names = new Map(input.offices.map((o) => [o.key, o.name]));
  const usedGroups = new Set([...input.rows.map((r) => r.group), ...input.leadership.map((l) => l.group)]);
  const groups = input.groups.filter((g) => usedGroups.has(g.id));
  const boxes: ChartBox[] = [];
  input.leadership.forEach((entry, index) => {
    const parent = entry.parent ? boxes.find((b) => b.binding?.office === entry.parent)?.id ?? null : null;
    boxes.push({
      id: `b${index + 1}`,
      title: names.get(entry.office) ?? { de: entry.office },
      group: entry.group,
      parent: parent ?? (index === 0 ? null : (boxes[0]?.id ?? null)),
      binding: { office: entry.office, departmentId: null },
    });
  });
  return {
    version: 1,
    kind: 'structured',
    groups,
    columns: columnDepartments(input.departments).map((d, i) => ({ id: `c${i + 1}`, title: { de: d.name, en: d.name }, departmentId: d.id })),
    rows: input.rows.map((r, i) => ({ id: `r${i + 1}`, office: r.office, group: r.group, scope: r.scope })),
    boxes,
    columnsParent: boxes[0]?.id ?? null,
  };
}

export const STARTER_GROUPS: ChartGroup[] = [
  { id: 'leadership', title: { de: 'Leitung und Ausschüsse', en: 'Leadership and committees' }, color: 'blue' },
  { id: 'technology', title: { de: 'Technik und Ausrüstung', en: 'Technology and equipment' }, color: 'green' },
  { id: 'operations', title: { de: 'Einsatz und Ausbildung', en: 'Operations and training' }, color: 'red' },
];

/** Offices of the generic catalog the starter template uses, when they exist. */
const STARTER_LEADERSHIP = [
  { office: 'commander', group: 'leadership' },
  { office: 'deputy-commander', group: 'leadership', parent: 'commander' },
  { office: 'secretary', group: 'leadership', parent: 'commander' },
  { office: 'treasurer', group: 'leadership', parent: 'commander' },
];
const STARTER_ROWS: GeneratorRow[] = [
  { office: 'department-commander', group: 'leadership', scope: 'department' },
  { office: 'deputy-department-commander', group: 'leadership', scope: 'department' },
  { office: 'secretary', group: 'leadership', scope: 'department' },
  { office: 'treasurer', group: 'leadership', scope: 'department' },
  { office: 'youth-warden', group: 'leadership', scope: 'department' },
  { office: 'equipment-officer', group: 'technology', scope: 'department' },
  { office: 'breathing-apparatus-officer', group: 'technology', scope: 'department' },
  { office: 'clothing-officer', group: 'technology', scope: 'department' },
  { office: 'command-group-leader', group: 'operations', scope: 'department' },
];

/** The neutral "Standard" chart: only offices that exist in the catalog; departments from the organization. */
export function starterChart(offices: readonly GeneratorOffice[], departments: readonly GeneratorDepartment[]): StructuredChart {
  const present = new Set(offices.map((o) => o.key));
  return generateChart({
    groups: STARTER_GROUPS,
    departments: [...departments],
    offices: [...offices],
    leadership: STARTER_LEADERSHIP.filter((l) => present.has(l.office)),
    rows: STARTER_ROWS.filter((r) => present.has(r.office)),
  });
}

/** Display name of a person as in the rest of the UI: "First Last". */
export function chartPersonName(person: { firstName: string; lastName: string }): string {
  return `${person.firstName} ${person.lastName}`;
}

/** Keeps (`keep`) or removes the text of the free-text boxes of an import that the admin had to confirm. */
export function confirmFreeText(chart: ImportedChart, keep: ReadonlySet<string>): ImportedChart {
  return {
    ...chart,
    scene: {
      ...chart.scene,
      // A text box without fill is only its text: without the text nothing is left to draw (no empty outline).
      nodes: chart.scene.nodes.flatMap((node) => {
        if (!node.review) return [node];
        const { review: _review, text, ...rest } = node;
        if (keep.has(node.id) && text) return [{ ...rest, text }];
        return node.fill === 'none' ? [] : [rest];
      }),
    },
  };
}

// ---------------------------------------------------------------------------------------------------------------
// Sharing between installations
// ---------------------------------------------------------------------------------------------------------------

const NamedOffice = z.object({ de: z.string().max(300), en: z.string().max(300) });

/** File format of "export definition": the chart plus the names of the offices and departments it refers to. */
export const ChartExport = z.object({
  format: z.literal('forga-orgchart'),
  version: z.literal(1),
  definition: ChartDefinition,
  offices: z.record(z.string(), NamedOffice).default({}),
  departments: z.record(z.string(), z.string().max(300)).default({}),
});
export type ChartExport = z.infer<typeof ChartExport>;

export interface TargetOffice {
  key: string;
  name: { de: string; en: string };
  active?: boolean;
}

export interface TargetDepartment {
  id: string;
  name: string;
}

/** Definition → JSON for sharing and backup; the names let another installation re-bind offices and departments. */
export function exportDefinition(definition: ChartDefinition, offices: readonly TargetOffice[], departments: readonly TargetDepartment[]): string {
  const used = new Set<string>();
  const usedDepartments = new Set<string>();
  const collect = (binding: { office: string; departmentId: string | null } | null | undefined) => {
    if (!binding) return;
    used.add(binding.office);
    if (binding.departmentId) usedDepartments.add(binding.departmentId);
  };
  if (definition.kind === 'structured') {
    for (const row of definition.rows) used.add(row.office);
    for (const box of definition.boxes) collect(box.binding);
    for (const column of definition.columns) if (column.departmentId) usedDepartments.add(column.departmentId);
  } else {
    for (const node of definition.scene.nodes) collect(node.binding);
  }
  const payload: ChartExport = {
    format: 'forga-orgchart',
    version: 1,
    definition,
    offices: Object.fromEntries(offices.filter((o) => used.has(o.key)).map((o) => [o.key, o.name])),
    departments: Object.fromEntries(departments.filter((d) => usedDepartments.has(d.id)).map((d) => [d.id, d.name])),
  };
  return JSON.stringify(payload, null, 2);
}

export interface RebindReport {
  officesRebound: number;
  /** Offices (keys) that do not exist here and were not found by name: their rows and bindings are removed. */
  officesCleared: string[];
  departmentsRebound: number;
  departmentsCleared: string[];
  rowsRemoved: number;
}

const norm = (text: string) => text.trim().toLowerCase().replaceAll(/\s+/g, ' ');

/**
 * Re-binds a definition from another installation: offices are matched by key, then by name (German or English, unique
 * match only); departments by id, then by name. Everything unmatched is cleared and reported, never guessed.
 */
export function rebindDefinition(
  source: { definition: ChartDefinition; offices?: Record<string, { de: string; en: string }>; departments?: Record<string, string> },
  target: { offices: readonly TargetOffice[]; departments: readonly TargetDepartment[] },
): { definition: ChartDefinition; report: RebindReport } {
  const report: RebindReport = { officesRebound: 0, officesCleared: [], departmentsRebound: 0, departmentsCleared: [], rowsRemoved: 0 };
  const officeKeys = new Set(target.offices.map((o) => o.key));
  const departmentIds = new Set(target.departments.map((d) => d.id));
  const officeCache = new Map<string, string | null>();
  const departmentCache = new Map<string, string | null>();
  const office = (key: string): string | null => {
    const cached = officeCache.get(key);
    if (cached !== undefined) return cached;
    let found: string | null = null;
    if (officeKeys.has(key)) found = key;
    else {
      const names = source.offices?.[key];
      const wanted = names ? [norm(names.de), norm(names.en)].filter(Boolean) : [];
      const matches = target.offices.filter((o) => o.active !== false && wanted.some((w) => w === norm(o.name.de) || w === norm(o.name.en)));
      if (matches.length === 1 && matches[0]) {
        found = matches[0].key;
        report.officesRebound++;
      } else report.officesCleared.push(key);
    }
    officeCache.set(key, found);
    return found;
  };
  const department = (id: string): string | null => {
    const cached = departmentCache.get(id);
    if (cached !== undefined) return cached;
    let found: string | null = null;
    if (departmentIds.has(id)) found = id;
    else {
      const name = source.departments?.[id];
      const matches = name ? target.departments.filter((d) => norm(d.name) === norm(name)) : [];
      if (matches.length === 1 && matches[0]) {
        found = matches[0].id;
        report.departmentsRebound++;
      } else report.departmentsCleared.push(id);
    }
    departmentCache.set(id, found);
    return found;
  };
  const binding = (b: ChartBinding | null | undefined): ChartBinding | null => {
    if (!b) return null;
    const key = office(b.office);
    if (!key) return null;
    if (b.departmentId === null) return { office: key, departmentId: null };
    const dep = department(b.departmentId);
    // A department-bound box never becomes brigade-wide by accident.
    return dep ? { office: key, departmentId: dep } : null;
  };
  const def = source.definition;
  if (def.kind === 'structured') {
    const rows = def.rows.flatMap((row) => {
      const key = office(row.office);
      if (!key) {
        report.rowsRemoved++;
        return [];
      }
      return [{ ...row, office: key }];
    });
    return {
      definition: {
        ...def,
        rows,
        boxes: def.boxes.map((box) => ({ ...box, binding: binding(box.binding) })),
        columns: def.columns.map((column) => ({ ...column, departmentId: column.departmentId ? department(column.departmentId) : null })),
      },
      report,
    };
  }
  return {
    definition: {
      ...def,
      scene: {
        ...def.scene,
        nodes: def.scene.nodes.map((node) => {
          const { suggested, ...rest } = node;
          void suggested;
          return { ...rest, binding: binding(node.binding) };
        }),
      },
    },
    report,
  };
}

/** Answer of the draw.io import: the draft and what the admin has to decide. */
export const ChartImportResult = z.object({
  definition: ImportedChart,
  summary: z.object({
    boxes: z.number(),
    bound: z.number(),
    unbound: z.number(),
    roles: z.number(),
    /** Free texts of the file that are kept only when the admin confirms them (they may contain names). */
    freeText: z.array(z.object({ id: z.string(), text: z.string() })).default([]),
    missing: z.array(z.object({ key: z.string(), title: z.string(), nodeIds: z.array(z.string()) })),
  }),
});
export type ChartImportResult = z.infer<typeof ChartImportResult>;

/** Binds the suggested functions that now exist in the catalog and drops the other suggestions. */
export function applySuggestions(chart: ImportedChart, created: ReadonlySet<string>): ImportedChart {
  return {
    ...chart,
    scene: {
      ...chart.scene,
      nodes: chart.scene.nodes.map((node) => {
        if (!node.suggested) return node;
        const { suggested, ...rest } = node;
        return created.has(suggested.office) ? { ...rest, binding: suggested } : rest;
      }),
    },
  };
}

/** Sets (or clears) the binding of a box of an imported chart. */
export function setNodeBinding(chart: ImportedChart, id: string, binding: ChartBinding | null): ImportedChart {
  return { ...chart, scene: { ...chart.scene, nodes: chart.scene.nodes.map((n) => (n.id === id ? { ...n, binding } : n)) } };
}

/** One row of the binding table of an imported chart: all boxes with the same title in the same area. */
export interface ImportedFunctionGroup {
  key: string;
  title: ChartText;
  area?: string;
  nodeIds: string[];
  /** Office all boxes share, `null` when none is bound, `undefined` when the boxes differ. */
  office: string | null | undefined;
  departments: number;
  brigadeWide: number;
}

/**
 * Function boxes of an imported chart grouped by title and area (a deputy of the green area is another function than the
 * deputy of the red area). A chart has hundreds of boxes but only a few dozen functions: the admin binds a function once.
 */
export function importedFunctionGroups(chart: ImportedChart, language: string): ImportedFunctionGroup[] {
  const withHolder = new Set(chart.scene.nodes.map((n) => n.holderOf).filter((id): id is string => Boolean(id)));
  const groups = new Map<string, ImportedFunctionGroup>();
  for (const node of chart.scene.nodes) {
    if (node.kind !== 'title' || !withHolder.has(node.id)) continue;
    const title = chartText(node.text, language);
    const key = `${title.toLowerCase()}|${node.area ?? ''}`;
    const office = node.binding?.office ?? null;
    const group = groups.get(key);
    if (!group) {
      groups.set(key, { key, title: node.text ?? {}, area: node.area, nodeIds: [node.id], office, departments: node.binding?.departmentId ? 1 : 0, brigadeWide: node.binding && !node.binding.departmentId ? 1 : 0 });
      continue;
    }
    group.nodeIds.push(node.id);
    if (group.office !== office) group.office = undefined;
    if (node.binding?.departmentId) group.departments++;
    else if (node.binding) group.brigadeWide++;
  }
  return [...groups.values()];
}

/** Binds the function of all given boxes of an imported chart; every box keeps its department. `null` clears the binding. */
export function setNodesOffice(chart: ImportedChart, ids: readonly string[], office: string | null): ImportedChart {
  const wanted = new Set(ids);
  return {
    ...chart,
    scene: {
      ...chart.scene,
      nodes: chart.scene.nodes.map((n) => (wanted.has(n.id) ? { ...n, binding: office ? { office, departmentId: n.binding?.departmentId ?? null } : null } : n)),
    },
  };
}
