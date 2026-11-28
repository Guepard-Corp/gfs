#!/usr/bin/env python3
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCHEMA = HERE / "src/sql/schema.sql"
BOOTSTRAP = HERE.parent.parent / "adapters/db-providers/src/clone_bootstrap.sql"
OUTPUT = HERE / "src/sql/upgrade_0_5_4.sql"


def statement_end(text, start, tag):
    body = text.index(tag, start) + len(tag)
    close = text.index(tag, body)
    return text.index(";", close) + 1


def function_blocks(text, marker, tag):
    blocks = []
    for match in re.finditer(r"^" + re.escape(marker), text, re.MULTILINE):
        start = match.start()
        dollar = text.find(tag, start)
        c_body = text.find("AS 'MODULE_PATHNAME'", start)
        if c_body != -1 and (dollar == -1 or c_body < dollar):
            end = text.index(";", c_body) + 1
        else:
            end = statement_end(text, start, tag)
        blocks.append((start, end))
    return blocks


def inside(spans, offset):
    return any(start <= offset < end for start, end in spans)


def unquoted_semicolon(text, start):
    quoted = False
    for offset in range(start, len(text)):
        if text[offset] == "'":
            quoted = not quoted
        elif text[offset] == ";" and not quoted:
            return offset
    raise ValueError(f"unterminated statement at {start}")


def top_level_statements(text, spans, prefixes):
    statements = []
    for match in re.finditer(r"^(" + "|".join(re.escape(p) for p in prefixes) + r")", text, re.MULTILINE):
        if inside(spans, match.start()):
            continue
        statements.append(text[match.start():unquoted_semicolon(text, match.start()) + 1])
    return statements


def role_block(text):
    match = re.search(r"^DO \$\$\nBEGIN\n    IF NOT EXISTS \(SELECT 1 FROM pg_catalog\.pg_roles WHERE rolname = 'gfs_definer'\).*?^END \$\$;", text, re.MULTILINE | re.DOTALL)
    if match is None:
        sys.exit("the gfs_definer role block moved")
    return match.group(0)


PRELUDE = """\\set ON_ERROR_STOP on
SET client_min_messages TO warning;

{roles}

CREATE SCHEMA IF NOT EXISTS gfs_ext;
GRANT USAGE ON SCHEMA gfs_ext TO PUBLIC;
DO $upgrade$
DECLARE ext text;
BEGIN
    FOREACH ext IN ARRAY ARRAY['postgres_fdw', 'dblink'] LOOP
        IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = ext) THEN
            EXECUTE pg_catalog.format('CREATE EXTENSION %I SCHEMA gfs_ext', ext);
        ELSIF (SELECT n.nspname FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
                WHERE e.extname = ext) <> 'gfs_ext' THEN
            EXECUTE pg_catalog.format('ALTER EXTENSION %I SET SCHEMA gfs_ext', ext);
        END IF;
    END LOOP;
    IF EXISTS (SELECT 1 FROM pg_catalog.pg_foreign_server WHERE srvname = 'gfs_remote_srv') THEN
        IF EXISTS (SELECT 1 FROM pg_catalog.pg_foreign_server, pg_catalog.unnest(srvoptions) o
                    WHERE srvname = 'gfs_remote_srv' AND o LIKE 'options=%') THEN
            ALTER SERVER gfs_remote_srv OPTIONS (SET options '-c search_path=pg_catalog,pg_temp');
        ELSE
            ALTER SERVER gfs_remote_srv OPTIONS (ADD options '-c search_path=pg_catalog,pg_temp');
        END IF;
        REVOKE USAGE ON FOREIGN SERVER gfs_remote_srv FROM gfs_definer;
    END IF;
END $upgrade$;

REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON ALL TABLES IN SCHEMA gfs FROM PUBLIC;
"""

POSTLUDE = """
DO $upgrade$
DECLARE fn regprocedure; shadow text;
BEGIN
    FOR fn IN SELECT p.oid::regprocedure FROM pg_catalog.pg_proc p
               JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
              WHERE n.nspname = 'gfs'
                AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d
                                 JOIN pg_catalog.pg_extension e ON e.oid = d.refobjid
                                WHERE d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid
                                  AND d.refclassid = 'pg_catalog.pg_extension'::regclass AND d.deptype = 'e'
                                  AND e.extname = 'gfs') LOOP
        EXECUTE pg_catalog.format('ALTER EXTENSION gfs ADD FUNCTION %s', fn);
    END LOOP;
    FOR shadow IN SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname LIKE 'gfs\\_remote\\_%' ESCAPE '\\' LOOP
        PERFORM gfs.hand_shadow_to_gfs_shadow(shadow);
    END LOOP;
END $upgrade$;

DELETE FROM gfs.cached_predicate WHERE pred NOT LIKE '{%';
"""


def generate():
    schema = SCHEMA.read_text()
    bootstrap = BOOTSTRAP.read_text()
    gfs_spans = function_blocks(schema, "CREATE FUNCTION gfs.", "$$")
    functions = ["CREATE OR REPLACE FUNCTION" + schema[start:end][len("CREATE FUNCTION"):] for start, end in gfs_spans]
    tail = top_level_statements(schema, gfs_spans, ["GRANT ", "REVOKE ", "ALTER FUNCTION ", "COMMENT ON FUNCTION ", "COMMENT ON COLUMN "])
    sync_spans = function_blocks(bootstrap, "CREATE OR REPLACE FUNCTION gfs_sync.", "$fn$")
    sync_functions = [bootstrap[start:end] for start, end in sync_spans]
    sync_tail = top_level_statements(bootstrap, sync_spans, ["GRANT EXECUTE ON FUNCTION gfs_sync."])
    parts = [PRELUDE.format(roles=role_block(schema))]
    parts += functions
    parts += tail
    parts += sync_functions
    parts += sync_tail
    parts.append(POSTLUDE)
    upgrade = "\n\n".join(part.strip("\n") for part in parts) + "\n"
    return upgrade.replace("AS 'MODULE_PATHNAME'", "AS '$libdir/gfs'")


if __name__ == "__main__":
    generated = generate()
    if "--check" in sys.argv:
        if OUTPUT.read_text() != generated:
            sys.exit(f"{OUTPUT} is stale; run {Path(__file__).name}")
    else:
        OUTPUT.write_text(generated)
