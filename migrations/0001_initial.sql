-- Schema version 1: scripts, versões imutáveis, imagens, execuções e metadados de schema.

CREATE TABLE schema_info (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    schema_version integer NOT NULL CHECK (schema_version > 0),
    updated_at timestamptz NOT NULL DEFAULT now()
);

INSERT INTO schema_info (singleton, schema_version) VALUES (true, 1);

CREATE TABLE images (
    id uuid PRIMARY KEY,
    base_image text NOT NULL CHECK (length(trim(base_image)) > 0),
    base_image_digest text NOT NULL CHECK (base_image_digest LIKE 'sha256:%'),
    environment_hash text NOT NULL UNIQUE CHECK (environment_hash ~ '^[0-9a-f]{64}$'),
    image_tag text NOT NULL UNIQUE CHECK (length(trim(image_tag)) > 0),
    status text NOT NULL CHECK (status IN ('pending', 'building', 'ready', 'failed')),
    error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE scripts (
    id uuid PRIMARY KEY,
    name text NOT NULL CHECK (length(trim(name)) > 0),
    description text,
    enabled boolean NOT NULL DEFAULT true,
    current_version integer NOT NULL CHECK (current_version > 0),
    lock_version bigint NOT NULL DEFAULT 0 CHECK (lock_version >= 0),
    removed_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX scripts_active_name_uq ON scripts (lower(name)) WHERE removed_at IS NULL;
CREATE INDEX scripts_removed_at_idx ON scripts (removed_at);

CREATE TABLE script_versions (
    id uuid PRIMARY KEY,
    script_id uuid NOT NULL REFERENCES scripts(id) ON DELETE RESTRICT,
    version integer NOT NULL CHECK (version > 0),
    content text NOT NULL CHECK (length(content) > 0),
    requirements_content text NOT NULL,
    requirements_hash text NOT NULL CHECK (requirements_hash ~ '^[0-9a-f]{64}$'),
    image_id uuid NOT NULL REFERENCES images(id) ON DELETE RESTRICT,
    created_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT script_versions_script_version_uq UNIQUE (script_id, version)
);

CREATE INDEX script_versions_image_id_idx ON script_versions (image_id);

-- Versões são imutáveis: nem UPDATE nem DELETE são permitidos, mesmo via SQL direto.
CREATE FUNCTION prevent_script_version_mutation() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'script_versions are immutable (attempted %)', TG_OP
        USING ERRCODE = '55000';
END;
$$;

CREATE TRIGGER script_versions_immutable
BEFORE UPDATE OR DELETE ON script_versions
FOR EACH ROW EXECUTE FUNCTION prevent_script_version_mutation();

CREATE TABLE executions (
    id uuid PRIMARY KEY,
    script_id uuid NOT NULL,
    script_version integer NOT NULL,
    image_id uuid NOT NULL REFERENCES images(id) ON DELETE RESTRICT,
    payload jsonb NOT NULL,
    status text NOT NULL CHECK (status IN ('pending', 'running', 'succeeded', 'failed', 'timeout', 'infra_error')),
    exit_code integer,
    stdout text NOT NULL DEFAULT '',
    stderr text NOT NULL DEFAULT '',
    duration_ms bigint CHECK (duration_ms IS NULL OR duration_ms >= 0),
    started_at timestamptz,
    finished_at timestamptz,
    error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT executions_script_version_fk
        FOREIGN KEY (script_id, script_version)
        REFERENCES script_versions (script_id, version)
        ON DELETE RESTRICT
);

CREATE INDEX executions_script_id_idx ON executions (script_id, created_at DESC);
CREATE INDEX executions_status_idx ON executions (status, created_at DESC);
CREATE INDEX executions_created_at_idx ON executions (created_at DESC);
CREATE INDEX executions_image_id_idx ON executions (image_id);
