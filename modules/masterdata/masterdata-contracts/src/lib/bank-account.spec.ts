import { BankAccount, payoutAccountKind } from './person.js';

describe('BankAccount', () => {
  it('accepts a bank account or a business partner account', () => {
    expect(BankAccount.parse({ iban: 'DE02 1203 0000 0000 2020 51', accountHolder: '' })).toMatchObject({ iban: 'DE02120300000000202051', businessPartner: '', contractAccount: '' });
    expect(BankAccount.parse({ iban: '', accountHolder: '', businessPartner: '1000000001', contractAccount: '2000000001' })).toMatchObject({ businessPartner: '1000000001' });
  });

  it('refuses both kinds at once and invalid numbers', () => {
    expect(BankAccount.safeParse({ iban: 'DE02120300000000202051', accountHolder: '', businessPartner: '1000000001' }).success).toBe(false);
    expect(BankAccount.safeParse({ iban: '', accountHolder: '', businessPartner: 'a b' }).success).toBe(false);
    // A leading sign could be read as a formula; a contract account needs its business partner.
    expect(BankAccount.safeParse({ iban: '', accountHolder: '', businessPartner: '-123' }).success).toBe(false);
    expect(BankAccount.safeParse({ iban: '', accountHolder: '', contractAccount: '2000000001' }).success).toBe(false);
    expect(BankAccount.safeParse({ iban: '', accountHolder: '', contractAccount: '1'.repeat(21) }).success).toBe(false);
  });

  it('tells the payout kind', () => {
    expect(payoutAccountKind({ businessPartner: '1' })).toBe('business-partner');
    expect(payoutAccountKind({ businessPartner: '' })).toBe('bank');
    expect(payoutAccountKind(undefined)).toBe('bank');
  });
});
