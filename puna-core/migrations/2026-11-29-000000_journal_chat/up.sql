-- A journal policy between 'feed' and 'full', and the chat input that goes with it.
--
-- 'chat'      a PARTICIPANT (staff, or a slot holder) also reads chat, connects and disconnects, and
--             a slot holder may send chat from the feed page. Anybody else gets exactly 'feed'. No
--             download.
--
-- No existing room changes: the column default stays 'feed', and creation states its own answer.
ALTER TYPE journal_policy ADD VALUE 'chat' BEFORE 'full';

COMMENT ON COLUMN rooms.journal_policy IS
    'How much of history.jsonl a NON-ORGANIZER may read, on top of tracker_policy deciding whether '
    'they may reach the feed at all: disabled = 404, feed = check/gap with the rest withheld and '
    'counted, chat = feed plus chat/connected/disconnected for participants only, full = the file '
    'as written plus the download. Organizers always read everything.';

-- A chat line is authorized by holding the slot, which is not a staff role, so there is nothing
-- truthful to put here. NULL says the slot's own holder asked.
ALTER TABLE room_commands ALTER COLUMN requested_role DROP NOT NULL;

COMMENT ON COLUMN room_commands.requested_role IS
    'The staff role that authorized this, frozen at request time. NULL for a command authorized by '
    'holding the slot it acts as rather than by any role.';
