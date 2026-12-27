-- 0013: denormalized auto_size flag so job views never decompress job_specs.
ALTER TABLE jobs ADD COLUMN auto_size INTEGER NOT NULL DEFAULT 1;
UPDATE jobs SET auto_size = 0
WHERE spec != '' AND json_extract(spec, '$.auto_size') = 0;
