import { DEFAULT_CHARGEABLE_REASONS, IncidentSettings, MAX_CHARGEABLE_REASONS } from './settings.js';

describe('incident settings: chargeable reasons', () => {
  it('uses the default presets when stored settings do not have the key', () => {
    const settings = IncidentSettings.parse({ homeMunicipalities: ['Musterstadt'] });
    expect(settings.chargeableReasons).toEqual(DEFAULT_CHARGEABLE_REASONS);
    expect(settings.chargeableReasons.length).toBeGreaterThanOrEqual(5);
    expect(settings.chargeableReasons.every((r) => r.de && r.en)).toBe(true);
  });

  it('keeps an explicitly emptied list', () => {
    expect(IncidentSettings.parse({ chargeableReasons: [] }).chargeableReasons).toEqual([]);
  });

  it('limits the count and the length of the entries', () => {
    const entry = { de: 'Grund', en: 'Reason' };
    expect(IncidentSettings.safeParse({ chargeableReasons: Array.from({ length: MAX_CHARGEABLE_REASONS }, () => entry) }).success).toBe(true);
    expect(IncidentSettings.safeParse({ chargeableReasons: Array.from({ length: MAX_CHARGEABLE_REASONS + 1 }, () => entry) }).success).toBe(false);
    expect(IncidentSettings.safeParse({ chargeableReasons: [{ de: 'x'.repeat(201), en: 'ok' }] }).success).toBe(false);
    expect(IncidentSettings.safeParse({ chargeableReasons: [{ de: '', en: 'ok' }] }).success).toBe(false);
  });
});
