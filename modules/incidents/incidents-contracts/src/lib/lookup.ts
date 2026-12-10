import type { LocalizedText } from '@forga/core-contracts';
import type { PartyRole } from './report.js';
import type { CompensationRate, Rounding } from './settings.js';
import type { FalseAlarmType, MainType } from './statistics.js';

/**
 * Incidents for other modules (e.g. cost recovery).
 * Inject optionally: `@Optional() @Inject(INCIDENTS_LOOKUP) incidents?: IncidentsLookup`.
 */
export const INCIDENTS_LOOKUP = 'incidents.Lookup';

export interface ChargeableIncident {
  /** Incident released for billing, the starting point of cost recovery (the assessment as chargeable is made there). */
  incidentId: string;
  dispatchNumber: string;
  alarmKeyword: string;
  alarmedAt: string;
  location: string;
  /** Object or operator, e.g. the company with the fire alarm system. */
  object: string;
  mainType: MainType | null;
  falseAlarmType: FalseAlarmType | null;
  /** The incident is released for billing (ready for cost recovery); the release of the reports alone does not count. */
  released: boolean;
  /** `none` while a report is not released for compensation, `compensation` when all are, `billing` once the incident is released (= `released`). */
  releaseLevel: 'none' | 'compensation' | 'billing';
  /** Departments with a report (reports of brigade-wide units are not listed here, but count for the release). */
  departmentIds: string[];
}

export interface IncidentForCostRecovery extends ChargeableIncident {
  alarmMessage: string;
  /** Notes on the costs of the whole incident. */
  notes: string;
  compensationKind: 'incident' | 'standby' | 'fire-watch';
  reports: {
    reportId: string;
    /** `null` for the report of a brigade-wide unit (`unit`, e.g. the duty officer). */
    departmentId: string | null;
    unit: string | null;
    /** Short name of the unit, e.g. "EvD"; `null` for department reports. */
    unitLabel: LocalizedText | null;
    status: string;
    alarmedAt: string;
    /** Departure of the first vehicle; `null` if not recorded. */
    departedAt: string | null;
    number: string;
    situation: string;
    actions: string;
    cause: string;
    incidentCommander: string;
    returnedAt: string;
    personnel: { personId: string | null; name: string; vehicleId: string | null; from: string; to: string; standby: boolean }[];
    vehicles: { vehicleId: string; alarmedAt: string | null; departedAt: string | null; returnedAt: string | null }[];
    parties: { role: PartyRole; name: string; street: string; postalCode: string; city: string }[];
  }[];
}

/** A report with its incident, e.g. for the equipment file. */
export interface ReportReference {
  reportId: string;
  reportNumber: string;
  /** `null` for the report of a brigade-wide unit (`unit`, e.g. the duty officer). */
  departmentId: string | null;
  unit: string | null;
  status: string;
  /** Edited by a releaser: only releasers may change it (also while it is a draft). */
  locked: boolean;
  incidentId: string;
  dispatchNumber: string;
  alarmKeyword: string;
  alarmedAt: string;
  location: string;
}

/** How the compensation of an incident would be computed with other statute values (preview in the settings). */
export interface CompensationPreview {
  incidentId: string;
  dispatchNumber: string;
  alarmKeyword: string;
  alarmedAt: string;
  compensationKind: 'incident' | 'standby' | 'fire-watch';
  reports: {
    reportId: string;
    reportNumber: string;
    departmentId: string | null;
    unit: string | null;
    status: string;
    personnel: {
      personId: string | null;
      name: string;
      from: string;
      to: string;
      standby: boolean;
      duringWorkingHours: boolean;
      hours: number;
      rate: number | null;
      allowances: number;
      amount: number;
      overridden: boolean;
    }[];
  }[];
}

/** An incident the person took part in, for a personal access link: no report narrative and no pay. */
export interface PersonalIncident {
  alarmedAt: string;
  alarmKeyword: string;
  dispatchNumber: string;
  location: string;
  /** Hours on scene, summed when the person is on more than one report of the incident. */
  hours: number;
}

export interface IncidentsLookup {
  /** Incidents released for billing in the period (alarm date, Europe/Berlin); cost recovery assesses them itself. */
  chargeable(from: string, to: string): Promise<ChargeableIncident[]>;
  /** Newest incidents the person is recorded on, at most 15. */
  recentForPerson(personId: string): Promise<PersonalIncident[]>;
  forCostRecovery(incidentId: string): Promise<IncidentForCostRecovery | null>;
  /** The given reports with their incident, newest first; unknown IDs are omitted. */
  reports(reportIds: readonly string[]): Promise<ReportReference[]>;
  /** Reports of the period (alarm date, Europe/Berlin) that are not released yet, oldest first. */
  unreleased(from: string, to: string): Promise<ReportReference[]>;
  /** All reports of the period (alarm date, Europe/Berlin), newest first. */
  inPeriod(from: string, to: string): Promise<ReportReference[]>;
  /** The incident computed with the given rates, rounding and minimum duration instead of the current ones. */
  compensationPreview(incidentId: string, statute: { rates: CompensationRate[]; rounding: Rounding; minimumHours: number | null }): Promise<CompensationPreview | null>;
}
