-- Release of the incident for billing (Kostenersatz). A report is released only for compensation; the incident is
-- released for billing once all its reports are, by a separate act. The release is stored on the incident.
ALTER TABLE incidents.incident
    ADD COLUMN billing_released_at timestamp with time zone,
    ADD COLUMN billing_released_by character varying(255);

-- Existing data: an incident whose reports were all released for billing is released for billing as an incident
-- (time of the latest lock of its reports, else of this migration; nobody released it as a person, so no name).
-- This runs before the reports are converted.
UPDATE incidents.incident i
   SET billing_released_at = coalesce((SELECT max(r.locked_at) FROM incidents.report r WHERE r.incident_id = i.id), now()),
       billing_released_by = NULL
 WHERE EXISTS (SELECT 1 FROM incidents.report r WHERE r.incident_id = i.id)
   AND NOT EXISTS (SELECT 1 FROM incidents.report r WHERE r.incident_id = i.id AND r.status <> 'released-billing');

-- The report status "released-billing" no longer exists: those reports are released for compensation (locks stay).
UPDATE incidents.report SET status = 'released-compensation' WHERE status = 'released-billing';
