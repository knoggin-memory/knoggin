-- SPDX-License-Identifier: AGPL-3.0-only
-- The state database on Postgres. `doc` is the sealed document.
CREATE TABLE knoggin_state (
  pk         text   COLLATE "C" NOT NULL,
  sk         text   COLLATE "C" NOT NULL,
  version    bigint NOT NULL,
  expires_ms bigint,
  doc        bytea  NOT NULL,
  PRIMARY KEY (pk, sk)
);
CREATE INDEX knoggin_state_expires ON knoggin_state (expires_ms) WHERE expires_ms IS NOT NULL;
ALTER TABLE knoggin_state ENABLE ROW LEVEL SECURITY;
-- The router owns the table and is not bound by these policies. The other logins read
-- every row and may delete any row outside the partition meta.
CREATE POLICY knoggin_read ON knoggin_state FOR SELECT USING (true);
CREATE POLICY knoggin_delete_outside_meta ON knoggin_state FOR DELETE USING (pk <> 'meta');
