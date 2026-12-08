-- Scheduled calendar imports: one schedule per import profile (address encrypted, last run for the UI).
CREATE TABLE IF NOT EXISTS core.import_schedule (
    profile character varying(255) NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    rhythm character varying(16) DEFAULT 'weekly' NOT NULL,
    weekday smallint DEFAULT 1 NOT NULL,
    hour smallint DEFAULT 6 NOT NULL,
    url text NOT NULL,
    display character varying(255) NOT NULL,
    configured_by character varying(255) NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    last_run_at timestamp with time zone,
    last_trigger character varying(16),
    last_status character varying(16),
    last_counts jsonb,
    last_errors jsonb DEFAULT '[]'::jsonb NOT NULL,
    CONSTRAINT import_schedule_pkey PRIMARY KEY (profile),
    CONSTRAINT import_schedule_rhythm_check CHECK (rhythm IN ('weekly', 'daily')),
    CONSTRAINT import_schedule_weekday_check CHECK (weekday BETWEEN 1 AND 7),
    CONSTRAINT import_schedule_hour_check CHECK (hour BETWEEN 0 AND 23)
);
