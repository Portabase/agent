CREATE TABLE IF NOT EXISTS marks (
    id SERIAL PRIMARY KEY,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

CREATE TABLE IF NOT EXISTS events (
    id BIGSERIAL PRIMARY KEY,
    mark_id INTEGER NOT NULL REFERENCES marks (id),
    payload TEXT NOT NULL
);

WITH mark AS (INSERT INTO marks DEFAULT VALUES RETURNING id)
INSERT INTO events (mark_id, payload)
SELECT mark.id, md5(random()::text)
FROM mark, generate_series(1, 10000);

SELECT marks.id AS mark, marks.created_at, count(events.id) AS events
FROM marks JOIN events ON events.mark_id = marks.id
GROUP BY marks.id
ORDER BY marks.id;
