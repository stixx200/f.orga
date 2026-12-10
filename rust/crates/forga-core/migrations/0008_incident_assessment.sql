-- The cost-recovery assessment ("kostenpflichtig" with its reason) moves from the incident to cost recovery: whoever
-- prepares the notice decides, not whoever closes the incident. One row per assessed incident.
CREATE TABLE cost_recovery.incident_assessment (
    incident_id character varying(255) NOT NULL,
    chargeable boolean NOT NULL,
    reason text DEFAULT ''::text NOT NULL,
    set_by character varying(255) NOT NULL,
    set_at timestamp with time zone NOT NULL
);

ALTER TABLE ONLY cost_recovery.incident_assessment
    ADD CONSTRAINT incident_assessment_pkey PRIMARY KEY (incident_id);

-- Existing data: every incident marked chargeable keeps its mark and its reason; an incident with a notice (not discarded)
-- counts as chargeable too, so its notice is not left without an assessment. The old columns
-- `incidents.incident.chargeable` and `chargeable_reason` stay untouched (no longer read or written by the application);
-- incidents not marked chargeable get no row (not yet assessed).
INSERT INTO cost_recovery.incident_assessment (incident_id, chargeable, reason, set_by, set_at)
SELECT i.id::text, true, i.chargeable_reason, 'Migration 0008', now()
  FROM incidents.incident i
 WHERE i.chargeable
    OR EXISTS (SELECT 1 FROM cost_recovery.notice n WHERE n.incident_id = i.id::text AND n.status <> 'discarded');

-- The history of the assessment starts with these rows (the earlier changes stay in the history of the incident).
INSERT INTO core.history (id, entity, entity_id, action, changes, "timestamp")
SELECT gen_random_uuid(), 'cost_recovery.incident_assessment', a.incident_id, 'created',
       jsonb_build_object(
           'chargeable', jsonb_build_object('old', NULL, 'new', a.chargeable),
           'reason', jsonb_build_object('old', NULL, 'new', a.reason),
           'setBy', jsonb_build_object('old', NULL, 'new', a.set_by),
           'setAt', jsonb_build_object('old', NULL, 'new', to_char(a.set_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))),
       a.set_at
  FROM cost_recovery.incident_assessment a;

-- The ready-made reasons move from the incident settings to the cost-recovery settings (copied; the old key stays).
INSERT INTO core.setting (section, value, version)
SELECT 'cost-recovery.general', jsonb_build_object('chargeableReasons', s.value -> 'chargeableReasons'), 1
  FROM core.setting s
 WHERE s.section = 'incidents.general' AND s.value ? 'chargeableReasons'
ON CONFLICT (section) DO UPDATE
   SET value = core.setting.value || jsonb_build_object('chargeableReasons', EXCLUDED.value -> 'chargeableReasons'),
       version = core.setting.version + 1
 WHERE NOT (core.setting.value ? 'chargeableReasons');
