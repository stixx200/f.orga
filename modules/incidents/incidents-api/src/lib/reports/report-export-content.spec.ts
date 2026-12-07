import type { IncidentStatistics, Location } from '@forga/incidents-contracts';
import { cleanText, coarseLocation, type ExportIncident, type ExportReport, insuranceContent, redactedContent, summaryContent, textOf } from './report-export-content.js';

const location: Location = { street: 'Hauptstraße', houseNumber: '12', postalCode: '89073', city: 'Musterstadt', district: 'Mitte', object: 'Lagerhalle Weber', addition: '', latitude: 48.4, longitude: 9.9 };
const statistics = { mainType: 'fire', ownMunicipality: true, fireSize: 'medium' } as IncidentStatistics;
const incident: ExportIncident = { dispatchNumber: '2026-4711', alarmKeyword: 'B3', keywordName: 'Gebäudebrand', alarmMessage: 'Rauch aus Dach', alarmedAt: '2026-03-10T13:07:00Z', location, statistics };
const report: ExportReport = {
  number: '2026-017',
  primary: true,
  owner: 'Abteilung Mitte',
  status: 'released-billing',
  times: { alarmedAt: '2026-03-10T13:07:00Z', departedAt: '2026-03-10T13:12:00Z', arrivedAt: '2026-03-10T13:20:00Z', endedAt: '2026-03-10T15:41:00Z', returnedAt: '2026-03-10T16:05:00Z' },
  incidentCommander: 'Karl Kommandeur',
  author: 'Anna Autorin',
  personnel: [
    { name: 'Keller, Jonas', guest: false, place: 'LF 16/12', function: 'Maschinist', breathingApparatus: true, injured: true, killed: false },
    { name: 'Max Gast', guest: true, place: 'LF 16/12', function: '', breathingApparatus: false, injured: false, killed: false },
  ],
  vehicles: [{ designation: 'LF 16/12', departedAt: '2026-03-10T13:12:00Z', returnedAt: '2026-03-10T16:05:00Z' }],
  situation: 'Eigentümer Erika Mustermann (Hauptstraße 12, Tel. 0731 123456, erika@example.org) meldet Rauch. Jonas Keller geht unter Atemschutz vor, Kennzeichen MU-XY 12 steht davor.',
  actions: 'Brandbekämpfung durch Keller. Karl Kommandeur leitet.',
  cause: 'Defekt',
  equipment: '',
  parties: [{ role: 'owner', name: 'Erika Mustermann', street: 'Hauptstraße 12', postalCode: '89073', city: 'Musterstadt' }],
  agencies: [{ organization: 'Polizei', forces: 2, vehicles: 1 }],
  injuries: { injured: 1, killed: 0 },
};
const text = (content: unknown[]) => textOf(content).join('\n');

describe('cleanText', () => {
  it('blacks out names, e-mail addresses, phone numbers, addresses with house number and plates', () => {
    const out = cleanText(report.situation, ['Keller, Jonas', 'Erika Mustermann'], '[x]');
    for (const forbidden of ['Erika', 'Mustermann', 'Jonas', 'Keller', 'erika@example.org', '0731 123456', 'Hauptstraße 12', 'MU-XY 12']) expect(out).not.toContain(forbidden);
    expect(out).toContain('[x]');
    expect(out).toContain('Rauch');
  });

  it('keeps words that only contain a name', () => {
    expect(cleanText('Kellerbrand im Keller', ['Keller'], '[x]')).toBe('Kellerbrand im [x]');
  });
});

describe('redacted export', () => {
  const content = text(redactedContent(incident, [report], 'de', false));

  it('has no names, no personal times and no address of persons', () => {
    for (const forbidden of ['Keller', 'Jonas', 'Max Gast', 'Kommandeur', 'Autorin', 'Mustermann', 'Hauptstraße 12', 'Lagerhalle', '13:12', '13:20']) expect(content).not.toContain(forbidden);
  });

  it('shows the crew as numbers, the roles of the parties and a coarse location', () => {
    expect(content).toContain('Maschinist');
    expect(content).toContain('Eigentümer/in');
    expect(content).toContain('Hauptstraße, Mitte');
    expect(coarseLocation(location)).toBe('Hauptstraße, Mitte');
  });

  it('leaves out the free texts unless asked for, then cleaned', () => {
    expect(content).not.toContain('Rauch gemeldet');
    expect(content).toContain('nicht enthalten');
    const withNarrative = text(redactedContent(incident, [report], 'de', true));
    expect(withNarrative).toContain('Brandbekämpfung durch [geschwärzt]');
    for (const forbidden of ['Keller', 'Mustermann', 'erika@example.org', '0731', 'MU-XY']) expect(withNarrative).not.toContain(forbidden);
  });
});

describe('summary', () => {
  const content = text(summaryContent(incident, report, 'de'));

  it('has the features of the incident but no personnel, no times and no persons', () => {
    for (const expected of ['2026-4711', 'Gebäudebrand', 'Rauch aus Dach', 'LF 16/12', 'Defekt', 'Polizei', 'Brandbekämpfung durch']) expect(content).toContain(expected);
    // Names, contact data and plates of the free texts are blacked out as well.
    for (const forbidden of ['Jonas', 'Keller', 'Max Gast', 'Maschinist', 'Kommandeur', 'Autorin', 'Erika', 'Mustermann', 'erika@example.org', '0731', 'MU-XY', '13:12', '13:20', '15:41']) expect(content).not.toContain(forbidden);
    expect(content).not.toMatch(/\d{1,2}:\d{2}/);
  });
});

describe('insurance confirmation', () => {
  const content = text(insuranceContent(incident, [report], 'Freiwillige Feuerwehr Musterstadt', 'Muster Versicherung AG', 'de', new Date('2026-03-12T08:00:00Z')));

  it('confirms date, place, keyword, number and vehicles', () => {
    for (const expected of ['Freiwillige Feuerwehr Musterstadt', 'Hauptstraße 12', 'B3 – Gebäudebrand', '2026-4711', 'LF 16/12', 'Muster Versicherung AG', 'Kommandant/in']) expect(content).toContain(expected);
  });

  it('names no person and tells nothing of the course', () => {
    for (const forbidden of ['Keller', 'Jonas', 'Gast', 'Kommandeur', 'Autorin', 'Mustermann', 'Rauch gemeldet', 'Brandbekämpfung', 'Defekt']) expect(content).not.toContain(forbidden);
  });

  it('is issued without a recipient too', () => {
    expect(text(insuranceContent(incident, [report], 'FFW', '', 'de', new Date()))).not.toContain('ausgestellt für');
  });
});
