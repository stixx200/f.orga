import { ADMIN, api, expect, login, restore, test } from '../../../../e2e/support';

const cell = (id: string, value: string, fill: string, x: number, y: number) =>
  `<mxCell id="${id}" parent="1" value="${value}" style="fillColor=${fill};strokeColor=default;fontColor=#000000" vertex="1"><mxGeometry x="${x}" y="${y}" width="200" height="20" as="geometry"/></mxCell>`;

/** Synthetic chart (no real names): two areas (green / red), each with its own deputy under the same title. */
function drawio(title: string): string {
  const body = [
    cell('a1', 'Sachgebiet Technik', '#60a917', 0, 0),
    cell('a2', title, '#d5e8d4', 0, 20),
    cell('a3', '', '#f5f5f5', 0, 40),
    cell('b1', 'Sachgebiet Einsatz', '#a20025', 300, 0),
    cell('b2', title, '#f8cecc', 300, 20),
    cell('b3', '', '#f5f5f5', 300, 40),
  ].join('');
  return `<mxfile><diagram name="Chart"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/>${body}</root></mxGraphModel></diagram></mxfile>`;
}

/**
 * The administrator imports a draw.io chart in which the same function exists once per area: every area gets its own
 * function (and so its own holder), the binding table lists one row per function and area, and the chart prints on one page.
 */
test('organization chart: deputy per area from a draw.io import', async ({ browser }) => {
  const title = `Stellv. E2E-Leitung ${Date.now()}`;
  const page = await login(browser, ADMIN.username);
  const created: string[] = [];
  try {
    await api(page, 'DELETE', 'masterdata/organization-chart');
    await page.goto('/masterdata/organization?tab=chart');
    await page.getByRole('button', { name: 'draw.io-Datei importieren' }).waitFor();
    const chooser = page.waitForEvent('filechooser');
    await page.getByRole('button', { name: 'draw.io-Datei importieren' }).click();
    await (await chooser).setFiles({ name: 'chart.drawio', mimeType: 'application/xml', buffer: Buffer.from(drawio(title)) });

    // Two functions are proposed: one per area, named after the area.
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByRole('textbox', { name: 'Name (deutsch)' })).toHaveCount(2);
    await expect(dialog.getByRole('textbox', { name: 'Name (deutsch)' }).first()).toHaveValue(`${title} (Technik)`);
    await expect(dialog.getByRole('textbox', { name: 'Name (deutsch)' }).last()).toHaveValue(`${title} (Einsatz)`);
    await dialog.getByRole('button', { name: /übernehmen|anwenden/i }).last().click();

    // The binding table has one row per function and area (not per box).
    await expect(page.getByText('Aufbau bearbeiten')).toBeVisible();
    await expect(page.getByRole('row', { name: new RegExp(`${title}.*Technik`) })).toHaveCount(1);
    await expect(page.getByRole('row', { name: new RegExp(`${title}.*Einsatz`) })).toHaveCount(1);
    await page.getByRole('button', { name: 'Speichern' }).click();
    await expect(page.getByText('Organigramm gespeichert', { exact: false }).first()).toBeVisible();

    // Both areas hold different offices in the stored definition.
    const stored = await api<{ definition: { scene: { nodes: { text?: { de: string }; binding?: { office: string } | null }[] } } }>(page, 'GET', 'masterdata/organization-chart');
    const offices = stored.definition.scene.nodes.filter((n) => n.text?.de === title).map((n) => n.binding?.office);
    expect(offices).toHaveLength(2);
    expect(new Set(offices).size).toBe(2);
    created.push(...(offices as string[]));

    // Printing: one copy of the chart directly below `body`, everything else removed from the layout.
    await page.emulateMedia({ media: 'print' });
    await page.evaluate(() => window.dispatchEvent(new Event('beforeprint')));
    await expect(page.locator('body > .orgchart-print-root svg')).toBeVisible();
    await expect(page.locator('#root')).toBeHidden();
    await page.emulateMedia({ media: 'screen' });
    await page.evaluate(() => window.dispatchEvent(new Event('afterprint')));
    await expect(page.locator('body > .orgchart-print-root')).toHaveCount(0);
  } finally {
    await restore('organization chart', () => api(page, 'DELETE', 'masterdata/organization-chart'));
    for (const key of created) {
      await restore(`office ${key}`, async () => {
        const entries = await api<{ id: string; key: string }[]>(page, 'GET', 'masterdata/catalog?kind=office');
        const entry = entries.find((e) => e.key === key);
        if (entry) await api(page, 'DELETE', `masterdata/catalog/${entry.id}`);
      });
    }
  }
});
