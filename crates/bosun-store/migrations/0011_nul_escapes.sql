-- Postgres cannot cast text with the JSON escape \u0000 to jsonb, and the
-- queries that read events cast every row of a session, so one NUL from a
-- tool result broke every read of its session. The store now writes U+FFFD
-- for each NUL; this migration does the same to the rows already stored.
--
-- The pattern matches \u0000 only where it is an escape: after an even
-- number of backslashes. A pass cannot match two escapes next to each other,
-- so each table is updated until no row matches.

ALTER TABLE events NO FORCE ROW LEVEL SECURITY;
ALTER TABLE messages NO FORCE ROW LEVEL SECURITY;

DO $$
BEGIN
    LOOP
        UPDATE events
        SET payload = regexp_replace(payload, '((^|[^\\])(\\\\)*)\\u0000', '\1\\ufffd', 'g')
        WHERE payload ~ '(^|[^\\])(\\\\)*\\u0000';
        EXIT WHEN NOT FOUND;
    END LOOP;
    LOOP
        UPDATE messages
        SET block = regexp_replace(block, '((^|[^\\])(\\\\)*)\\u0000', '\1\\ufffd', 'g')
        WHERE block ~ '(^|[^\\])(\\\\)*\\u0000';
        EXIT WHEN NOT FOUND;
    END LOOP;
END
$$;

ALTER TABLE events FORCE ROW LEVEL SECURITY;
ALTER TABLE messages FORCE ROW LEVEL SECURITY;
