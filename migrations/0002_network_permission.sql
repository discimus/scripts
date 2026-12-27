-- Schema version 2: permissão administrativa de rede por script e registro
-- da política efetiva em cada execução. O padrão continua sem rede.

ALTER TABLE scripts
    ADD COLUMN network_enabled boolean NOT NULL DEFAULT false;

ALTER TABLE executions
    ADD COLUMN network_mode text NOT NULL DEFAULT 'none'
        CHECK (network_mode IN ('none', 'egress'));

UPDATE schema_info
SET schema_version = 2,
    updated_at = now()
WHERE singleton = true;
