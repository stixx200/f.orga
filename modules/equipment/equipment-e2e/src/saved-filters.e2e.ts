import { api, choose, expect, login, restore, test, USERS } from '../../../../e2e/support';

/**
 * Saved filters of the list of items: save the filters that are set, reset them, restore them with one click, keep them
 * after a reload and remove them again.
 */
test('saved filters of the item list', async ({ browser }) => {
  const officer = await login(browser, USERS.equipmentOfficer);
  await officer.goto('/equipment/items');
  await expect(officer.getByRole('heading', { name: 'Geräte', level: 1 })).toBeVisible();
  const main = officer.getByRole('main');
  const search = main.getByLabel('Suche');
  const filterName = `Pressluftatmer ${Date.now()}`;

  // Without a filter set, nothing is saved and nothing can be reset.
  await expect(officer.getByRole('button', { name: 'Filter zurücksetzen' })).toBeDisabled();
  await officer.getByRole('button', { name: 'Gespeicherte Filter' }).click();
  await expect(officer.getByText('Stellen Sie zuerst Filter ein, die Sie speichern möchten.').first()).toBeVisible();
  await expect(officer.getByRole('button', { name: 'Speichern', exact: true })).toBeDisabled();
  await officer.keyboard.press('Escape');

  // Save a filter.
  await search.fill('Pressluftatmer');
  await expect(officer.getByRole('button', { name: 'Filter zurücksetzen' })).toBeEnabled();
  await officer.getByRole('button', { name: 'Gespeicherte Filter' }).click();
  const menu = officer.getByRole('dialog', { name: 'Gespeicherte Filter' });
  await menu.getByLabel('Name des Filters').fill(filterName);
  await menu.getByLabel('Name des Filters').press('Enter');
  await expect(officer.getByText('Filter gespeichert')).toBeVisible();

  // Reset: the search field is empty, the filter is still saved.
  await officer.getByRole('button', { name: 'Filter zurücksetzen' }).click();
  await expect(search).toHaveValue('');
  await expect(officer.getByRole('button', { name: 'Filter zurücksetzen' })).toBeDisabled();

  // Restore it with one click, also after a reload.
  await officer.reload();
  await expect(search).toHaveValue('');
  await officer.getByRole('button', { name: 'Gespeicherte Filter' }).click();
  await officer.getByRole('button', { name: `„${filterName}“ anwenden` }).click();
  await expect(search).toHaveValue('Pressluftatmer');
  await expect(menu).toBeHidden();

  // Saving the same name again asks before it replaces the filter.
  await officer.getByRole('button', { name: 'Gespeicherte Filter' }).click();
  await menu.getByLabel('Name des Filters').fill(filterName);
  await menu.getByRole('button', { name: 'Speichern', exact: true }).click();
  await expect(menu.getByText(`Es gibt schon einen Filter „${filterName}“. Ersetzen?`)).toBeVisible();
  await menu.getByRole('button', { name: 'Ersetzen' }).click();
  await expect(officer.getByText('Filter gespeichert').first()).toBeVisible();

  // Remove it after a question.
  await officer.getByRole('button', { name: 'Gespeicherte Filter' }).click();
  await menu.getByRole('button', { name: `„${filterName}“ entfernen` }).click();
  await expect(menu.getByText(`„${filterName}“ entfernen?`)).toBeVisible();
  await expect(menu.getByRole('button', { name: 'Behalten' })).toBeFocused();
  await menu.getByRole('button', { name: 'Entfernen', exact: true }).click();
  await expect(menu.getByRole('button', { name: `„${filterName}“ anwenden` })).toBeHidden();
  // The focus is not lost: it moves to the name field.
  await expect(menu.getByLabel('Name des Filters')).toBeFocused();
  await officer.keyboard.press('Escape');

  await officer.getByRole('button', { name: 'Filter zurücksetzen' }).click();
  await expect(search).toHaveValue('');
});

/**
 * The location filter: the test makes its own location and item, so it does not depend on the seed data. One location
 * leaves only the items there, and the value of the "Standort" column of every row names it. The filter offers what the column shows: named locations,
 * stations and vehicles.
 */
test('location filter of the item list', async ({ browser }) => {
  const officer = await login(browser, USERS.equipmentOfficer);
  const stamp = Date.now();
  const placeName = `Filterlager ${stamp}`;
  const number = `E2E-F-${stamp}`;
  const previous = await api<{ locations?: string[] } | null>(officer, 'GET', 'core/settings/equipment.settings');
  const previousLocations = previous?.locations ?? [];
  try {
    await api(officer, 'PUT', 'core/settings/equipment.settings', { ...previous, locations: [...previousLocations, placeName] });
    const departments = await api<{ id: string; name: string }[]>(officer, 'GET', 'masterdata/departments');
    const departmentId = departments.find((d) => d.name === 'Abteilung Musterstadt')?.id;
    expect(departmentId, 'the seed data has the department "Abteilung Musterstadt"').toBeTruthy();
    await api(officer, 'POST', 'equipment/items', { inventoryNumber: number, name: 'E2E-Filtergerät', typeKey: 'pressure-hose-b', categoryKey: 'hoses', departmentId, barcode: number, location: placeName });

    await officer.goto('/equipment/items');
    const main = officer.getByRole('main');
    // Wait for the loaded table (at least one data row), then read the count.
    const dataRows = main.getByRole('row').filter({ has: officer.locator('td') });
    await expect(dataRows.first()).toBeVisible();
    const rowsBefore = await dataRows.count();
    expect(rowsBefore).toBeGreaterThan(1);

    await choose(main, 'Standort', placeName);
    await expect(dataRows).toHaveCount(1);
    await expect(officer.getByRole('button', { name: 'Filter zurücksetzen' })).toBeEnabled();
    // The column is found by its header, not by its position.
    const headers = await main.getByRole('columnheader').allInnerTexts();
    const column = headers.findIndex((h) => h.trim().toLowerCase() === 'standort');
    expect(column, 'the table has a "Standort" column').toBeGreaterThanOrEqual(0);
    const places = await dataRows.locator('td').nth(column).allInnerTexts();
    expect(places).toHaveLength(1);
    expect(places[0]).toContain(placeName);

    // A vehicle of the place column can be chosen too: every row names it.
    await officer.getByRole('button', { name: 'Filter zurücksetzen' }).click();
    await expect.poll(async () => dataRows.count()).toBe(rowsBefore);
    await choose(main, 'Standort', /Florian Musterstadt 2\/47/);
    await expect(dataRows.first()).toBeVisible();
    const vehiclePlaces = await dataRows.locator('td').nth(column).allInnerTexts();
    expect(vehiclePlaces.length).toBeGreaterThan(0);
    for (const text of vehiclePlaces) expect(text).toContain('Florian Musterstadt 2/47');
    await expect(main.getByRole('row').filter({ hasText: number })).toHaveCount(0);

    // Reset shows all items again.
    await officer.getByRole('button', { name: 'Filter zurücksetzen' }).click();
    await expect.poll(async () => dataRows.count()).toBe(rowsBefore);
  } finally {
    await restore('equipment.settings locations', () => api(officer, 'PUT', 'core/settings/equipment.settings', previous ? { ...previous, locations: previousLocations } : { locations: previousLocations }));
  }
});
