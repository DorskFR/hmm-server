-- Triggers rather than server code keep these rules, so a previous release running on this
-- database keeps them too.

-- Bytes kept per project; the row with the empty name is the total over all projects.
CREATE TABLE storage_usage (
    project text   PRIMARY KEY,
    bytes   bigint NOT NULL
);

-- The total comes first: every writer then waits on the same row before any other, which rules out
-- deadlocks between projects.
CREATE FUNCTION add_storage_usage(of_project text, delta bigint) RETURNS void LANGUAGE sql AS $$
    INSERT INTO storage_usage AS u (project, bytes) VALUES ('', delta)
        ON CONFLICT (project) DO UPDATE SET bytes = u.bytes + EXCLUDED.bytes;
    INSERT INTO storage_usage AS u (project, bytes) VALUES (of_project, delta)
        ON CONFLICT (project) DO UPDATE SET bytes = u.bytes + EXCLUDED.bytes;
$$;

-- The text length, unlike pg_column_size, is the same at insert and at delete whatever the
-- compression, so the two cancel out exactly.
CREATE FUNCTION count_report_bytes() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'INSERT' THEN
        PERFORM add_storage_usage(OLD.project, -octet_length(OLD.envelope::text)::bigint);
    END IF;
    IF TG_OP <> 'DELETE' THEN
        PERFORM add_storage_usage(NEW.project, octet_length(NEW.envelope::text)::bigint);
    END IF;
    RETURN NULL;
END
$$;

CREATE FUNCTION count_attachment_bytes() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'INSERT' THEN
        PERFORM add_storage_usage(OLD.project, -OLD.bytes);
    END IF;
    IF TG_OP <> 'DELETE' THEN
        PERFORM add_storage_usage(NEW.project, NEW.bytes);
    END IF;
    RETURN NULL;
END
$$;

-- Locked before the backfill, and in the order ingest writes them, so that a server still running
-- can neither slip a report past the count nor deadlock with it.
LOCK TABLE reports IN SHARE ROW EXCLUSIVE MODE;
LOCK TABLE attachments IN SHARE ROW EXCLUSIVE MODE;

CREATE TRIGGER count_bytes AFTER INSERT OR DELETE OR UPDATE OF project, envelope ON reports
    FOR EACH ROW EXECUTE FUNCTION count_report_bytes();
CREATE TRIGGER count_bytes AFTER INSERT OR DELETE OR UPDATE OF project, bytes ON attachments
    FOR EACH ROW EXECUTE FUNCTION count_attachment_bytes();

INSERT INTO storage_usage (project, bytes)
SELECT project, sum(bytes)::bigint
FROM (
    SELECT project, octet_length(envelope::text) AS bytes FROM reports
    UNION ALL
    SELECT project, bytes FROM attachments
) kept
GROUP BY project;
INSERT INTO storage_usage (project, bytes)
SELECT '', COALESCE(sum(bytes), 0)::bigint FROM storage_usage;

-- Objects the sweep has decided to delete. An attachment can no longer name one of them, so an
-- upload that commits very late fails instead of keeping a report without its image.
CREATE TABLE swept_objects (
    object_key text        PRIMARY KEY,
    bytes      bigint      NOT NULL,
    swept_at   timestamptz NOT NULL DEFAULT now()
);

CREATE FUNCTION refuse_swept_object() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM swept_objects WHERE object_key = NEW.object_key) THEN
        RAISE EXCEPTION 'object % was swept as orphaned', NEW.object_key;
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER refuse_swept BEFORE INSERT OR UPDATE OF object_key ON attachments
    FOR EACH ROW EXECUTE FUNCTION refuse_swept_object();

ALTER TABLE api_keys ADD COLUMN parent_id uuid REFERENCES api_keys (id);

-- Fires again for each child it revokes, and so reaches every descendant.
CREATE FUNCTION revoke_child_keys() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE api_keys SET revoked_at = NEW.revoked_at
    WHERE parent_id = NEW.id AND revoked_at IS NULL;
    RETURN NULL;
END
$$;

CREATE TRIGGER revoke_children AFTER UPDATE OF revoked_at ON api_keys
    FOR EACH ROW WHEN (OLD.revoked_at IS NULL AND NEW.revoked_at IS NOT NULL)
    EXECUTE FUNCTION revoke_child_keys();
