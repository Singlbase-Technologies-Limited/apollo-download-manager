-- Schema 11 (#606): the computer's UTC offset, in seconds east of UTC, when a waiting download's
-- own start time was set; NULL with no start time, and for every one saved before schema 11. The
-- manager saves it with the queue, beside `start_at`.
ALTER TABLE downloads ADD COLUMN start_at_utc_offset INTEGER;
