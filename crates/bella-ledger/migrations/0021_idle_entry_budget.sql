-- Record whether an idle worker advertised single-job idle-entry memory
-- admission separately from its honest concurrent memory headroom.
ALTER TABLE machine_runtime ADD COLUMN allow_idle_entry INTEGER NOT NULL DEFAULT 0;
