import { ForbiddenException, Inject, Injectable, NotFoundException } from '@nestjs/common';
import { EntityManager } from '@mikro-orm/core';
import { AccessLog, Audit, type AuthenticatedUser, brigadeLogoDataUrl, renderLetterPdf, SettingsService } from '@forga/core-api';
import type { BrigadeSettings, Language } from '@forga/core-contracts';
import type { ReportExportQuery, Report } from '@forga/incidents-contracts';
import { ORGANIZATION, type Organization, PERSON_DIRECTORY, type PersonDirectory } from '@forga/masterdata-contracts';
import type { IncidentEntity, ReportEntity } from '../incidents.entities.js';
import { type ExportIncident, type ExportReport, exportTitle, fullCoverContent, insuranceContent, redactedContent, summaryContent } from './report-export-content.js';
import { ReportPdf, TEXT } from './report-pdf.js';
import { ReportsService } from './reports.service.js';

/** The report owning the incident data: the primary report, else the first department report, else any. */
const incidentOwner = (reports: ReportEntity[]): ReportEntity | undefined => reports.find((r) => r.primary) ?? reports.find((r) => r.departmentId) ?? reports[0];

/** Area of the read log for exports of incidents with personal data. */
export const EXPORT_ACCESS_AREA = 'incidents.export';

export interface ExportFile {
  fileName: string;
  contentType: string;
  body: Buffer | string;
}

/**
 * Exports an incident in one of the variants (`ReportExportVariant`): every export lands in the audit log, the full
 * export (personal data) also in the read log for the persons it names.
 */
@Injectable()
export class IncidentExport {
  constructor(
    private readonly reports: ReportsService,
    private readonly pdf: ReportPdf,
    private readonly settings: SettingsService,
    private readonly audit: Audit,
    private readonly accessLog: AccessLog,
    @Inject(ORGANIZATION) private readonly organization: Organization,
    @Inject(PERSON_DIRECTORY) private readonly directory: PersonDirectory,
  ) {}

  async export(em: EntityManager, incident: IncidentEntity, user: AuthenticatedUser, query: ReportExportQuery): Promise<ExportFile> {
    const readable = incident.reports.getItems().filter((r) => this.reports.canRead(user, r));
    if (!readable.length) throw new NotFoundException();
    const language: Language = query.lang ?? user.language;
    const base = `${language === 'de' ? 'Einsatz' : 'Incident'}_${incident.dispatchNumber}_${query.variant}`.replace(/[^\w.-]+/g, '_');
    const brigade = await this.settings.get<BrigadeSettings>('brigade');
    const letter = async (title: string, content: unknown[]) =>
      renderLetterPdf({ brigade, letterhead: await brigadeLogoDataUrl(em, 'letterhead'), logo: await brigadeLogoDataUrl(em), title, content, language, now: new Date() });

    let file: ExportFile;
    let personIds: string[] = [];
    if (query.variant === 'full') {
      // Everything the reports hold: only for readers who may see all parts of all of them (injuries are health data).
      if (readable.some((r) => !this.reports.canSeeInjuries(user, r))) throw new ForbiddenException({ code: 'incidents.exportFullRestricted' });
      const contexts = await Promise.all(readable.map((r) => this.reports.contextFor(r)));
      const dtos = await Promise.all(readable.map((r, i) => this.reports.toDto(em, r, contexts[i])));
      personIds = [...new Set(dtos.flatMap((d) => d.personnel.flatMap((p) => (p.personId ? [p.personId] : []))))];
      const restricted = await this.directory.restrictedIds(personIds);
      if (query.format === 'json') {
        file = { fileName: `${base}.json`, contentType: 'application/json; charset=utf-8', body: JSON.stringify(this.fullJson(incident, dtos, restricted), null, 2) };
      } else {
        const owner = (await this.exportIncident(incident, contexts[0], language))!;
        const content: unknown[] = [...fullCoverContent(owner, readable.length, language)];
        for (const [index, report] of readable.entries()) {
          const blocks = await this.pdf.content(em, report, language, dtos[index], (id) => restricted.has(id));
          content.push(...(index === 0 ? blocks : [{ text: '', pageBreak: 'before' }, ...blocks]));
        }
        file = { fileName: `${base}.pdf`, contentType: 'application/pdf', body: await letter(exportTitle('full', incident.dispatchNumber, language), content) };
      }
      personIds = personIds.filter((id) => !restricted.has(id));
    } else {
      const contexts = await Promise.all(readable.map((r) => this.reports.contextFor(r)));
      const dtos = await Promise.all(readable.map((r, i) => this.reports.toDto(em, r, contexts[i])));
      const owner = (await this.exportIncident(incident, contexts[0], language))!;
      const data = await Promise.all(readable.map((r, i) => this.exportReport(r, dtos[i], contexts[i], language)));
      const main = incidentOwner(readable);
      const mainData = data[readable.indexOf(main!)]!;
      const title = exportTitle(query.variant, incident.dispatchNumber, language);
      const content =
        query.variant === 'redacted' ? redactedContent(owner, data, language, query.narrative)
        : query.variant === 'summary' ? summaryContent(owner, mainData, language)
        : insuranceContent(owner, data, brigade?.name ?? '', query.recipient, language, new Date());
      file = { fileName: `${base}.pdf`, contentType: 'application/pdf', body: await letter(title, content) };
    }

    await this.audit.log('incidents.exported', {
      incidentId: incident.id,
      dispatchNumber: incident.dispatchNumber,
      variant: query.variant,
      format: query.format,
      reportIds: readable.map((r) => r.id),
      ...(query.note ? { note: query.note } : {}),
      ...(query.variant === 'insurance' && query.recipient ? { recipient: query.recipient } : {}),
      ...(personIds.length ? { personIds } : {}),
    });
    if (query.variant === 'full' && personIds.length) await this.accessLog.record(user, personIds, EXPORT_ACCESS_AREA);
    return file;
  }

  /** The machine readable full export: incident and the reports as the reader sees them, restricted persons without entries. */
  private fullJson(incident: IncidentEntity, reports: Report[], restricted: Set<string>) {
    return {
      exportedAt: new Date().toISOString(),
      incident: {
        dispatchNumber: incident.dispatchNumber,
        alarmKeyword: incident.alarmKeyword,
        alarmMessage: incident.alarmMessage,
        alarmedAt: incident.alarmedAt.toISOString(),
        location: incident.location,
        statistics: incident.statistics ?? null,
      },
      reports: reports.map((report) => ({
        ...report,
        personnel: report.personnel.filter((p) => !p.personId || !restricted.has(p.personId)),
        restrictedPersonnel: report.personnel.filter((p) => p.personId && restricted.has(p.personId)).length,
      })),
    };
  }

  private async exportIncident(incident: IncidentEntity, context: Awaited<ReturnType<ReportsService['contextFor']>>, language: Language): Promise<ExportIncident> {
    const keyword = context.keywords.get(incident.alarmKeyword);
    return {
      dispatchNumber: incident.dispatchNumber,
      alarmKeyword: incident.alarmKeyword,
      keywordName: keyword ? keyword.name[language] : '',
      alarmMessage: incident.alarmMessage,
      alarmedAt: incident.alarmedAt.toISOString(),
      location: incident.location,
      statistics: incident.statistics ?? null,
    };
  }

  private async exportReport(report: ReportEntity, dto: Report, context: Awaited<ReturnType<ReportsService['contextFor']>>, language: Language): Promise<ExportReport> {
    const [stations, functions] = await Promise.all([this.organization.stations(), this.organization.catalog('function')]);
    const person = (id: string | null) => {
      const p = id ? context.persons.get(id) : undefined;
      return p ? `${p.lastName}, ${p.firstName}` : '';
    };
    const vehicle = (id: string | null) => (id ? (context.vehicles.get(id)?.designation ?? '') : '');
    const unit = this.reports.unitOf(report);
    const owner = report.departmentId ? (context.departments.get(report.departmentId)?.name ?? '') : (unit?.label[language] ?? report.unit ?? '');
    return {
      number: report.number,
      primary: report.primary,
      owner,
      status: dto.status,
      times: dto.times,
      incidentCommander: report.incidentCommander,
      author: person(report.authorPersonId ?? null),
      personnel: dto.personnel.map((p) => ({
        name: p.personId ? person(p.personId) : p.guestName,
        guest: !p.personId,
        place: p.standbyStationId ? `${TEXT[language].standby} ${stations.find((s) => s.id === p.standbyStationId)?.name ?? ''}`.trim() : vehicle(p.vehicleId),
        function: functions.find((f) => f.key === p.function)?.name[language] ?? '',
        breathingApparatus: p.breathingApparatus,
        injured: p.injured,
        killed: p.killed,
      })),
      vehicles: dto.vehicles.map((v) => ({ designation: vehicle(v.vehicleId), departedAt: v.departedAt, returnedAt: v.returnedAt })),
      situation: report.situation,
      actions: report.actions,
      cause: report.cause,
      equipment: report.equipment,
      parties: dto.involvedParties.map((p) => ({ role: p.role, name: p.name, street: p.street, postalCode: p.postalCode, city: p.city })),
      agencies: dto.otherAgencies.map((a) => ({ organization: a.organization, forces: a.forces, vehicles: a.vehicles })),
      injuries: { injured: dto.injuries.injured, killed: dto.injuries.killed },
    };
  }
}
