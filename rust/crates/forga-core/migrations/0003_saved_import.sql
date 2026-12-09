-- Saved imports: profile + column mapping + options + calendar address, with an optional schedule and an optional
-- deletion of entries that disappeared from the calendar. Replaces the use of core.import_schedule (kept, unused).
CREATE TABLE IF NOT EXISTS core.saved_import (
    id uuid NOT NULL,
    name character varying(120) NOT NULL,
    profile character varying(255) NOT NULL,
    mapping jsonb DEFAULT '{}'::jsonb NOT NULL,
    options jsonb DEFAULT '{}'::jsonb NOT NULL,
    url text NOT NULL,
    display character varying(255) NOT NULL,
    delete_missing boolean DEFAULT false NOT NULL,
    schedule_enabled boolean DEFAULT false NOT NULL,
    rhythm character varying(16) DEFAULT 'weekly' NOT NULL,
    weekday smallint DEFAULT 1 NOT NULL,
    hour smallint DEFAULT 6 NOT NULL,
    configured_by character varying(255) NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    last_run_at timestamp with time zone,
    last_trigger character varying(16),
    last_status character varying(16),
    last_counts jsonb,
    last_errors jsonb DEFAULT '[]'::jsonb NOT NULL,
    CONSTRAINT saved_import_pkey PRIMARY KEY (id),
    CONSTRAINT saved_import_rhythm_check CHECK (rhythm IN ('weekly', 'daily')),
    CONSTRAINT saved_import_weekday_check CHECK (weekday BETWEEN 1 AND 7),
    CONSTRAINT saved_import_hour_check CHECK (hour BETWEEN 0 AND 23)
);

CREATE UNIQUE INDEX IF NOT EXISTS saved_import_name_unique ON core.saved_import (lower(name));

-- The external UIDs a saved import has delivered: the only entries its deletion may ever touch.
CREATE TABLE IF NOT EXISTS core.saved_import_entry (
    saved_import_id uuid NOT NULL REFERENCES core.saved_import (id) ON DELETE CASCADE,
    uid character varying(255) NOT NULL,
    seen_at timestamp with time zone NOT NULL,
    -- Version of the entry right after the import; an entry changed since then is not deleted.
    entry_version integer,
    CONSTRAINT saved_import_entry_pkey PRIMARY KEY (saved_import_id, uid)
);

-- Existing schedules (only the duty roster can load a calendar): same address, rhythm and last run; the former fixed
-- mapping of the calendar columns becomes the saved mapping. Nothing is deleted until the user switches it on.
INSERT INTO core.saved_import (id, name, profile, mapping, options, url, display, delete_missing, schedule_enabled,
                               rhythm, weekday, hour, configured_by, created_at, updated_at, last_run_at,
                               last_trigger, last_status, last_counts, last_errors)
SELECT gen_random_uuid(), 'EvD-Dienst (iCal)', s.profile,
       '{"uid":"UID","title":"SUMMARY","from":"DTSTART","to":"DTEND","notes":"DESCRIPTION"}'::jsonb, '{}'::jsonb,
       s.url, s.display, false, s.enabled, s.rhythm, s.weekday, s.hour, s.configured_by, s.updated_at, s.updated_at,
       s.last_run_at, s.last_trigger, s.last_status, s.last_counts, s.last_errors
FROM core.import_schedule s
WHERE s.profile = 'duty-officer.roster'
  AND NOT EXISTS (SELECT 1 FROM core.saved_import x WHERE x.profile = s.profile);
