-- Пауза между запросами действует и после ошибки, и на стыке задач.
-- Последний успешный запрос старого загрузчика учитывается отдельно.
ALTER TABLE ingestion_state ADD COLUMN last_request_at TIMESTAMPTZ NULL;
