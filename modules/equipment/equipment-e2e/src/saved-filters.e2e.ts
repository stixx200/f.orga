import { chooseFirst, expect, login, test } from '../../../../e2e/support';

/**
 * Saved filters of the list of items: save the filters that are set, reset them, restore them with one click, keep them
 * after a reload and remove them again. The location filter narrows the list to one named location (`Item.location`).
 */
test('saved filters of the item list and the location filter', async ({ browser }) => {
  const officer = await login(browser, 'equipment-officer');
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
  await expect(officer.getByText(`Filter „${filterName}“ gespeichert`)).toBeVisible();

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
  await expect(officer.getByText(`Filter „${filterName}“ gespeichert`).first()).toBeVisible();

  // Remove it after a question.
  await officer.getByRole('button', { name: 'Gespeicherte Filter' }).click();
  await menu.getByRole('button', { name: `„${filterName}“ entfernen` }).click();
  await expect(menu.getByText(`„${filterName}“ entfernen?`)).toBeVisible();
  await menu.getByRole('button', { name: 'Entfernen', exact: true }).click();
  await expect(menu.getByRole('button', { name: `„${filterName}“ anwenden` })).toBeHidden();
  await officer.keyboard.press('Escape');

  // The location filter: one location leaves only the items there.
  await officer.getByRole('button', { name: 'Filter zurücksetzen' }).click();
  await expect(search).toHaveValue('');
  const rowsBefore = await main.getByRole('row').count();
  await chooseFirst(main, 'Standort');
  const chosen = (await main.getByLabel('Standort').inputValue()).trim();
  expect(chosen).not.toBe('');
  await expect.poll(async () => main.getByRole('row').count()).toBeLessThanOrEqual(rowsBefore);
  const cells = main.getByRole('row').locator('td:nth-child(3)');
  await expect(cells.first()).toBeVisible();
  const places = await cells.allInnerTexts();
  for (const place of places) expect(place).toContain(chosen.replace(/ \(.*/, ''));
});
