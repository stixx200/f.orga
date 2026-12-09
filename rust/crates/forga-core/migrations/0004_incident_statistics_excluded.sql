-- An incident can be excluded from the statistics (not counted, no statistics features required).
ALTER TABLE incidents.incident
    ADD COLUMN IF NOT EXISTS statistics_excluded boolean DEFAULT false NOT NULL,
    ADD COLUMN IF NOT EXISTS statistics_excluded_reason text DEFAULT ''::text NOT NULL;
