ALTER TABLE ingestion_state ADD COLUMN last_pass_completed_at TIMESTAMPTZ NULL;

CREATE FUNCTION record_feed_pass_completion() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE ingestion_state SET last_pass_completed_at = clock_timestamp();
    RETURN NULL;
END;
$$;

-- Срабатывает в конце транзакции после сохранения последней страницы и курсора.
-- UPDATE OF срабатывает и у пустого прохода, когда граница не изменилась.
CREATE CONSTRAINT TRIGGER record_feed_pass_completion
AFTER UPDATE OF newest_fetched_id ON ingestion_state
DEFERRABLE INITIALLY DEFERRED
FOR EACH ROW EXECUTE FUNCTION record_feed_pass_completion();
