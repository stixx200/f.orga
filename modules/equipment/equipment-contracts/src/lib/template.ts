import type { CategoryInput, EquipmentTypeInput, InspectionType } from './equipment.js';

/** Inspection types of the template by key: one catalog entry per key, shared by the equipment types that use it. */
const catalog = new Map<string, InspectionType>();

const c = (key: string, de: string, en: string, extra: Partial<CategoryInput> = {}): CategoryInput => ({ key, name: { de, en }, ...extra });
const i = (key: string, de: string, en: string, intervalMonths: number | null, inspector: InspectionType['inspector'] = 'competent-person', trigger: InspectionType['trigger'] = 'periodic', checklist: string[] = [], form: InspectionType['form'] = { kind: 'none' }): InspectionType => {
  const type: InspectionType = { key, name: { de, en }, intervalMonths, trigger, inspector, checklist, form };
  // One entry per key: a second definition with other content would be dropped silently, so it is an error.
  const known = catalog.get(key);
  if (known && JSON.stringify(known) !== JSON.stringify(type)) throw new Error(`Inspection type "${key}" is defined twice with different content`);
  catalog.set(key, type);
  return type;
};
const t = (key: string, de: string, en: string, categoryKey: string, inspections: InspectionType[], properties: string[] = []): EquipmentTypeInput => ({
  key, name: { de, en }, categoryKey, inspectionKeys: inspections.map((x) => x.key), properties,
});

/**
 * Pressure test of a hose after washing. The test pressure goes into the measurements: a fillable form would block the bulk
 * booking of washed hoses (bulk booking records no form values), and bulk booking after the hose workshop is the usual case.
 */
const hoseWashing = i('hose-washing', 'Druckprüfung nach Wäsche', 'Pressure test after washing', null, 'competent-person', 'after-washing', ['Schlauchkörper ohne Beschädigung', 'Kupplungen und Dichtungen', 'Druckprobe ohne Leckage']);
/** Overhaul of breathing apparatus and demand valves: the interval is a starting value, the manufacturer's data prevails. */
const overhaul = i('scba-overhaul', 'Grundüberholung', 'Overhaul', 72, 'expert');
const electrical = i('electrical', 'Elektrische Prüfung', 'Electrical test', 12, 'electrician');

const VISUAL = ['Sichtprüfung äußerer Zustand', 'Funktion', 'Kennzeichnung lesbar'];

/**
 * Vehicles (fire engines, command and crew vehicles, trailers). Legal basis of the inspection types, to be verified by
 * the domain reviewer (see also `dokumentation/technik/architektur.md`, module Geräte):
 *
 * - Hauptuntersuchung (HU, Prüfplakette) nach § 29 StVZO i. V. m. Anlage VIII Nr. 2.1: motor vehicles up to 3.5 t
 *   gross vehicle weight every 24 months, over 3.5 t every 12 months. It is carried out by an inspection organisation
 *   (TÜV, DEKRA, ...), so the inspector is "expert". The first HU of a new vehicle is not modelled: due dates start
 *   with the first recorded HU (a date the brigade enters when taking the vehicle over).
 * - Prüfung durch Sachkundige nach DGUV Vorschrift 70 "Fahrzeuge" § 57 (UVV-Prüfung): vehicles are inspected for safe
 *   condition by a competent person at least once a year (also the fire-fighting equipment built into the vehicle,
 *   e.g. pump, winch, light mast, load securing). Aerial ladders and other lifting rescue devices need their own
 *   inspection (DIN EN 14043 / 14044, Grundsatz) and are not part of this template: add an own inspection type for them.
 * - Regular check by the machinist/driver: no legal interval for the check itself (DGUV Vorschrift 70 and the FwDV 2
 *   oblige the driver to make sure the vehicle is in a safe condition before driving; paragraph numbers to be verified;
 *   many brigades check monthly or weekly). The template suggests monthly; change it per vehicle with an interval override.
 *
 * Weight classes: the master data does not know the gross vehicle weight, so `vehicleTemplateType` derives the class
 * from the vehicle type (typical values; a single vehicle can be moved to another type, or the HU interval overridden).
 * - `fire-vehicle-light`: up to 3.5 t (KdoW, MTW, trailers): HU every 24 months.
 * - `fire-vehicle-medium`: over 3.5 t up to 7.5 t (TSF, TSF-W, MLF, ELW 1): HU every 12 months.
 * - `fire-vehicle`: over 7.5 t (LF, TLF, DLA(K), RW, GW, WLF ...): HU every 12 months.
 * Medium and heavy vehicles share their inspections today; the classes stay separate so they can diverge (e.g. further
 * inspections for lifting devices) without changing items.
 */
export const VEHICLE_CATEGORY: CategoryInput = c('vehicles', 'Fahrzeuge', 'Vehicles');

const HU_CHECKLIST = ['Prüfbericht und Prüfplakette liegen vor', 'Festgestellte Mängel behoben und nachgeprüft', 'Nächster Termin eingetragen'];
const UVV_CHECKLIST = [
  'Bremsanlage und Lenkung',
  'Reifen (Profil, Luftdruck, Alter)',
  'Beleuchtung, Blaulicht und Folgetonhorn',
  'Fahrgestell, Rahmen und Aufbau (Korrosion, Risse)',
  'Geräteräume, Beladung und Ladungssicherung',
  'Feuerlöschkreiselpumpe, Seilwinde, Lichtmast und Stromerzeuger (soweit vorhanden)',
  'Sicherheitsgurte, Sitze und Haltegriffe',
  'Verbandkasten, Warndreieck, Warnleuchte und Feuerlöscher',
];
const CHECK_CHECKLIST = [
  'Reifenzustand und Luftdruck',
  'Betriebsstoffe und Flüssigkeitsstände (Öl, Kühlwasser, AdBlue, Kraftstoff)',
  'Beleuchtung und Sondersignalanlage',
  'Batterie und Ladeerhaltung',
  'Funkgerät und Pumpenfunktion',
  'Beladung vollständig und gesichert',
];
const hu12 = i('vehicle-hu-12', 'Hauptuntersuchung (§ 29 StVZO), 12 Monate', 'Statutory vehicle inspection (§ 29 StVZO), 12 months', 12, 'expert', 'periodic', HU_CHECKLIST);
const hu24 = i('vehicle-hu-24', 'Hauptuntersuchung (§ 29 StVZO), 24 Monate', 'Statutory vehicle inspection (§ 29 StVZO), 24 months', 24, 'expert', 'periodic', HU_CHECKLIST);
const uvv = i('vehicle-uvv', 'Prüfung durch Sachkundige (DGUV Vorschrift 70)', 'Inspection by a competent person (DGUV regulation 70)', 12, 'expert', 'periodic', UVV_CHECKLIST);
const vehicleCheck = i('vehicle-check', 'Sicht- und Funktionsprüfung Fahrzeug', 'Vehicle visual and function check', 1, 'user', 'periodic', CHECK_CHECKLIST);

/** Types of the vehicles (see above); `fire-vehicle` is the fallback type of every vehicle. */
export const VEHICLE_EQUIPMENT_TYPES: EquipmentTypeInput[] = [
  t('fire-vehicle-light', 'Feuerwehrfahrzeug bis 3,5 t', 'Fire service vehicle up to 3.5 t', 'vehicles', [hu24, uvv, vehicleCheck]),
  t('fire-vehicle-medium', 'Feuerwehrfahrzeug über 3,5 t bis 7,5 t', 'Fire service vehicle over 3.5 t up to 7.5 t', 'vehicles', [hu12, uvv, vehicleCheck]),
  t('fire-vehicle', 'Feuerwehrfahrzeug über 7,5 t', 'Fire service vehicle over 7.5 t', 'vehicles', [hu12, uvv, vehicleCheck]),
];
/** Inspection types of the vehicle types. */
export const VEHICLE_INSPECTIONS: InspectionType[] = [hu12, hu24, uvv, vehicleCheck];

/** Category tree of a volunteer brigade. */
export const DGUV_CATEGORIES: CategoryInput[] = [
  c('breathing', 'Atemschutz', 'Breathing apparatus', { breathingApparatus: true, lockWhenOverdue: true }),
  // Hoses as single items by default, so each hose has its own inspection record (template option `hoseTracking`).
  c('hoses', 'Schläuche und Armaturen', 'Hoses and fittings'),
  c('ladders', 'Leitern', 'Ladders'),
  c('rescue', 'Rettungsgeräte', 'Rescue equipment'),
  c('electrical', 'Elektro', 'Electrical'),
  c('extinguishers', 'Feuerlöscher', 'Fire extinguishers'),
  c('pumps', 'Pumpen', 'Pumps'),
  c('radio', 'Funk und Messgeräte', 'Radio and measuring devices'),
  c('consumables', 'Verbrauchsmaterial', 'Consumables', { tracking: 'stock' }),
  VEHICLE_CATEGORY,
];

/**
 * Equipment types with inspections. Intervals and check points follow the usual manufacturer instructions and the
 * practice of the brigades, oriented at DGUV Grundsatz 305-002; they are starting values: compare them with the current
 * edition of the rules and the data of the manufacturer before relying on them.
 */
export const DGUV_TYPES: EquipmentTypeInput[] = [
  t('full-face-mask', 'Vollmaske', 'Full face mask', 'breathing', [i('mask-check', 'Prüfung Vollmaske', 'Mask inspection', 6, 'competent-person', 'periodic', ['Dichtheit', 'Ausatemventil', 'Sichtscheibe']), i('mask-after-use', 'Reinigung und Prüfung nach Gebrauch', 'Cleaning and check after use', null, 'competent-person', 'after-use')]),
  t('scba', 'Pressluftatmer', 'Self-contained breathing apparatus', 'breathing', [i('scba-check', 'Sicht- und Funktionsprüfung', 'Visual and function check', 6, 'competent-person', 'periodic', ['Hochdruckdichtheit', 'Warnsignal', 'Lungenautomat']), overhaul, i('scba-after-use', 'Prüfung nach Gebrauch', 'Check after use', null, 'competent-person', 'after-use')]),
  t('demand-valve', 'Lungenautomat', 'Demand valve', 'breathing', [i('demand-valve-check', 'Prüfung Lungenautomat', 'Demand valve inspection', 6, 'competent-person', 'periodic', ['Dichtheit', 'Funktion Überdruck', 'Warnsignal', 'Mitteldruckanschluss']), overhaul]),
  t('air-cylinder', 'Atemluftflasche', 'Breathing air cylinder', 'breathing', [i('cylinder-check', 'Sichtprüfung', 'Visual check', 1), i('cylinder-pressure', 'Festigkeitsprüfung', 'Pressure test', 60, 'expert')], ['Füllmenge', 'Druck']),
  t('chemical-suit', 'Chemikalienschutzanzug Typ 1', 'Chemical protection suit type 1', 'breathing', [i('csa-check', 'Prüfung', 'Inspection', 12), i('csa-leak', 'Dichtheitsprüfung', 'Leak test', 12)]),
  t('pressure-hose-b', 'Druckschlauch B', 'Pressure hose B', 'hoses', [hoseWashing], ['Länge']),
  t('pressure-hose-c', 'Druckschlauch C', 'Pressure hose C', 'hoses', [hoseWashing], ['Länge']),
  t('suction-hose', 'Saugschlauch', 'Suction hose', 'hoses', [i('suction-hose-annual', 'Jährliche Prüfung Saugschlauch', 'Annual inspection of suction hose', 12, 'competent-person', 'periodic', ['Verformung und Beschädigung des Schlauchkörpers', 'Spiralverstärkung und Wandung', 'Kupplungen und Dichtungen', 'Vakuum- und Dichtheitsprobe', 'Kennzeichnung lesbar'])]),
  t('portable-ladder', 'Tragbare Leiter', 'Portable ladder', 'ladders', [i('ladder-visual', 'Sichtprüfung', 'Visual check', 12, 'competent-person', 'periodic', VISUAL), i('ladder-load', 'Belastungsprüfung', 'Load test', 24)]),
  t('hydraulic-rescue', 'Hydraulisches Rettungsgerät', 'Hydraulic rescue tool', 'rescue', [i('rescue-annual', 'Jährliche Prüfung Rettungsgerät', 'Annual inspection of rescue tool', 12, 'competent-person', 'periodic', ['Hydraulikschläuche und Kupplungen (Beschädigung, Alter)', 'Dichtheit, keine Leckage', 'Druckbegrenzung und Funktion', 'Schneid- und Spreizelemente (Verschleiß, Risse)', 'Funktion unter Last', 'Kennzeichnung lesbar']), i('rescue-load', 'Belastungsprüfung', 'Load test', 36)]),
  t('lifting-bag', 'Hebekissen', 'Lifting bag', 'rescue', [i('lifting-bag-annual', 'Jährliche Prüfung Hebekissen', 'Annual inspection of lifting bag', 12, 'competent-person', 'periodic', ['Hülle ohne Risse und Schnitte', 'Anschlüsse und Schläuche', 'Steuergerät und Druckminderer', 'Funktionsprüfung mit Druck', 'Kennzeichnung lesbar']), i('bag-pressure', 'Druckprüfung', 'Pressure test', 60)]),
  t('fall-protection', 'Absturzsicherung', 'Fall protection', 'rescue', [i('fall-check', 'Prüfung durch Sachkundigen', 'Inspection by expert', 12, 'fall-protection-expert')]),
  t('generator', 'Stromerzeuger', 'Generator', 'electrical', [electrical]),
  t('cable-reel', 'Leitungsroller', 'Cable reel', 'electrical', [electrical]),
  t('floodlight', 'Strahler', 'Floodlight', 'electrical', [electrical]),
  t('chainsaw', 'Motorsäge', 'Chainsaw', 'rescue', [i('chainsaw-annual', 'Jährliche Prüfung Motorsäge', 'Annual inspection of chainsaw', 12, 'competent-person', 'periodic', ['Kettenbremse', 'Kettenfangbolzen', 'Handschutz', 'Gashebelsperre', 'Schwingungsdämpfer', 'Kette und Schwert (Verschleiß, Schärfe)', 'Schalldämpfer und Funkenfänger', 'Stopp-Schalter'])]),
  t('extinguisher', 'Feuerlöscher', 'Fire extinguisher', 'extinguishers', [i('extinguisher-check', 'Prüfung', 'Inspection', 24)]),
  t('portable-pump', 'Tragkraftspritze', 'Portable pump', 'pumps', [i('pump-annual', 'Jährliche Prüfung Pumpe', 'Annual inspection of pump', 12, 'competent-person', 'periodic', ['Vakuum- und Saugprobe', 'Druckprobe', 'Förderleistung nach Herstellerangabe', 'Entlüftungseinrichtung', 'Ölstand und Kraftstoffsystem', 'Zündung und Elektrik'])]),
  t('submersible-pump', 'Tauchpumpe', 'Submersible pump', 'pumps', [i('submersible-pump-annual', 'Jährliche Prüfung Tauchpumpe', 'Annual inspection of submersible pump', 12, 'competent-person', 'periodic', ['Gehäuse und Anschlüsse', 'Saugsieb und Laufrad', 'Zuleitung und Stecker (Sichtprüfung)', 'Funktionsprobe', 'Kennzeichnung lesbar']), electrical]),
  t('rope-bag', 'Leinenbeutel', 'Rope bag', 'rescue', [i('rope-bag-annual', 'Jährliche Prüfung Leinenbeutel', 'Annual inspection of rope bag', 12, 'competent-person', 'periodic', ['Leine ohne Beschädigung, Scheuerstellen und Verschmutzung', 'Befestigungsmittel und Karabiner', 'Beutel und Verschluss', 'Kennzeichnung und Alter der Leine'])]),
  t('handheld-radio', 'Handfunkgerät', 'Handheld radio', 'radio', [i('radio-check', 'Funktionsprüfung', 'Function check', 6, 'user')]),
  t('gas-detector', 'Gasmessgerät', 'Gas detector', 'radio', [i('calibration', 'Kalibrierung nach Hersteller', 'Calibration per manufacturer', 12, 'expert')]),
  t('fuel-can', 'Kraftstoffkanister PE', 'Fuel can PE', 'consumables', [i('can-check', 'Sichtprüfung', 'Visual check', 6)]),
  t('oil-binder', 'Ölbindemittel (Sack)', 'Oil binder (bag)', 'consumables', []),
  ...VEHICLE_EQUIPMENT_TYPES,
];

/** Inspection types of the template (catalog entries), one per key. Created with the template, referenced by the types. */
export const DGUV_INSPECTIONS: InspectionType[] = [...catalog.values()];

/**
 * Vehicle types of the master data catalog (template BW) by weight class, for taking over the vehicles: up to 3.5 t
 * and over 3.5 t up to 7.5 t; all other vehicle types count as over 7.5 t. Typical classes, to be checked per vehicle.
 * Trailers count as light: a trailer over 0.75 t is inspected every 24 months (§ 29 StVZO, Anlage VIII); heavier
 * trailers and boats (no HU) need an own inspection list on the item.
 */
export const LIGHT_VEHICLE_TYPES = ['kdow', 'mtw', 'trailer'];
export const MEDIUM_VEHICLE_TYPES = ['tsf', 'tsf-w', 'mlf', 'elw-1'];

/** Template type of a vehicle type of the master data: `fire-vehicle-light`, `fire-vehicle-medium` or `fire-vehicle`. */
export function vehicleTemplateType(vehicleType: string): string {
  if (LIGHT_VEHICLE_TYPES.includes(vehicleType)) return 'fire-vehicle-light';
  if (MEDIUM_VEHICLE_TYPES.includes(vehicleType)) return 'fire-vehicle-medium';
  return 'fire-vehicle';
}
