-- Postgres cannot remove a value from an enum, so the type is rebuilt without it. Rooms on 'chat'
-- become 'feed', the narrower neighbor: rolling back must not widen anything.

COMMENT ON COLUMN room_commands.requested_role IS NULL;
DELETE FROM room_commands WHERE requested_role IS NULL;
ALTER TABLE room_commands ALTER COLUMN requested_role SET NOT NULL;

ALTER TABLE rooms ALTER COLUMN journal_policy DROP DEFAULT;

UPDATE rooms SET journal_policy = 'feed' WHERE journal_policy = 'chat';

ALTER TYPE journal_policy RENAME TO journal_policy_old;
CREATE TYPE journal_policy AS ENUM ('disabled', 'feed', 'full');

ALTER TABLE rooms
    ALTER COLUMN journal_policy TYPE journal_policy
    USING journal_policy::text::journal_policy;

ALTER TABLE rooms ALTER COLUMN journal_policy SET DEFAULT 'feed';

DROP TYPE journal_policy_old;

COMMENT ON COLUMN rooms.journal_policy IS
    'How much of history.jsonl a NON-ORGANIZER may read, on top of tracker_policy deciding whether '
    'they may reach the feed at all: disabled = 404, feed = check/gap with the rest withheld and '
    'counted, full = the file as written plus the download. Organizers always read everything.';
