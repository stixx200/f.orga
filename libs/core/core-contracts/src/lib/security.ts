import { z } from 'zod';
import { Language, LocalizedText } from './i18n.js';
import type { Permission, RoleTemplate } from './module.js';

/** Permissions of the core itself. Modules declare their own in their manifest. */
export const CORE_PERMISSIONS = [
  { id: 'core.users.manage', name: { de: 'Benutzer verwalten', en: 'Manage users' }, scope: 'brigade', stepUp: true },
  { id: 'core.users.impersonate', name: { de: 'Als anderer Benutzer anmelden', en: 'Log in as another user' }, scope: 'brigade', stepUp: true },
  { id: 'core.roles.manage', name: { de: 'Rollen verwalten', en: 'Manage roles' }, scope: 'brigade', stepUp: true },
  { id: 'core.modules.manage', name: { de: 'Module verwalten', en: 'Manage modules' }, scope: 'brigade', stepUp: true },
  { id: 'core.settings.manage', name: { de: 'Einstellungen verwalten', en: 'Manage settings' }, scope: 'brigade', stepUp: true },
  { id: 'core.tokens.manage', name: { de: 'API-Tokens verwalten', en: 'Manage API tokens' }, scope: 'brigade', stepUp: true },
  { id: 'core.tokens.personal', name: { de: 'Persönliche Zugriffstoken anlegen', en: 'Create personal access tokens' }, scope: 'department' },
  { id: 'core.audit.read', name: { de: 'Audit-Log lesen', en: 'Read audit log' }, scope: 'brigade', stepUp: true },
  { id: 'core.retention.manage', name: { de: 'Aussonderung bearbeiten (Archiv anbieten, Fristablauf ausführen)', en: 'Process retention (offer to the archive, execute expiry)' }, scope: 'brigade', stepUp: true },
  { id: 'core.data.export', name: { de: 'Vollexport und Auskunft (DSGVO)', en: 'Full export and data access requests' }, scope: 'brigade', stepUp: true },
] as const satisfies readonly Permission[];

/**
 * Permission of the module `privacy` that opens pages of persons whose processing is restricted (Art. 18, see
 * `assertNotRestricted`). Only takes effect while the module is active; otherwise no person is restricted.
 */
export const RESTRICTED_PERSONS_PERMISSION = 'privacy.manage';

/**
 * Standard roles of a fire brigade. Modules add their permissions to these keys;
 * a role is assigned brigade-wide or per department.
 */
export const CORE_ROLE_TEMPLATES: RoleTemplate[] = [
  {
    key: 'administrator',
    name: { de: 'Administrator', en: 'Administrator' },
    description: { de: 'Alle Rechte', en: 'All permissions' },
    permissions: ['*'],
  },
  {
    key: 'commander',
    name: { de: 'Kommandant', en: 'Commander' },
    description: { de: 'Fachlich alles, Berichte freigeben', en: 'All business functions, release reports' },
    permissions: ['core.audit.read', 'core.tokens.personal'],
  },
  {
    key: 'department-commander',
    name: { de: 'Abteilungskommandant', en: 'Department commander' },
    description: { de: 'Personen und Berichte der Abteilung', en: 'Persons and reports of the department' },
    permissions: ['core.tokens.personal'],
  },
  {
    key: 'group-leader',
    name: { de: 'Gruppenführer', en: 'Group leader' },
    description: { de: 'Einsatzberichte schreiben', en: 'Write incident reports' },
    permissions: ['core.tokens.personal'],
  },
  {
    key: 'course-coordinator',
    name: { de: 'Lehrgangsbeauftragter', en: 'Course coordinator' },
    description: {
      de: 'Lehrgangsvormerkungen und -anmeldungen planen, Teilnahmen eintragen',
      en: 'Plan course nominations and registrations, record attendances',
    },
    permissions: ['core.tokens.personal'],
  },
  {
    key: 'breathing-apparatus-officer',
    name: { de: 'Atemschutzgerätewart', en: 'Breathing apparatus officer' },
    permissions: ['core.tokens.personal'],
  },
  { key: 'equipment-officer', name: { de: 'Gerätewart', en: 'Equipment officer' }, permissions: ['core.tokens.personal'] },
  {
    key: 'member',
    name: { de: 'Mitglied', en: 'Member' },
    description: { de: 'Eigene Daten, Nachweise, Entschuldigungen, Mängelmeldung', en: 'Own data, records, excuses, defect reports' },
    permissions: ['core.tokens.personal'],
  },
  {
    key: 'administration',
    name: { de: 'Verwaltung / Kasse', en: 'Administration / treasury' },
    description: { de: 'Entschädigungen, Listen, Statistik', en: 'Compensation, lists, statistics' },
    permissions: ['core.tokens.personal'],
  },
];

export const Password = z.string().min(10).max(200);

export const Login = z.object({
  username: z.string().trim().min(1),
  password: z.string().min(1),
  /**
   * „Angemeldet bleiben“: the session survives closing the browser and is not ended after inactivity, for at most
   * 14 days. Only for accounts without privileged permissions (setting `security.allowRemember`); ignored otherwise.
   */
  remember: z.boolean().default(false),
});
export type Login = z.input<typeof Login>;

/** First start: creates the brigade settings and the first administrator. */
export const Setup = z.object({
  /** From `FORGA_SETUP_TOKEN` or the server log; proves access to the server. */
  setupToken: z.string().trim().min(1),
  brigadeName: z.string().trim().min(1),
  username: z.string().trim().min(3),
  displayName: z.string().trim().min(1),
  /** E-mail address of the administrator, e.g. for resetting the password. */
  email: z.email().nullable().default(null),
  password: Password,
  language: Language.default('de'),
});
export type Setup = z.input<typeof Setup>;

export const ChangePassword = z.object({ current: z.string().min(1), new: Password });
export type ChangePassword = z.infer<typeof ChangePassword>;

/** Hidden tasks: a module (`training`) or a kind of task of a module (`training:excuse-open`). */
export const HiddenTasks = z.array(z.string().trim().min(1).max(200)).max(200);
export type HiddenTasks = z.infer<typeof HiddenTasks>;

export const UpdateProfile = z.object({
  language: Language,
  /** Weekly e-mail with the user's deadlines. */
  receiveDigest: z.boolean().default(true),
  /**
   * Own e-mail address; left out = unchanged, `null` = remove. A new address only takes effect once confirmed with the
   * link sent to it.
   */
  email: z.email().nullable().optional(),
  /** Needed to change or remove the e-mail address. */
  currentPassword: z.string().optional(),
  /** Tasks hidden in the bell and on the start page; left out = unchanged. */
  hiddenTasks: HiddenTasks.optional(),
});
export type UpdateProfile = z.input<typeof UpdateProfile>;

/** Confirms a new e-mail address with the token from the link sent to it. */
export const ConfirmEmail = z.object({ token: z.string().min(10) });
export type ConfirmEmail = z.infer<typeof ConfirmEmail>;

/** Where a granted permission applies: the whole brigade or the listed department IDs. */
export const Grant = z.union([z.literal('brigade'), z.array(z.string())]);
export type Grant = z.infer<typeof Grant>;

export const Session = z.object({
  user: z.object({
    id: z.string(),
    username: z.string(),
    displayName: z.string(),
    personId: z.string().nullable(),
    language: Language,
    email: z.string().nullable(),
    /** New address waiting for confirmation by the link sent to it. */
    pendingEmail: z.string().nullable(),
    receiveDigest: z.boolean(),
    hiddenTasks: HiddenTasks,
  }),
  permissions: z.record(z.string(), Grant),
  /** The request came with an API token, not with a session (a personal access token is no session either). */
  viaToken: z.boolean().optional(),
  /** Set while an administrator acts as this user (impersonation). */
  impersonator: z.object({ id: z.string(), displayName: z.string(), endsAt: z.string() }).nullable(),
  /** Held permissions that only take effect while the session is confirmed with the second factor (step-up). */
  stepUpPermissions: z.array(z.string()),
  /** End of the step-up confirmation of this session; `null` = not confirmed. Fixed, not extended by activity. */
  elevatedUntil: z.string().nullable(),
  /**
   * Second factor of the user (during an impersonation: of the administrator, whose factor confirms). `available`:
   * the server can store a factor (`FORGA_SECRET_KEY` is set); `passwordRequired`: setting it up asks for the password
   * (not for accounts without password that sign in with OIDC); `viaProvider`: the session can also be confirmed by a new
   * sign-in at the OIDC provider with its second factor (setting `oidc.stepUpViaProvider`, linked account).
   */
  mfa: z.object({
    enrolled: z.boolean(),
    available: z.boolean(),
    passwordRequired: z.boolean(),
    recoveryCodesLeft: z.number().int(),
    viaProvider: z.boolean(),
    /** `false` when the brigade has switched the second factor off (`security.mfaEnabled`). */
    enabled: z.boolean(),
  }),
  /**
   * The session itself: „Angemeldet bleiben“ (`persistent`) and after how many minutes without input it ends
   * (`idleMinutes`, `null` for persistent sessions).
   */
  current: z.object({ persistent: z.boolean(), idleMinutes: z.number().int().nullable() }),
});
export type Session = z.infer<typeof Session>;

/** Confirms the session with the code of the authenticator app or a recovery code (step-up). */
export const StepUpInput = z.union([
  z.object({ code: z.string().trim().regex(/^\d{3}\s?\d{3}$/) }),
  z.object({ recoveryCode: z.string().trim().min(8).max(20) }),
]);
export type StepUpInput = z.infer<typeof StepUpInput>;

export const StepUpResult = z.object({ elevatedUntil: z.string() });
export type StepUpResult = z.infer<typeof StepUpResult>;

/** Starts setting up the second factor; the password is required for accounts that have one. */
export const MfaEnrolmentStart = z.object({ password: z.string().optional() });
export type MfaEnrolmentStart = z.infer<typeof MfaEnrolmentStart>;

/** Secret of a factor being set up: shown as QR code (`uri`) and as text for entering it by hand. */
export const MfaEnrolment = z.object({ secret: z.string(), uri: z.string() });
export type MfaEnrolment = z.infer<typeof MfaEnrolment>;

export const MfaEnrolmentConfirm = z.object({ code: z.string().trim().regex(/^\d{3}\s?\d{3}$/) });
export type MfaEnrolmentConfirm = z.infer<typeof MfaEnrolmentConfirm>;

/** Ten one-time recovery codes, shown only once (after setting up or renewing). */
export const RecoveryCodes = z.object({ recoveryCodes: z.array(z.string()), elevatedUntil: z.string().nullable() });
export type RecoveryCodes = z.infer<typeof RecoveryCodes>;

/** An administrator removes the second factor of another user (lost phone); the reason is kept in the audit log. */
export const MfaReset = z.object({ reason: z.string().trim().min(3).max(500) });
export type MfaReset = z.infer<typeof MfaReset>;

/** Minutes a step-up confirmation lasts (fixed). */
export const STEP_UP_MINUTES = 30;

/** Starting an impersonation needs a reason; it is kept in the audit log. */
export const Impersonate = z.object({ reason: z.string().trim().min(3) });
export type Impersonate = z.infer<typeof Impersonate>;

export const RoleAssignmentInput = z.object({
  roleId: z.uuid(),
  /** `null` = whole brigade. */
  departmentId: z.string().nullable().default(null),
});
export type RoleAssignmentInput = z.input<typeof RoleAssignmentInput>;

export const UserInput = z.object({
  username: z.string().trim().min(3),
  displayName: z.string().trim().min(1),
  email: z.email().nullable().default(null),
  personId: z.string().nullable().default(null),
  language: Language.default('de'),
  receiveDigest: z.boolean().default(true),
  active: z.boolean().default(true),
  roles: z.array(RoleAssignmentInput).default([]),
  /** Only when creating a user or resetting the password. */
  password: Password.optional(),
  /**
   * Sign-in with Active Directory (only the Rust server offers it): when creating, the account has no local password;
   * when saving, `true` or `false` switches the account between the directory and the local password.
   */
  directory: z.boolean().optional(),
});
export type UserInput = z.input<typeof UserInput>;

export const User = z.object({
  id: z.string(),
  username: z.string(),
  displayName: z.string(),
  email: z.string().nullable(),
  personId: z.string().nullable(),
  language: Language,
  receiveDigest: z.boolean(),
  active: z.boolean(),
  technical: z.boolean(),
  lastLogin: z.string().nullable(),
  /** When the account was locked (`active` false); the retention plan anonymises locked accounts without person. */
  lockedAt: z.string().nullable(),
  /** Linked to an account of the OIDC provider. */
  oidcLinked: z.boolean(),
  /** `false` for invited users who have not set their password yet. */
  passwordSet: z.boolean(),
  /** A second factor is set up. */
  mfaEnrolled: z.boolean(),
  /** The user holds permissions that need the second factor (step-up). */
  mfaNeeded: z.boolean(),
  roles: z.array(z.object({ roleId: z.string(), departmentId: z.string().nullable() })),
  version: z.number(),
  /** Only with an Active Directory in use (Rust server): the directory verifies the password of this account. */
  directory: z.boolean().optional(),
  /** Only with an Active Directory in use: the account may sign in with it (accounts with administrative rights stay local). */
  directoryAllowed: z.boolean().optional(),
  /** The account is on the list of the directory, but the directory is switched off or incomplete (Rust server). */
  directoryOff: z.boolean().optional(),
});
export type User = z.infer<typeof User>;

/**
 * Creates a user for a person of the master data: name and e-mail address come from the person,
 * the person sets the password with the link of the invitation e-mail.
 */
export const UserInvitation = z.object({
  personId: z.string().min(1),
  /** Default: the local part of the person's e-mail address. */
  username: z.string().trim().min(3).optional(),
  language: Language.default('de'),
  roles: z.array(RoleAssignmentInput).default([]),
});
export type UserInvitation = z.infer<typeof UserInvitation>;

/** Invites several persons with the same roles ("create users from persons"). */
export const BulkUserInvitation = z.object({
  personIds: z.array(z.string().min(1)).min(1).max(500),
  language: Language.default('de'),
  roles: z.array(RoleAssignmentInput).default([]),
});
export type BulkUserInvitation = z.infer<typeof BulkUserInvitation>;

export const BulkUserInvitationResult = z.object({
  /** IDs of the created users. */
  invited: z.array(z.string()),
  skipped: z.array(
    z.object({
      personId: z.string(),
      reason: z.enum(['unknownPerson', 'hasUser', 'noEmail', 'emailTaken', 'usernameTaken', 'forbidden', 'mailFailed']),
      /** For `mailFailed`: the `mail.*` error code. */
      code: z.string().optional(),
    }),
  ),
});
export type BulkUserInvitationResult = z.infer<typeof BulkUserInvitationResult>;

const bothLanguages = (value: unknown) => (typeof value === 'string' ? { de: value, en: value } : value);

/** Name of a role in both languages; a single text (older clients, scripts) is used for both. */
export const RoleName = z.preprocess(bothLanguages, z.object({ de: z.string().trim().min(1).max(100), en: z.string().trim().min(1).max(100) }));

/** Description of a role in both languages, may be empty; a single text is used for both. */
export const RoleDescription = z.preprocess(bothLanguages, z.object({ de: z.string().trim().max(500), en: z.string().trim().max(500) }));
export type RoleDescription = z.infer<typeof RoleDescription>;

export const RoleInput = z.object({
  name: RoleName,
  description: RoleDescription.default({ de: '', en: '' }),
  /**
   * Permission IDs or patterns (`*` = everything, `masterdata.*` = everything of a module)
   * that apply in the area of the assignment: the whole brigade or the assigned department.
   */
  permissions: z.array(z.string()).default([]),
  /** Permissions that apply in all departments, also when the role is assigned to one department only. */
  permissionsAllDepartments: z.array(z.string()).default([]),
});
export type RoleInput = z.input<typeof RoleInput>;

export const Role = z.object({
  id: z.string(),
  /** Key of the role template the role was created from, if any. */
  templateKey: z.string().nullable(),
  name: LocalizedText,
  description: z.object({ de: z.string(), en: z.string() }),
  permissions: z.array(z.string()),
  permissionsAllDepartments: z.array(z.string()),
  version: z.number(),
});
export type Role = z.infer<typeof Role>;

/** API tokens end after at most this many days (2 years). */
export const API_TOKEN_MAX_DAYS = 730;
/** The tokens page and the tasks remind of the expiry this many days before. */
export const API_TOKEN_REMINDER_DAYS = 30;

/** An IPv4 or IPv6 address, optionally with a prefix length (`10.0.0.0/8`, `2001:db8::/32`). */
export const AllowedAddress = z
  .string()
  .trim()
  .regex(/^(\d{1,3}(\.\d{1,3}){3}|[0-9a-fA-F:]+:[0-9a-fA-F:.]*)(\/\d{1,3})?$/, { message: 'IP address or network' });

export const ApiTokenInput = z.object({
  name: z.string().trim().min(1).max(100),
  /** Who receives data through the token (system and operator), e.g. „Alarmierungsdienst XY (Firma Z)“; register and access report. */
  recipient: z.string().trim().min(3).max(200),
  /** What the receiving system does with the data; register and access report. */
  purpose: z.string().trim().min(3).max(500),
  /** Permission IDs the token may use, always brigade-wide. */
  scopes: z.array(z.string()).min(1),
  /** Last day the token works (Europe/Berlin); required, at most 2 years ahead (`tokens.expiryTooLate`). */
  expiresOn: z.iso.date(),
  /** Only requests from these addresses or networks are accepted; empty = any address. */
  allowedAddresses: z.array(AllowedAddress).max(20).default([]),
});
export type ApiTokenInput = z.input<typeof ApiTokenInput>;

/** Personal access tokens end after at most this many days; without a day in the request this many. */
export const PERSONAL_TOKEN_MAX_DAYS = 365;
export const PERSONAL_TOKEN_DEFAULT_DAYS = 90;
/** Active personal access tokens per user. */
export const PERSONAL_TOKEN_LIMIT = 10;
/** Right to create personal access tokens. */
export const PERSONAL_TOKENS_PERMISSION = 'core.tokens.personal';

/**
 * Personal access token of a user (e.g. for an AI assistant): acts as the user with his rights as of now, reduced to the
 * scopes. Never administration and security (`core.*`, backup, privacy, step-up permissions); only exact permission IDs.
 * Creating needs a session confirmed with the second factor.
 */
export const PersonalTokenInput = z.object({
  name: z.string().trim().min(1).max(100),
  scopes: z.array(z.string()).min(1),
  /** Last day the token works (Europe/Berlin); left out = 90 days, at most 365 days ahead (`tokens.expiryTooLate`). */
  expiresOn: z.iso.date().optional(),
  /** Only requests from these addresses or networks are accepted; empty = any address. */
  allowedAddresses: z.array(AllowedAddress).max(20).default([]),
});
export type PersonalTokenInput = z.input<typeof PersonalTokenInput>;

/** A permission the user may name as a scope of a personal access token (held by him and allowed for tokens). */
export const PersonalTokenScope = z.object({ id: z.string(), name: LocalizedText, scope: z.enum(['brigade', 'department']) });
export type PersonalTokenScope = z.infer<typeof PersonalTokenScope>;

/**
 * Scopes that only read, an explicit list (no guessing from the name): preselected when creating a personal access token.
 * Everything else, writing scopes and anything that is not listed here, is chosen on purpose and marked as writing.
 */
export const READ_ONLY_SCOPES: readonly string[] = [
  'masterdata.self',
  'masterdata.persons.read',
  'masterdata.persons.directory',
  'training.self',
  'training.read',
  'incidents.self',
  'incidents.reports.read',
  'incidents.statistics',
  'equipment.read',
  'respiratory-protection.self',
  'respiratory-protection.read',
  'compensation.self',
  'clothing.self',
  'clothing.read',
  'cost-recovery.read',
  'duty-officer.read',
  'promotions.read',
];
export const isReadOnlyScope = (id: string): boolean => READ_ONLY_SCOPES.includes(id);

export const ApiTokenInput = z.object({
  name: z.string().trim().min(1).max(100),
  /** Who receives data through the token (system and operator), e.g. „Alarmierungsdienst XY (Firma Z)“; register and access report. */
  recipient: z.string().trim().min(3).max(200),
  /** What the receiving system does with the data; register and access report. */
  purpose: z.string().trim().min(3).max(500),
  /** Permission IDs the token may use, always brigade-wide. */
  scopes: z.array(z.string()).min(1),
  /** Last day the token works (Europe/Berlin); required, at most 2 years ahead (`tokens.expiryTooLate`). */
  expiresOn: z.iso.date(),
  /** Only requests from these addresses or networks are accepted; empty = any address. */
  allowedAddresses: z.array(AllowedAddress).max(20).default([]),
});
export type ApiTokenInput = z.input<typeof ApiTokenInput>;

/** Personal access tokens end after at most this many days; without a day in the request this many. */
export const PERSONAL_TOKEN_MAX_DAYS = 365;
export const PERSONAL_TOKEN_DEFAULT_DAYS = 90;
/** Active personal access tokens per user. */
export const PERSONAL_TOKEN_LIMIT = 10;
/** Right to create personal access tokens. */
export const PERSONAL_TOKENS_PERMISSION = 'core.tokens.personal';

/**
 * Personal access token of a user (e.g. for an AI assistant): acts as the user with his rights as of now, reduced to the
 * scopes. Never administration and security (`core.*`, backup, privacy, step-up permissions); only exact permission IDs.
 * Creating needs a session confirmed with the second factor.
 */
export const PersonalTokenInput = z.object({
  name: z.string().trim().min(1).max(100),
  scopes: z.array(z.string()).min(1),
  /** Last day the token works (Europe/Berlin); left out = 90 days, at most 365 days ahead (`tokens.expiryTooLate`). */
  expiresOn: z.iso.date().optional(),
  /** Only requests from these addresses or networks are accepted; empty = any address. */
  allowedAddresses: z.array(AllowedAddress).max(20).default([]),
});
export type PersonalTokenInput = z.input<typeof PersonalTokenInput>;

/** A permission the user may name as a scope of a personal access token (held by him and allowed for tokens). */
export const PersonalTokenScope = z.object({ id: z.string(), name: LocalizedText, scope: z.enum(['brigade', 'department']) });
export type PersonalTokenScope = z.infer<typeof PersonalTokenScope>;

/** Scopes that only read: preselected when creating a personal access token, everything else is chosen on purpose. */
export const isReadOnlyScope = (id: string): boolean => /\.(read|directory|statistics)$/.test(id);

export const ApiToken = z.object({
  id: z.string(),
  name: z.string(),
  /** `service`: token of a technical user for another system; `personal`: personal access token of a real user. */
  kind: z.enum(['service', 'personal']).default('service'),
  /** Owner of a personal access token (administrators see all of them, metadata only). */
  ownerId: z.string().nullable().optional(),
  ownerName: z.string().nullable().optional(),
  recipient: z.string().default(''),
  purpose: z.string().default(''),
  allowedAddresses: z.array(z.string()),
  scopes: z.array(z.string()),
  prefix: z.string(),
  createdAt: z.string(),
  expiresAt: z.string().nullable(),
  lastUsedAt: z.string().nullable(),
  revokedAt: z.string().nullable(),
  /** Scopes without effect: permissions with step-up are never granted to tokens (shown struck through). */
  inactiveScopes: z.array(z.string()),
});
export type ApiToken = z.infer<typeof ApiToken>;

/** Response when creating a token: the plain token is shown exactly once. */
export const CreatedApiToken = ApiToken.extend({ token: z.string() });
export type CreatedApiToken = z.infer<typeof CreatedApiToken>;

export const ModuleActivation = z.object({ active: z.boolean() });
export type ModuleActivation = z.infer<typeof ModuleActivation>;

export const ModuleStatus = z.object({
  id: z.string(),
  name: LocalizedText,
  version: z.string(),
  active: z.boolean(),
  requires: z.array(z.string()),
  optional: z.array(z.string()),
});
export type ModuleStatus = z.infer<typeof ModuleStatus>;

/** Request a password reset link; the answer is the same whether the user exists or not. */
export const PasswordResetRequest = z.object({ login: z.string().trim().min(1) });
export type PasswordResetRequest = z.infer<typeof PasswordResetRequest>;

export const PasswordResetConfirm = z.object({ token: z.string().min(10), password: Password });
export type PasswordResetConfirm = z.infer<typeof PasswordResetConfirm>;

/** A session of the own account („Angemeldete Geräte“ in the profile); impersonations are not listed. */
export const MySession = z.object({
  /** Public reference of the session (not the cookie value). */
  id: z.string(),
  /** Browser and system from the user agent, e.g. „Firefox auf Windows“; `null` if unknown. */
  browser: z.string().nullable(),
  /** Shortened address the session was opened from, e.g. `203.0.113.x`. */
  address: z.string().nullable(),
  createdAt: z.string(),
  lastActivityAt: z.string(),
  /** „Angemeldet bleiben“. */
  persistent: z.boolean(),
  /** The session of this request. */
  current: z.boolean(),
});
export type MySession = z.infer<typeof MySession>;
