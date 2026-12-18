-- UUIDs identify messages but do not order consecutive writes in one timestamp.
-- Allocate the tie-breaker on insert, including for writers outside the daemon.
-- Existing rows receive a stable order during the rewrite; the old schema did
-- not record their original insertion order.
ALTER TABLE conversation_messages
    ADD COLUMN write_order BIGINT GENERATED ALWAYS AS IDENTITY;

CREATE UNIQUE INDEX idx_conversation_messages_history
    ON conversation_messages (conversation_id, created_at, write_order);
