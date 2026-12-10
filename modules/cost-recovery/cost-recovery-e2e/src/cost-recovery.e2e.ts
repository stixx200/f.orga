import { expect, login, test } from '../../../../e2e/support';

/**
 * The commander assesses a released false alarm as chargeable while creating the cost notice (reason, legal ground), adds
 * material, issues it and cancels it again (so the demo data stays reusable).
 */
test('cost notice for an incident released for billing', async ({ browser }) => {
  const page = await login(browser, 'commander');
  await page.goto('/cost-recovery/candidates');
  await expect(page.getByRole('heading', { name: 'Einsätze zur Abrechnung', level: 1 })).toBeVisible();
  // A false alarm of a fire alarm system without notice, otherwise a draft left by an earlier run.
  const create = page.getByRole('row').filter({ hasText: 'BMA' }).getByRole('button', { name: 'Bescheid erstellen' }).first();
  const draft = page.getByRole('row').filter({ hasText: 'Entwurf' }).getByRole('button', { name: 'Öffnen' }).first();
  await expect(create.or(draft).first()).toBeVisible();
  if (await create.isVisible()) {
    await create.click();
    const dialog = page.getByRole('dialog');
    await dialog.getByLabel(/Kostenpflichtig, weil/).fill('E2E: Fehlalarm der Brandmeldeanlage');
    await dialog.getByRole('button', { name: 'Bescheid erstellen' }).click();
  } else await draft.click();
  await expect(page.getByRole('heading', { name: /Kostenbescheid KE-\d{4}-\d{3}/, level: 1 })).toBeVisible();
  await expect(page.getByText('Kostenpflicht', { exact: true })).toBeVisible();
  await expect(page.getByText('Entwurf', { exact: true })).toBeVisible();
  await expect(page.getByRole('textbox', { name: 'Bezeichnung' }).first()).toHaveValue(/Personal/);

  // Material from the settings.
  await page.getByRole('combobox', { name: '+ Position (Material, Kosten Dritter, …)' }).click();
  await page.getByRole('option', { name: /Ölbindemittel/ }).click();
  await page.getByRole('button', { name: 'Speichern' }).click();
  await expect(page.getByText('Bescheid gespeichert')).toBeVisible();

  await page.getByRole('button', { name: 'Zur Prüfung' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Zur Prüfung' }).click();
  await expect(page.getByText('Zur Prüfung', { exact: true }).first()).toBeVisible();
  await page.getByRole('button', { name: 'Erlassen' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Erlassen' }).click();
  await expect(page.getByText(/Das PDF ist unveränderlich abgelegt/)).toBeVisible();
  await expect(page.getByRole('link', { name: 'Bescheid (PDF)' })).toBeVisible();

  // Waiver: the notice is cancelled with a reason.
  await page.getByRole('button', { name: 'Aufheben …' }).click();
  await page.getByRole('dialog').getByLabel(/Begründung/).fill('E2E: Verzicht wegen unbilliger Härte');
  await page.getByRole('dialog').getByRole('button', { name: 'Aufheben' }).click();
  await expect(page.getByText(/Aufgehoben am/)).toBeVisible();
});
