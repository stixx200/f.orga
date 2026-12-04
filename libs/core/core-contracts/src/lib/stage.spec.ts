import { SecuritySettings } from './stage.js';

describe('SecuritySettings', () => {
  it('has the second factor switched off by default', () => {
    expect(SecuritySettings.parse({}).mfaEnabled).toBe(false);
  });

  it('keeps an explicit choice', () => {
    expect(SecuritySettings.parse({ mfaEnabled: true }).mfaEnabled).toBe(true);
  });
});
