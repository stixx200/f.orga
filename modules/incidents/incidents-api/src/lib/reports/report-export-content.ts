import type { Language } from '@forga/core-contracts';
import type { IncidentStatistics, Location } from '@forga/incidents-contracts';
import { heading, paragraph, statisticsBlock, table, TEXT } from './report-pdf.js';

/** What the export variants need of an incident; plain data, so the contents can be tested without a database. */
export interface ExportIncident {
  dispatchNumber: string;
  alarmKeyword: string;
  keywordName: string;
  alarmMessage: string;
  alarmedAt: string;
  location: Location;
  statistics: IncidentStatistics | null;
}

export interface ExportReport {
  number: string;
  primary: boolean;
  /** Department or unit name. */
  owner: string;
  status: string;
  times: { alarmedAt: string; departedAt: string | null; arrivedAt: string | null; endedAt: string | null; returnedAt: string };
  incidentCommander: string;
  author: string;
  personnel: { name: string; guest: boolean; place: string; function: string; breathingApparatus: boolean; injured: boolean; killed: boolean }[];
  vehicles: { designation: string; departedAt: string | null; returnedAt: string | null }[];
  situation: string;
  actions: string;
  cause: string;
  equipment: string;
  parties: { role: string; name: string; street: string; postalCode: string; city: string }[];
  agencies: { organization: string; forces: number | null; vehicles: number | null }[];
  injuries: { injured: number; killed: number };
}

/** Texts of the variants that are not the plain report (the report texts come from `TEXT` of the report PDF). */
const EXPORT_TEXT = {
  de: {
    redactedTitle: (dispatch: string) => `Einsatzbericht ${dispatch} (geschwärzt)`,
    redactedNote: 'Auszug ohne Namen, personenbezogene Zeiten und Anschriften von Personen (Datenschutz).',
    summaryTitle: (dispatch: string) => `Kurzbericht Einsatz ${dispatch}`,
    summaryNote: 'Kurzbericht ohne Personal, Zeiten und Angaben zu Personen.',
    insuranceTitle: 'Einsatzbestätigung',
    dateOnly: 'Datum',
    unitOfForce: (n: number) => `Einsatzkraft ${n}`,
    crew: 'Besatzung (ohne Namen)',
    crewColumns: ['Nr.', 'Fahrzeug / Bereitschaft', 'Funktion', 'AS'],
    partiesOnly: 'Beteiligte (nur Rollen)',
    narrativeNote: 'Die Freitexte wurden automatisch bereinigt (Namen, Anschriften, Telefonnummern, E-Mail-Adressen, Kennzeichen). Bitte vor der Weitergabe prüfen.',
    narrativeOmitted: 'Die Freitexte (Lage, Maßnahmen, Ursache) sind in dieser Fassung nicht enthalten.',
    redactedMark: '[geschwärzt]',
    injuredCounts: (injured: number, killed: number) => `Verletzte Einsatzkräfte: ${injured}, getötete: ${killed}`,
    insuranceIntro: (brigade: string, date: string, time: string, keyword: string, place: string, number: string) =>
      `Hiermit wird bestätigt, dass die ${brigade} am ${date} um ${time} Uhr zu einem Einsatz (${keyword}) alarmiert wurde und im Einsatz war. Einsatzort: ${place}. Einsatznummer: ${number}.`,
    insuranceEnd: (time: string) => `Der Einsatz endete am selben Tag um ${time} Uhr.`,
    insuranceEndOther: (date: string) => `Der Einsatz endete am ${date}.`,
    insuranceVehicles: 'Eingesetzte Fahrzeuge',
    insuranceFor: 'Diese Bestätigung wird ausgestellt für',
    insuranceNoDetails: 'Die Bestätigung enthält keine Angaben zu Personen und keine Beschreibung des Einsatzverlaufs.',
    placeDate: 'Ort, Datum',
    signer: 'Kommandant/in',
    brigadeFallback: 'Feuerwehr',
    issued: (date: string) => `Ausgestellt am ${date}`,
    sectionReport: (number: string) => `Bericht ${number}`,
    fullTitle: (dispatch: string) => `Einsatz ${dispatch}: Vollständiger Export`,
    fullNote: (n: number) => `Enthält ${n} Bericht(e) mit allen Angaben (Personal, Zeiten, Beteiligte). Vertraulich behandeln.`,
  },
  en: {
    redactedTitle: (dispatch: string) => `Incident report ${dispatch} (redacted)`,
    redactedNote: 'Extract without names, personal times and addresses of persons (data protection).',
    summaryTitle: (dispatch: string) => `Summary of incident ${dispatch}`,
    summaryNote: 'Summary without personnel, times and details about persons.',
    insuranceTitle: 'Confirmation of operation',
    dateOnly: 'Date',
    unitOfForce: (n: number) => `Member ${n}`,
    crew: 'Crew (without names)',
    crewColumns: ['No.', 'Vehicle / standby', 'Function', 'BA'],
    partiesOnly: 'Involved parties (roles only)',
    narrativeNote: 'The free texts were cleaned automatically (names, addresses, phone numbers, e-mail addresses, plates). Please check before passing on.',
    narrativeOmitted: 'The free texts (situation, actions, cause) are not part of this version.',
    redactedMark: '[redacted]',
    injuredCounts: (injured: number, killed: number) => `Own forces injured: ${injured}, killed: ${killed}`,
    insuranceIntro: (brigade: string, date: string, time: string, keyword: string, place: string, number: string) =>
      `This confirms that the ${brigade} was alarmed on ${date} at ${time} to an operation (${keyword}) and was in action. Location: ${place}. Incident number: ${number}.`,
    insuranceEnd: (time: string) => `The operation ended on the same day at ${time}.`,
    insuranceEndOther: (date: string) => `The operation ended on ${date}.`,
    insuranceVehicles: 'Vehicles used',
    insuranceFor: 'This confirmation is issued for',
    insuranceNoDetails: 'The confirmation contains no details about persons and no description of the course of the operation.',
    placeDate: 'Place, date',
    signer: 'Commander',
    brigadeFallback: 'Fire brigade',
    issued: (date: string) => `Issued on ${date}`,
    sectionReport: (number: string) => `Report ${number}`,
    fullTitle: (dispatch: string) => `Incident ${dispatch}: full export`,
    fullNote: (n: number) => `Contains ${n} report(s) with all details (personnel, times, parties). Handle confidentially.`,
  },
};

const BERLIN = 'Europe/Berlin';
const localeOf = (language: Language) => (language === 'de' ? 'de-DE' : 'en-GB');
const date = (iso: string, language: Language) => new Date(iso).toLocaleDateString(localeOf(language), { dateStyle: 'medium', timeZone: BERLIN });
const time = (iso: string, language: Language) => new Date(iso).toLocaleTimeString(localeOf(language), { hour: '2-digit', minute: '2-digit', timeZone: BERLIN });
const dayOf = (iso: string) => new Date(iso).toLocaleDateString('en-CA', { timeZone: BERLIN });

const facts = (rows: [string, string][], none: string) => ({
  table: { widths: [130, '*'], body: rows.map(([label, value]) => [{ text: label, color: '#6B6B6B' }, { text: value || none }]) },
  layout: 'noBorders',
  margin: [0, 0, 0, 4],
});

/** Location without house number, object, addition and coordinates: street, district or city. */
export const coarseLocation = (l: Location): string => [l.street, l.district || l.city].filter(Boolean).join(', ');

const fullLocation = (l: Location): string =>
  [[l.street, l.houseNumber].filter(Boolean).join(' '), [l.postalCode, l.city].filter(Boolean).join(' '), l.district].filter(Boolean).join(', ') + (l.object ? ` · ${l.object}` : '');

const escapeRegExp = (text: string) => text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

/**
 * Free text without names (every word of the given names), e-mail addresses, phone numbers, street addresses with a house
 * number and vehicle plates. A help for the issuer, not a guarantee: the PDF says so.
 */
export function cleanText(text: string, names: string[], mark: string): string {
  let out = text;
  const words = [...new Set(names.flatMap((n) => n.split(/[\s,]+/)).map((w) => w.trim()).filter((w) => w.length >= 3))].toSorted((a, b) => b.length - a.length);
  for (const word of words) out = out.replace(new RegExp(`(?<![\\p{L}\\p{N}])${escapeRegExp(word)}(?![\\p{L}\\p{N}])`, 'giu'), mark);
  out = out.replace(/[\w.+-]+@[\w-]+(\.[\w-]+)+/g, mark);
  out = out.replace(/(?<![\p{L}\p{N}])(\+?\d[\d\s/().-]{6,}\d)(?![\p{L}\p{N}])/gu, mark);
  out = out.replace(/(?<![\p{L}\p{N}])[\p{L}][\p{L}.-]*(?:straße|strasse|str\.|weg|platz|gasse|allee|ring|damm|ufer|steig|pfad)\s+\d+\s?[a-zA-Z]?(?![\p{L}\p{N}])/giu, mark);
  out = out.replace(/(?<![\p{L}\p{N}])\p{Lu}{1,3}[ -]\p{Lu}{1,2}[ -]?\d{1,4}[EH]?(?![\p{L}\p{N}])/gu, mark);
  return out;
}

/** Names that must not appear in the free texts of a report. */
export const namesOf = (report: ExportReport): string[] => [
  report.author,
  report.incidentCommander,
  ...report.personnel.map((p) => p.name),
  ...report.parties.map((p) => p.name),
  ...report.parties.flatMap((p) => [p.street]),
];

function narrative(report: ExportReport, language: Language, clean: (text: string) => string): unknown[] {
  const t = TEXT[language];
  return [
    ...paragraph(t.situation, clean(report.situation)),
    ...paragraph(t.actions, clean(report.actions)),
    ...paragraph(t.cause, clean(report.cause)),
    ...paragraph(t.equipment, clean(report.equipment)),
  ];
}

/** Incident block: number, keyword, alarm message, location. */
function incidentFacts(incident: ExportIncident, language: Language, location: string, withTime: boolean): unknown {
  const t = TEXT[language];
  return facts(
    [
      [t.dispatchNumber, incident.dispatchNumber],
      [t.keyword, [incident.alarmKeyword, incident.keywordName].filter(Boolean).join(' – ')],
      [t.alarmMessage, incident.alarmMessage],
      [t.location, location],
      [EXPORT_TEXT[language].dateOnly, withTime ? new Date(incident.alarmedAt).toLocaleString(localeOf(language), { dateStyle: 'short', timeStyle: 'short', timeZone: BERLIN }) : date(incident.alarmedAt, language)],
    ],
    t.none,
  );
}

/**
 * The data protection friendly version: crew without names and personal times, parties by role only, coarse location;
 * the free texts only on request and cleaned.
 */
export function redactedContent(incident: ExportIncident, reports: ExportReport[], language: Language, withNarrative: boolean): unknown[] {
  const t = TEXT[language];
  const x = EXPORT_TEXT[language];
  const content: unknown[] = [
    { text: x.redactedTitle(incident.dispatchNumber), style: 'title' },
    { text: x.redactedNote, style: 'small', margin: [0, 0, 0, 8] },
    heading(t.incident),
    incidentFacts(incident, language, coarseLocation(incident.location), true),
  ];
  for (const report of reports) {
    const clean = (text: string) => cleanText(text, namesOf(report), x.redactedMark);
    content.push(
      heading(`${x.sectionReport(report.number)} · ${[report.owner, report.primary ? t.primary : t.secondary].filter(Boolean).join(' · ')}`),
      facts(
        [
          [t.alarmedAt, time(report.times.alarmedAt, language)],
          [t.endedAt, report.times.endedAt ? time(report.times.endedAt, language) : ''],
        ],
        t.none,
      ),
    );
    if (report.personnel.length) {
      content.push(
        heading(`${x.crew} (${report.personnel.length})`),
        table(
          [30, '*', 100, 30],
          x.crewColumns,
          report.personnel.map((p, i) => [String(i + 1), p.place, p.function || (p.guest ? t.guest : ''), p.breathingApparatus ? t.yes : '']),
        ),
      );
    }
    if (report.vehicles.length) content.push(heading(t.vehicles), { ul: report.vehicles.map((v) => v.designation).filter(Boolean) });
    if (report.parties.length) content.push(heading(x.partiesOnly), { ul: report.parties.map((p) => t.roles[p.role as keyof typeof t.roles] ?? p.role) });
    if (report.injuries.injured || report.injuries.killed) content.push({ text: x.injuredCounts(report.injuries.injured, report.injuries.killed), margin: [0, 4, 0, 0] });
    content.push(heading(t.narrative), ...(withNarrative ? [{ text: x.narrativeNote, style: 'small' }, ...narrative(report, language, clean)] : [{ text: x.narrativeOmitted }]));
    if (report.primary) content.push(heading(t.statistics), statisticsBlock(incident.statistics, t));
  }
  return content;
}

/** The short report: primary report and features of the incident, no personnel, no times (the date only), no persons. */
export function summaryContent(incident: ExportIncident, report: ExportReport, language: Language): unknown[] {
  const t = TEXT[language];
  const x = EXPORT_TEXT[language];
  return [
    { text: x.summaryTitle(incident.dispatchNumber), style: 'title' },
    { text: [report.owner, report.primary ? t.primary : t.secondary].filter(Boolean).join(' · '), style: 'small', margin: [0, 0, 0, 2] },
    { text: x.summaryNote, style: 'small', margin: [0, 0, 0, 8] },
    heading(t.incident),
    incidentFacts(incident, language, fullLocation(incident.location), false),
    ...(report.vehicles.length ? [heading(t.vehicles), { ul: report.vehicles.map((v) => v.designation).filter(Boolean) }] : []),
    heading(t.narrative),
    { text: x.narrativeNote, style: 'small' },
    ...narrative(report, language, (text) => cleanText(text, namesOf(report), x.redactedMark)),
    heading(t.statistics),
    statisticsBlock(incident.statistics, t),
    ...(report.agencies.length
      ? [heading(t.agencies), table(['*', 60, 60], [t.organization, t.forces, t.vehicles], report.agencies.map((a) => [a.organization, a.forces === null ? '' : String(a.forces), a.vehicles === null ? '' : String(a.vehicles)]), ['left', 'right', 'right'])]
      : []),
  ];
}

/** The letter for insurances: that the operation took place, where and when, with the vehicles, without persons and course. */
export function insuranceContent(incident: ExportIncident, reports: ExportReport[], brigadeName: string, recipient: string, language: Language, now: Date): unknown[] {
  const t = TEXT[language];
  const x = EXPORT_TEXT[language];
  const ends = reports.map((r) => r.times.endedAt ?? r.times.returnedAt).filter(Boolean).toSorted();
  const end = ends.at(-1);
  const vehicles = [...new Set(reports.flatMap((r) => r.vehicles.map((v) => v.designation)).filter(Boolean))];
  const owners = [...new Set(reports.map((r) => r.owner).filter(Boolean))];
  const keyword = [incident.alarmKeyword, incident.keywordName].filter(Boolean).join(' – ');
  return [
    { text: x.insuranceTitle, style: 'title' },
    { text: x.issued(date(now.toISOString(), language)), style: 'small', margin: [0, 0, 0, 12] },
    { text: x.insuranceIntro(brigadeName || x.brigadeFallback, date(incident.alarmedAt, language), time(incident.alarmedAt, language), keyword, fullLocation(incident.location) || t.none, incident.dispatchNumber), margin: [0, 0, 0, 8] },
    ...(end ? [{ text: dayOf(end) === dayOf(incident.alarmedAt) ? x.insuranceEnd(time(end, language)) : x.insuranceEndOther(`${date(end, language)} ${time(end, language)}`), margin: [0, 0, 0, 8] }] : []),
    ...(owners.length ? [{ text: `${t.department}: ${owners.join(', ')}`, margin: [0, 0, 0, 8] }] : []),
    ...(vehicles.length ? [{ text: x.insuranceVehicles, bold: true, margin: [0, 4, 0, 2] }, { ul: vehicles }] : []),
    ...(recipient ? [{ text: `${x.insuranceFor}: ${recipient}`, margin: [0, 12, 0, 0] }] : []),
    { text: x.insuranceNoDetails, style: 'small', margin: [0, 12, 0, 0] },
    { text: x.placeDate, style: 'small', margin: [0, 70, 0, 0] },
    { canvas: [{ type: 'line', x1: 0, y1: 0, x2: 200, y2: 0, lineColor: '#000000', lineWidth: 0.5 }], margin: [0, 28, 0, 0] },
    { text: x.signer, style: 'small', margin: [0, 4, 0, 0] },
  ];
}

/** Title of the page header (letterhead) of a variant. */
export const exportTitle = (variant: 'full' | 'redacted' | 'insurance' | 'summary', dispatchNumber: string, language: Language): string => {
  const x = EXPORT_TEXT[language];
  return variant === 'insurance' ? `${x.insuranceTitle} · ${dispatchNumber}` : variant === 'summary' ? x.summaryTitle(dispatchNumber) : variant === 'redacted' ? x.redactedTitle(dispatchNumber) : x.fullTitle(dispatchNumber);
};

export const fullCoverContent = (incident: ExportIncident, count: number, language: Language): unknown[] => {
  const t = TEXT[language];
  const x = EXPORT_TEXT[language];
  return [{ text: x.fullTitle(incident.dispatchNumber), style: 'title' }, { text: x.fullNote(count), style: 'small', margin: [0, 0, 0, 8] }, heading(t.incident), incidentFacts(incident, language, fullLocation(incident.location), true)];
};

/** All text of pdfmake content blocks (for tests and checks): every `text`, list entry and table cell. */
export function textOf(content: unknown): string[] {
  if (typeof content === 'string') return [content];
  if (Array.isArray(content)) return content.flatMap(textOf);
  if (content && typeof content === 'object') return Object.entries(content as Record<string, unknown>).flatMap(([key, value]) => (['text', 'ul', 'ol', 'stack', 'table', 'body', 'columns'].includes(key) ? textOf(value) : []));
  return [];
}
