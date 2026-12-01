-- Verbatim message text. `content` remains the indexed/normalized projection
-- (search and display text); `source_content` preserves what the adapter
-- actually parsed so export, raw reads and anchored evidence can round-trip
-- exactly. NULL means identical to `content` (the common case).
ALTER TABLE messages ADD COLUMN source_content TEXT;
