import { ADMIN, api, choose, expect, login, test, USERS } from '../../../../e2e/support';

/** The administrator adds, edits and removes a department with station and vehicle. */
test('administrator maintains the organization', async ({ browser }) => {
  const name = `E2E-Einheit-${Date.now()}`;
  const page = await login(browser, ADMIN.username);
  await page.goto('/masterdata/organization');
  await expect(page.getByRole('heading', { name: 'Organisation', level: 1 })).toBeVisible();

  // Add a command unit.
  await page.getByRole('button', { name: '+ Abteilung anlegen' }).click();
  let dialog = page.getByRole('dialog');
  await dialog.getByLabel(/^Name/).fill(name);
  await dialog.getByLabel(/^Kurzname/).fill('E2E');
  await choose(page, 'Typ', 'Führungseinheit');
  await dialog.getByRole('button', { name: 'Speichern' }).click();
  await expect(page.getByRole('heading', { name })).toBeVisible();

  // Edit it.
  await page.getByRole('button', { name: 'Bearbeiten' }).click();
  dialog = page.getByRole('dialog');
  await dialog.getByLabel(/^Kurzname/).fill('E2E geändert');
  await dialog.getByRole('button', { name: 'Speichern' }).click();
  await expect(page.getByText('E2E geändert')).toBeVisible();

  // Station and vehicle.
  await page.getByRole('button', { name: '+ Wache' }).click();
  dialog = page.getByRole('dialog');
  await dialog.getByLabel(/^Name/).fill('E2E-Wache');
  await dialog.getByRole('button', { name: 'Speichern' }).click();
  await expect(page.getByRole('cell', { name: 'E2E-Wache' })).toBeVisible();
  await page.getByRole('button', { name: '+ Fahrzeug' }).click();
  dialog = page.getByRole('dialog');
  await dialog.getByLabel(/^Bezeichnung/).fill('E2E-KdoW');
  await choose(page, 'Fahrzeugtyp', 'KdoW');
  await dialog.getByRole('button', { name: 'Speichern' }).click();
  // A new vehicle opens on its own page; delete it there, then back to the department.
  await expect(page.getByRole('heading', { name: /E2E-KdoW/, level: 1 })).toBeVisible();
  await page.getByRole('button', { name: 'Löschen …' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Löschen' }).click();
  await expect(page.getByRole('heading', { name: 'Fahrzeuge', level: 1 })).toBeVisible();
  await page.goto('/masterdata/organization');
  await page.getByText(name).first().click();
  await expect(page.getByRole('heading', { name })).toBeVisible();

  // The department cannot be removed while it has a station.
  await page.getByRole('button', { name: 'Löschen …' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Löschen' }).click();
  await expect(page.getByText('Der Abteilung sind noch Wachen zugeordnet.')).toBeVisible();
  await page.getByRole('dialog').getByRole('button', { name: 'Abbrechen' }).click();

  // Remove station and department.
  await page.getByRole('cell', { name: 'E2E-Wache' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Löschen …' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Löschen' }).click();
  await expect(page.getByRole('cell', { name: 'E2E-Wache' })).toHaveCount(0);
  await page.getByRole('button', { name: 'Löschen …' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Löschen' }).click();
  await expect(page.getByText(name)).toHaveCount(0);
});

/**
 * A department shows its member count only where the viewer may read persons; elsewhere the count is left out (not "0").
 * Checked for the roles whose person rights differ per department.
 */
test('organization shows member counts only where persons may be read', async ({ browser }) => {
  for (const username of [USERS.commander, USERS.groupLeader, USERS.member]) {
    const page = await login(browser, username);
    const { permissions } = await api<{ permissions: Record<string, 'brigade' | string[]> }>(page, 'GET', 'core/session');
    const grant = permissions['masterdata.persons.read'];
    const departments = await api<{ id: string; name: string }[]>(page, 'GET', 'masterdata/departments');
    await page.goto('/masterdata/organization');
    await expect(page.getByRole('heading', { name: 'Organisation', level: 1 })).toBeVisible();
    for (const department of departments) {
      // Label and description (type and count) share the body of the tree entry.
      const entry = page.getByText(department.name, { exact: true }).first().locator('xpath=ancestor::*[contains(@class,"NavLink-body")][1]');
      await expect(entry).toBeVisible();
      const mayRead = grant === 'brigade' || (Array.isArray(grant) && grant.includes(department.id));
      if (mayRead) await expect(entry).toContainText(/· \d+ Mitglied(er)?$/);
      else await expect(entry).not.toContainText('Mitglied');
    }
  }
});
