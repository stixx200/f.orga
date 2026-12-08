import { ADMIN, api, download, expect, login, restore, test } from '../../../e2e/support';

test('forgotten password and reset page', async ({ page }) => {
  await page.goto('/');
  await page.getByRole('button', { name: 'Passwort vergessen?' }).click();
  await page.getByRole('dialog').getByLabel('Benutzername oder E-Mail').fill('gibt-es-nicht');
  await page.getByRole('dialog').getByRole('button', { name: 'Link senden' }).click();
  await expect(page.getByText(/Wenn es das Konto gibt/)).toBeVisible();

  await page.goto('/reset-password?token=ungueltig-ungueltig');
  await page.getByLabel(/^Neues Passwort$|^Neues Passwort \*/).fill('ganz-neues-passwort');
  await page.getByLabel(/wiederholen/).fill('ganz-neues-passwort');
  await page.getByRole('button', { name: 'Passwort setzen' }).click();
  await expect(page.getByText('Der Link ist ungültig, abgelaufen oder wurde schon benutzt.')).toBeVisible();
});

test('global search, data protection and export', async ({ browser }) => {
  const page = await login(browser, ADMIN.username);
  await page.getByRole('textbox', { name: 'Personen, Fahrzeuge, Einsätze suchen' }).fill('HLF');
  await page.getByRole('option', { name: /HLF 20/ }).first().click();
  await expect(page.getByRole('heading', { name: 'Fahrzeuge', level: 1 })).toBeVisible();

  // Retention periods show how many records each rule would affect now.
  await page.goto('/admin/settings?tab=retention');
  await expect(page.getByRole('heading', { name: 'Aufbewahrungsfristen' })).toBeVisible();
  await expect(page.getByRole('columnheader', { name: 'Jetzt betroffen' })).toBeVisible();

  await page.goto('/admin/settings');
  await page.getByRole('tab', { name: 'Export' }).click();
  const masterdata = await download(page, () => page.getByRole('link', { name: 'Stammdaten exportieren' }).click());
  expect(masterdata.name).toMatch(/^forga-masterdata-.*\.json$/);
  expect(JSON.parse(masterdata.content.toString('utf8'))).toBeTruthy();

  await page.getByRole('tab', { name: 'Feuerwehr' }).click();
  await expect(page.getByText('Wappen', { exact: true })).toBeVisible();
  await expect(page.getByLabel('Einwohnerzahl')).toBeVisible();

  // Sign-in with the municipal account is configured here; off by default, so the login page has no button.
  await page.getByRole('tab', { name: 'Anmeldung' }).click();
  await page.getByRole('button', { name: /Konto der Gemeinde \(OIDC\)/ }).click();
  await expect(page.getByLabel('Aussteller (Issuer)')).toBeVisible();
  await expect(page.getByRole('switch', { name: 'Anmeldung mit dem Konto der Gemeinde anbieten' })).not.toBeChecked();

  // The modules page lists the installed modules.
  await page.goto('/admin/modules');
  await expect(page.getByRole('heading', { name: 'Module', level: 1 })).toBeVisible();
});

/** Without a role there are no lists: the navigation has no "Listen" entry, the page itself still explains it. */
test('navigation hides lists for an account without lists', async ({ browser }) => {
  const admin = await login(browser, ADMIN.username);
  const username = `e2e-nolists-${Date.now()}`;
  const password = 'Leiter-Schlauch-Abend-2026';
  const created = await api<{ id: string }>(admin, 'POST', 'core/users', { username, displayName: 'E2E Ohne Listen', password, roles: [] });
  try {
    const page = await login(browser, username, { password, stepUp: false });
    await expect(page.getByRole('link', { name: 'Startseite' })).toBeVisible();
    await expect(page.getByRole('link', { name: 'Listen', exact: true })).toHaveCount(0);
    await page.goto('/lists');
    await expect(page.getByText('Für Ihre Rollen gibt es keine Listen.')).toBeVisible();
    // The administrator holds lists: the entry is there.
    await expect(admin.getByRole('link', { name: 'Listen', exact: true })).toBeVisible();
  } finally {
    await restore('the e2e user', async () => {
      await api(admin, 'PUT', `core/users/${created.id}`, { username, displayName: 'E2E Ohne Listen', roles: [], active: false });
    });
  }
});
