import {
  addBox,
  addColumn,
  addGroup,
  addRow,
  ChartDefinition,
  chartPalette,
  chartText,
  generateChart,
  layoutChart,
  moveItem,
  removeBox,
  removeGroup,
  starterChart,
  updateBox,
  type GeneratorDepartment,
  type GeneratorOffice,
} from './organization-chart.js';

const offices: GeneratorOffice[] = ['commander', 'deputy-commander', 'secretary', 'treasurer', 'department-commander', 'equipment-officer'].map((key) => ({ key, name: { de: key, en: key } }));
const departments = (n: number): GeneratorDepartment[] =>
  Array.from({ length: n }, (_, i) => ({ id: `d${i + 1}`, name: `Department ${String.fromCharCode(65 + i)}`, type: 'operational', parentId: null }));

describe('generateChart / layoutChart', () => {
  it('builds N department columns x M rows with a deterministic layout', () => {
    const chart = generateChart({
      groups: [{ id: 'a', title: { de: 'A' }, color: 'blue' }],
      departments: departments(3),
      offices,
      leadership: [{ office: 'commander', group: 'a' }],
      rows: [
        { office: 'department-commander', group: 'a', scope: 'department' },
        { office: 'secretary', group: 'a', scope: 'all' },
      ],
    });
    expect(chart.columns).toHaveLength(3);
    const scene = layoutChart(chart);
    expect(layoutChart(chart)).toEqual(scene);
    // Brigade column + 3 department columns; row 1 only in departments, row 2 everywhere.
    const cells = scene.nodes.filter((n) => n.id.startsWith('cell:') && n.kind === 'title');
    expect(cells).toHaveLength(3 + 4);
    expect(new Set(cells.filter((c) => c.binding?.office === 'department-commander').map((c) => c.binding?.departmentId))).toEqual(new Set(['d1', 'd2', 'd3']));
    expect(cells.find((c) => c.binding?.office === 'secretary' && c.binding.departmentId === null)).toBeTruthy();
    // Cells of a column share x, rows do not overlap.
    const byColumn = cells.filter((c) => c.binding?.departmentId === 'd2');
    expect(new Set(byColumn.map((c) => c.x)).size).toBe(1);
    expect(byColumn[0]!.y).toBeLessThan(byColumn[1]!.y);
    expect(scene.width).toBeGreaterThan(4 * 190);
    // Every node and edge point stays inside the scene.
    for (const n of scene.nodes) expect(n.x + n.w).toBeLessThanOrEqual(scene.width + 1);
    expect(scene.edges.every((e) => e.points.every(([x, y]) => x <= scene.width && y <= scene.height))).toBe(true);
    expect(ChartDefinition.safeParse(chart).success).toBe(true);
  });

  it('grows rows with the number of holders', () => {
    const chart = starterChart(offices, departments(2));
    const flat = layoutChart(chart);
    const tall = layoutChart(chart, { holderLines: () => 3 });
    expect(tall.height).toBeGreaterThan(flat.height);
  });

  it('centres a parent above its children', () => {
    const chart = addBox(addBox(addBox({ ...starterChart([], []), boxes: [] }, { title: { de: 'Root' }, group: '', parent: null, binding: null }), { title: { de: 'L' }, group: '', parent: 'b1', binding: null }), { title: { de: 'R' }, group: '', parent: 'b1', binding: null });
    const scene = layoutChart(chart);
    const [root, l, r] = ['b1', 'b2', 'b3'].map((id) => scene.nodes.find((n) => n.id === id)!);
    expect(root!.x + root!.w / 2).toBeCloseTo((l!.x + r!.x + r!.w) / 2);
    expect(l!.y).toBeGreaterThan(root!.y);
  });
});

describe('starterChart', () => {
  it('uses only offices that exist and the departments as columns', () => {
    const chart = starterChart(offices, departments(2));
    expect(chart.boxes.map((b) => b.binding?.office)).toEqual(['commander', 'deputy-commander', 'secretary', 'treasurer']);
    expect(chart.rows.map((r) => r.office)).toEqual(['department-commander', 'secretary', 'treasurer', 'equipment-officer']);
    expect(chart.groups.map((g) => g.id)).toEqual(['leadership', 'technology']);
    expect(chart.boxes[1]!.parent).toBe('b1');
  });
});

describe('editor operations', () => {
  it('moves, removes and reassigns', () => {
    let chart = starterChart(offices, departments(1));
    expect(moveItem(chart.rows, 'r2', -1).map((r) => r.id)).toEqual(['r2', 'r1', 'r3', 'r4']);
    expect(moveItem(chart.rows, 'r1', -1)).toEqual(chart.rows);
    chart = removeBox(chart, 'b1');
    expect(chart.boxes.every((b) => b.parent === null)).toBe(true);
    expect(chart.columnsParent).toBeNull();
    chart = removeGroup(chart, 'leadership');
    expect(chart.rows.every((r) => r.group === 'technology')).toBe(true);
    chart = addGroup(chart, { de: 'Neu' }, '#336699');
    chart = addColumn(chart, { de: 'Spalte' }, null);
    chart = addRow(chart, { office: 'x', group: 'g2', scope: 'brigade' });
    expect(chart.groups.at(-1)!.id).toBe('g2');
    expect(chart.rows.at(-1)!.id).toBe(`r${chart.rows.length}`);
  });

  it('refuses a parent that would create a cycle', () => {
    let chart = starterChart(offices, departments(1));
    chart = updateBox(chart, 'b1', { parent: 'b2' });
    expect(chart.boxes[0]!.parent).toBeNull();
  });
});

describe('texts and colours', () => {
  it('falls back to the other language', () => {
    expect(chartText({ de: 'Wehr' }, 'en')).toBe('Wehr');
    expect(chartText({ en: 'Brigade' }, 'de')).toBe('Brigade');
    expect(chartText({ de: 'Wehr', en: 'Brigade' }, 'en')).toBe('Brigade');
  });
  it('derives a palette from a free colour', () => {
    expect(chartPalette('#000000').titleText).toBe('#ffffff');
    expect(chartPalette('#ffff00').titleText).toBe('#000000');
    expect(chartPalette('unknown').title).toBe('#647687');
  });
});

import { applySuggestions, ChartExport, confirmFreeText, exportDefinition, importedFunctionGroups, rebindDefinition, setNodeBinding, setNodesOffice, type ImportedChart } from './organization-chart.js';

const node = (id: string, extra: object = {}) => ({ id, kind: 'title' as const, x: 0, y: 0, w: 10, h: 10, fill: '#fff', stroke: 'none', color: '#000', fontSize: 11, bold: false, ...extra });

describe('imported charts', () => {
  const chart: ImportedChart = {
    version: 1,
    kind: 'imported',
    scene: { width: 10, height: 10, edges: [], legend: [], nodes: [node('a', { suggested: { office: 'new-one', departmentId: null } }), node('b', { suggested: { office: 'other', departmentId: 'd1' } }), node('c')] },
  };
  it('binds created suggestions and drops the others', () => {
    const applied = applySuggestions(chart, new Set(['new-one']));
    expect(applied.scene.nodes[0]).toMatchObject({ binding: { office: 'new-one', departmentId: null } });
    expect(applied.scene.nodes[0]).not.toHaveProperty('suggested');
    expect(applied.scene.nodes[1]).not.toHaveProperty('binding');
    expect(applied.scene.nodes[1]).not.toHaveProperty('suggested');
  });
  it('sets and clears a binding', () => {
    const set = setNodeBinding(chart, 'c', { office: 'x', departmentId: null });
    expect(set.scene.nodes[2]?.binding?.office).toBe('x');
    expect(setNodeBinding(set, 'c', null).scene.nodes[2]?.binding).toBeNull();
  });
});

describe('free text confirmation', () => {
  it('drops unticked free text and keeps ticked text', () => {
    const chart: ImportedChart = {
      version: 1,
      kind: 'imported',
      scene: { width: 1, height: 1, edges: [], legend: [], nodes: [node('a', { review: true, text: { de: 'Frau X' } }), node('b', { review: true, text: { de: 'Projekte' } }), node('c', { text: { de: 'Stays' } })] },
    };
    const confirmed = confirmFreeText(chart, new Set(['b']));
    expect(confirmed.scene.nodes.map((n) => n.text?.de)).toEqual([undefined, 'Projekte', 'Stays']);
    expect(confirmed.scene.nodes.some((n) => n.review)).toBe(false);
  });
});

describe('free text without fill', () => {
  it('leaves no empty outline when the text is not confirmed', () => {
    const chart: ImportedChart = {
      version: 1,
      kind: 'imported',
      scene: { width: 1, height: 1, edges: [], legend: [], nodes: [node('a', { fill: 'none', review: true, text: { de: 'Version 1.0' } }), node('b', { fill: 'none', review: true, text: { de: 'Stand' } })] },
    };
    expect(confirmFreeText(chart, new Set()).scene.nodes).toEqual([]);
    expect(confirmFreeText(chart, new Set(['b'])).scene.nodes.map((n) => n.id)).toEqual(['b']);
  });
});

describe('re-binding of a definition from another installation', () => {
  const source = starterChart(
    [
      { key: 'commander', name: { de: 'Kommandant', en: 'Commander' } },
      { key: 'department-commander', name: { de: 'Abteilungskommandant', en: 'Department commander' } },
      { key: 'special', name: { de: 'Sonderfunktion', en: 'Special' } },
    ],
    [{ id: 'old-1', name: 'Abteilung Alpha', type: 'operational', parentId: null }],
  );
  const withSpecial = { ...source, rows: [...source.rows, { id: 'r9', office: 'special', group: 'leadership', scope: 'department' as const }] };
  const target = {
    offices: [
      { key: 'kdt', name: { de: 'Kommandant', en: 'Chief' } },
      { key: 'department-commander', name: { de: 'Abteilungskommandant', en: 'Dept. commander' } },
    ],
    departments: [{ id: 'new-1', name: 'abteilung alpha ' }],
  };

  it('matches offices by key then by name, departments by name, and clears the rest', () => {
    const json = exportDefinition(withSpecial, [{ key: 'commander', name: { de: 'Kommandant', en: 'Commander' } }, { key: 'special', name: { de: 'Sonderfunktion', en: 'Special' } }, { key: 'department-commander', name: { de: 'Abteilungskommandant', en: 'Department commander' } }], [{ id: 'old-1', name: 'Abteilung Alpha' }]);
    const parsed = ChartExport.parse(JSON.parse(json));
    const { definition, report } = rebindDefinition(parsed, target);
    expect(definition.kind === 'structured' && definition.boxes[0]?.binding?.office).toBe('kdt');
    expect(definition.kind === 'structured' && definition.columns[0]?.departmentId).toBe('new-1');
    expect(definition.kind === 'structured' && definition.rows.map((r) => r.office)).toEqual(['department-commander']);
    expect(report).toMatchObject({ officesRebound: 1, officesCleared: ['special'], departmentsRebound: 1, rowsRemoved: 1 });
  });

  it('never turns a department-bound box into a brigade-wide one', () => {
    const chart: ImportedChart = { version: 1, kind: 'imported', scene: { width: 1, height: 1, edges: [], legend: [], nodes: [node('a', { binding: { office: 'commander', departmentId: 'unknown' }, suggested: { office: 'x', departmentId: null } })] } };
    const { definition, report } = rebindDefinition({ definition: chart, offices: {}, departments: {} }, { offices: [{ key: 'commander', name: { de: 'K', en: 'C' } }], departments: [] });
    expect(definition.kind === 'imported' && definition.scene.nodes[0]).toMatchObject({ binding: null });
    expect(definition.kind === 'imported' && definition.scene.nodes[0]).not.toHaveProperty('suggested');
    expect(report.departmentsCleared).toEqual(['unknown']);
  });
});

describe('binding table of an imported chart', () => {
  const holder = (id: string, of: string) => node(id, { kind: 'holder', holderOf: of });
  const chart: ImportedChart = {
    version: 1,
    kind: 'imported',
    scene: {
      width: 10,
      height: 10,
      edges: [],
      legend: [],
      nodes: [
        node('t1', { text: { de: 'stellv. Kommandant' }, area: 'Technik', binding: { office: 'deputy-technik', departmentId: null } }),
        holder('h1', 't1'),
        node('t2', { text: { de: 'stellv. Kommandant' }, area: 'Einsatz' }),
        holder('h2', 't2'),
        node('t3', { text: { de: 'Schriftführer' }, binding: { office: 'secretary', departmentId: 'd1' } }),
        holder('h3', 't3'),
        node('t4', { text: { de: 'Schriftführer' }, binding: { office: 'secretary', departmentId: 'd2' } }),
        holder('h4', 't4'),
        node('free', { text: { de: 'Projekte' } }),
      ],
    },
  };
  it('groups boxes by title and area, one row per function', () => {
    const groups = importedFunctionGroups(chart, 'de');
    expect(groups.map((g) => [g.area, g.nodeIds])).toEqual([['Technik', ['t1']], ['Einsatz', ['t2']], [undefined, ['t3', 't4']]]);
    expect(groups[2]).toMatchObject({ office: 'secretary', departments: 2, brigadeWide: 0 });
    expect(groups[1]?.office).toBeNull();
  });
  it('binds a whole group and keeps the department of every box', () => {
    const next = setNodesOffice(chart, ['t3', 't4'], 'clerk');
    expect(next.scene.nodes.filter((n) => n.binding?.office === 'clerk').map((n) => n.binding?.departmentId)).toEqual(['d1', 'd2']);
    expect(setNodesOffice(next, ['t3'], null).scene.nodes.find((n) => n.id === 't3')?.binding).toBeNull();
  });
});
