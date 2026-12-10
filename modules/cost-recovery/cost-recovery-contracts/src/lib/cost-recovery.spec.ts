import { CostRecoverySettings, DEFAULT_CHARGEABLE_REASONS, MAX_CHARGEABLE_REASONS } from './cost-recovery.js';

describe('cost recovery settings: chargeable reasons', () => {
  it('uses the default presets when stored settings do not have the key', () => {
    const settings = CostRecoverySettings.parse({ authority: 'Stadt Musterstadt' });
    expect(settings.chargeableReasons).toEqual(DEFAULT_CHARGEABLE_REASONS);
    expect(settings.chargeableReasons.length).toBeGreaterThanOrEqual(5);
    expect(settings.chargeableReasons.every((r) => r.de && r.en)).toBe(true);
  });

  it('pins the default texts (the same list is pinned in rust/crates/forga-core/src/settings_defaults.rs)', () => {
    expect(DEFAULT_CHARGEABLE_REASONS).toEqual([
      { de: 'Täuschungsalarm / unbegründeter Alarm einer Brandmeldeanlage', en: 'Deceptive alarm / unfounded alarm of a fire alarm system' },
      { de: 'Fehlalarm durch technischen Defekt einer Brandmeldeanlage', en: 'False alarm caused by a technical defect of a fire alarm system' },
      { de: 'Verursacher bekannt (z. B. Verkehrsunfall, Ölspur)', en: 'Responsible party known (e.g. traffic accident, oil trace)' },
      { de: 'Fahrzeugbrand durch Verschulden des Halters', en: 'Vehicle fire caused by the fault of the keeper' },
      { de: 'Brandsicherheitswache', en: 'Fire watch' },
      { de: 'Einsatz nach vorsätzlich oder grob fahrlässig verursachter Gefahr', en: 'Operation after a danger caused intentionally or by gross negligence' },
      { de: 'Hilfeleistung im Gefahrgutfall', en: 'Assistance in a hazardous materials incident' },
      { de: 'Missbräuchlich ausgelöster Alarm', en: 'Alarm triggered improperly' },
    ]);
  });

  it('keeps an explicitly emptied list', () => {
    expect(CostRecoverySettings.parse({ chargeableReasons: [] }).chargeableReasons).toEqual([]);
  });

  it('limits the count and the length of the entries', () => {
    const entry = { de: 'Grund', en: 'Reason' };
    expect(CostRecoverySettings.safeParse({ chargeableReasons: Array.from({ length: MAX_CHARGEABLE_REASONS }, () => entry) }).success).toBe(true);
    expect(CostRecoverySettings.safeParse({ chargeableReasons: Array.from({ length: MAX_CHARGEABLE_REASONS + 1 }, () => entry) }).success).toBe(false);
    expect(CostRecoverySettings.safeParse({ chargeableReasons: [{ de: 'x'.repeat(201), en: 'ok' }] }).success).toBe(false);
    expect(CostRecoverySettings.safeParse({ chargeableReasons: [{ de: '', en: 'ok' }] }).success).toBe(false);
  });
});
