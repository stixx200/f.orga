-- Personal access tokens: a token of the real user (`kind = 'personal'`, `user_id` = the user) next to the service tokens
-- of technical users (`kind = 'service'`). The right `core.tokens.personal` lets a user create them; the standard roles
-- (role templates) get it, the administrator role holds it through `*`.
ALTER TABLE core.api_token ADD COLUMN IF NOT EXISTS kind character varying(16) DEFAULT 'service' NOT NULL;

ALTER TABLE core.api_token
    ADD CONSTRAINT api_token_kind_check CHECK (kind IN ('service', 'personal'));

-- Changes made with an API token carry the token (`core.history.token_id`; audit entries carry `viaTokenId`).
ALTER TABLE core.history ADD COLUMN IF NOT EXISTS token_id uuid;

CREATE INDEX IF NOT EXISTS api_token_user_kind_idx ON core.api_token (user_id, kind);

UPDATE core.role
   SET permissions = permissions || '["core.tokens.personal"]'::jsonb
 WHERE template_key IN (
         'commander', 'department-commander', 'group-leader', 'course-coordinator', 'breathing-apparatus-officer',
         'equipment-officer', 'member', 'administration', 'clothing-officer', 'duty-officer'
       )
   AND NOT permissions @> '["*"]'::jsonb
   AND NOT permissions @> '["core.tokens.personal"]'::jsonb;
