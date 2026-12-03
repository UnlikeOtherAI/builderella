ALTER TABLE jobs ADD COLUMN dependency_warnings TEXT NOT NULL DEFAULT '[]';
ALTER TABLE attempts ADD COLUMN observation_started_at INTEGER;
ALTER TABLE attempts ADD COLUMN last_child_output_at INTEGER;
ALTER TABLE attempts ADD COLUMN last_step_progress_at INTEGER;
ALTER TABLE attempts ADD COLUMN usage_sample_at INTEGER;
ALTER TABLE attempts ADD COLUMN measured_cpu_milli INTEGER;
ALTER TABLE attempts ADD COLUMN usage_sent_at INTEGER;
ALTER TABLE attempts ADD COLUMN observation_resumed_at INTEGER;
ALTER TABLE attempts ADD COLUMN attempt_contact_at INTEGER;
