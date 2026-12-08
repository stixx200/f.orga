import { ADMIN, api, choose, expect, login, restore, test } from '../../../../e2e/support';

/**
 * A role chosen in the editor but not added with "+ Rolle zuweisen" must not be dropped silently: the editor says so and
 * blocks saving. Removing the last role of an existing account asks for confirmation first.
 */
test('user editor: pending role blocks saving, removing all roles asks first', async ({ browser }) => {
  const admin = await login(browser, ADMIN.username);
  const username = `e2e-roles-${Date.now()}`;
  await admin.goto('/admin/users');
  await admin.getByRole('button', { name: '+ Benutzer anlegen' }).click();
  const form = admin.locator('form').filter({ has: admin.getByRole('button', { name: '+ Rolle zuweisen' }) });
  await form.getByLabel(/^Benutzername/).fill(username);
  await form.getByLabel(/^Anzeigename/).fill('E2E Rollen');
  await form.getByLabel(/^Passwort/).fill('Leiter-Schlauch-Abend-2026');

  // Chosen, not added: hint and disabled save.
  await choose(form, 'Rolle', 'Atemschutzgerätewart');
  await expect(admin.getByText(/Die gewählte Rolle ist noch nicht hinzugefügt/)).toBeVisible();
  await expect(admin.getByRole('button', { name: 'Speichern' })).toBeDisabled();
  await admin.getByRole('button', { name: '+ Rolle zuweisen' }).click();
  await expect(admin.getByText(/Die gewählte Rolle ist noch nicht hinzugefügt/)).toHaveCount(0);
  await admin.getByRole('button', { name: 'Speichern' }).click();
  await expect(admin.getByText('Benutzer gespeichert.')).toBeVisible();

  try {
    // Remove the only role of the existing account: confirmation, and cancelling keeps the account unchanged.
    await admin.getByRole('button', { name: 'Rolle entfernen' }).click();
    await admin.getByRole('button', { name: 'Speichern' }).click();
    const dialog = admin.getByRole('dialog');
    await expect(dialog.getByText('Dieses Konto hätte danach keine Rolle und sieht keine Daten.')).toBeVisible();
    await dialog.getByRole('button', { name: 'Abbrechen' }).click();
    const users = await api<{ username: string; roles: unknown[] }[]>(admin, 'GET', 'core/users');
    expect(users.find((u) => u.username === username)?.roles).toHaveLength(1);
  } finally {
    await restore('the e2e user', async () => {
      const users = await api<{ id: string; username: string }[]>(admin, 'GET', 'core/users');
      const created = users.find((u) => u.username === username);
      if (created) await api(admin, 'PUT', `core/users/${created.id}`, { username, displayName: 'E2E Rollen', roles: [], active: false });
    });
  }
});

/** A role that was added and removed again is not pending: the add row is empty and saving works. */
test('user editor: adding and removing a role leaves the add row empty', async ({ browser }) => {
  const admin = await login(browser, ADMIN.username);
  const username = `e2e-roles2-${Date.now()}`;
  await admin.goto('/admin/users');
  await admin.getByRole('button', { name: '+ Benutzer anlegen' }).click();
  const form = admin.locator('form').filter({ has: admin.getByRole('button', { name: '+ Rolle zuweisen' }) });
  await form.getByLabel(/^Benutzername/).fill(username);
  await form.getByLabel(/^Anzeigename/).fill('E2E Rollen 2');
  await form.getByLabel(/^Passwort/).fill('Leiter-Schlauch-Abend-2026');
  await choose(form, 'Rolle', 'Atemschutzgerätewart');
  await admin.getByRole('button', { name: '+ Rolle zuweisen' }).click();
  await admin.getByRole('button', { name: 'Rolle entfernen' }).click();
  await expect(admin.getByText(/Die gewählte Rolle ist noch nicht hinzugefügt/)).toHaveCount(0);
  await expect(admin.getByRole('button', { name: 'Speichern' })).toBeEnabled();
  await admin.getByRole('button', { name: 'Speichern' }).click();
  await expect(admin.getByText('Benutzer gespeichert.')).toBeVisible();
  await restore('the e2e user', async () => {
    const users = await api<{ id: string; username: string }[]>(admin, 'GET', 'core/users');
    const created = users.find((u) => u.username === username);
    if (created) await api(admin, 'PUT', `core/users/${created.id}`, { username, displayName: 'E2E Rollen 2', roles: [], active: false });
  });
});
