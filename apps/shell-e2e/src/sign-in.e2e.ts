import { type ChildProcess, spawn } from 'node:child_process';
import { ADMIN, api, expect, login, restore, stepUp, test } from '../../../e2e/support';

/** The tab "Anmeldung" holds the ways to sign in; the old addresses of the two former tabs open its sections. */
test('the ways to sign in are on one tab with their state', async ({ browser }) => {
  const page = await login(browser, ADMIN.username);
  await page.goto('/admin/settings');
  await page.getByRole('tab', { name: 'Anmeldung' }).click();
  await expect(page).toHaveURL(/tab=signin/);
  const overview = page.getByRole('table');
  for (const way of ['Benutzername und Passwort', 'Konto der Gemeinde (OIDC)', 'Active Directory']) await expect(overview.getByRole('rowheader', { name: way })).toBeVisible();
  const rowOf = (way: string) => overview.getByRole('row').filter({ has: page.getByRole('rowheader', { name: way, exact: true }) });
  await expect(rowOf('Benutzername und Passwort')).toContainText('Immer möglich');
  await expect(rowOf('Konto der Gemeinde (OIDC)')).toContainText('Aus');

  // The former tab of the municipal account opens the page with that section.
  await page.goto('/admin/settings?tab=oidc');
  await expect(page.getByRole('tab', { name: 'Anmeldung', selected: true })).toBeVisible();
  await expect(page.getByLabel('Aussteller (Issuer)')).toBeVisible();

  // Active Directory: only the Rust backend has it, the others say so.
  await page.goto('/admin/settings?tab=directory');
  await expect(page.getByRole('tab', { name: 'Anmeldung', selected: true })).toBeVisible();
  const state = rowOf('Active Directory');
  await expect(state).toContainText(/Nicht verfügbar|Aus/);
});

/** An account from the directory: switch, search in the directory, name and e-mail taken over. Needs the fake directory. */
test('a user from Active Directory is searched and created without a password', async ({ browser }) => {
  test.skip(!process.env['FORGA_FAKE_DIRECTORY_BIN'], 'needs the Rust backend and the fake directory (FORGA_FAKE_DIRECTORY_BIN)');
  const directory: ChildProcess = spawn(process.env['FORGA_FAKE_DIRECTORY_BIN'] as string, [], { stdio: ['ignore', 'pipe', 'inherit'] });
  try {
    const url = await new Promise<string>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('the fake directory did not start')), 20_000);
      directory.stdout?.on('data', (chunk: Buffer) => {
        const match = /ready (ldap:\/\/\S+)/.exec(String(chunk));
        if (match) {
          clearTimeout(timer);
          resolve(match[1]);
        }
      });
    });
    const page = await login(browser, ADMIN.username);
    await stepUp(page, ADMIN.username);
    const settings = {
      enabled: true,
      urls: [url],
      startTls: false,
      allowInsecure: true,
      baseDn: 'DC=example,DC=local',
      bindDn: 'CN=svc-forga,OU=Dienstkonten,DC=example,DC=local',
      bindPassword: 'service-secret',
      domain: 'EXAMPLE',
      upnSuffix: 'example.local',
      timeoutSeconds: 5,
      mode: 'listed',
      users: [],
    };
    const before = await api<object>(page, 'GET', 'core/settings/directory');
    try {
      await api(page, 'PUT', 'core/settings/directory', settings);
      await page.goto('/admin/settings?tab=directory');
      await expect(page.getByRole('table').getByRole('row').filter({ has: page.getByRole('rowheader', { name: 'Active Directory', exact: true }) })).toContainText('Eingerichtet');
      await page.getByRole('button', { name: 'Verbindung testen' }).click();
      await expect(page.getByText(/Verbindung zu .* funktioniert/)).toBeVisible();
      // The result stays next to the button, and a refused save marks the field.
      await expect(page.getByText(/Letzter Test .*erfolgreich/)).toBeVisible();
      await page.getByLabel('Domänencontroller').fill('');
      await expect(page.getByRole('button', { name: 'Verbindung testen' })).toBeDisabled();
      await page.getByRole('button', { name: 'Speichern' }).click();
      await expect(page.getByText(/Mindestens ein Domänencontroller ist nötig/)).toBeVisible();

      await page.goto('/admin/users');
      await page.getByRole('button', { name: /^\+ Benutzer anlegen$/ }).click();
      await page.getByRole('switch', { name: 'Konto kommt aus dem Active Directory' }).click();
      // No password for such an account.
      await expect(page.getByLabel(/^Passwort/)).toHaveCount(0);
      await page.getByLabel(/^Benutzername/).fill('mmuster');
      await page.getByRole('button', { name: 'Konto abrufen' }).click();
      await expect(page.getByText(/Konto gefunden: MMUSTER/)).toBeVisible();
      await expect(page.getByLabel(/^Anzeigename/)).toHaveValue('MMUSTER');
      await page.getByRole('button', { name: 'Speichern' }).click();
      await expect(page.getByText('Benutzer gespeichert.')).toBeVisible();
      await expect(page.getByRole('row', { name: /mmuster/ })).toContainText('Active Directory');

      // An unknown name is said so, and the account can still be created.
      await page.getByRole('button', { name: /^\+ Benutzer anlegen$/ }).click();
      await page.getByRole('switch', { name: 'Konto kommt aus dem Active Directory' }).click();
      await page.getByLabel(/^Benutzername/).fill('niemand');
      await page.getByRole('button', { name: 'Konto abrufen' }).click();
      await expect(page.getByText(/kein Konto mit diesem Namen gefunden/)).toBeVisible();
    } finally {
      await restore('the settings of Active Directory', async () => {
        const users = await api<{ id: string; username: string }[]>(page, 'GET', 'core/users');
        const created = users.find((u) => u.username === 'mmuster');
        if (created) await api(page, 'PUT', `core/users/${created.id}`, { username: 'mmuster', displayName: 'MMUSTER', roles: [], active: false });
        await api(page, 'PUT', 'core/settings/directory', { ...settings, ...(before as object), enabled: false });
      });
    }
  } finally {
    directory.kill();
  }
});
