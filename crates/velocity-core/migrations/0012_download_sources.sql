-- Schema 12 (#564): for a download with mirrors, each source and how it served it, as JSON
-- (`SourceUse`: host and port only, never a path, query or login). NULL for a download with one
-- source, and for every one saved before schema 12.
ALTER TABLE downloads ADD COLUMN sources_json TEXT;
