-- One clock per mutable Forum column, shared by every process using the WAL.
CREATE TABLE IF NOT EXISTS _vapor_forum_fields (
    table_name TEXT NOT NULL, pk TEXT NOT NULL, field TEXT NOT NULL,
    value_json TEXT NOT NULL, stamp TEXT NOT NULL,
    PRIMARY KEY(table_name, pk, field)
) WITHOUT ROWID;

CREATE TRIGGER IF NOT EXISTS trg_forum_change_clocks AFTER INSERT ON _vapor_outbox
WHEN NEW.namespace = 'plugin:forum' AND NEW.op = 'upsert'
BEGIN
    INSERT INTO _vapor_forum_fields(table_name,pk,field,value_json,stamp)
    SELECT NEW.table_name, NEW.pk, j.key,
        CASE j.type WHEN 'true' THEN 'true' WHEN 'false' THEN 'false'
                    WHEN 'object' THEN j.value WHEN 'array' THEN j.value
                    ELSE json_quote(j.value) END,
        NEW.hlc
    FROM json_each(NEW.envelope_json) AS j WHERE substr(j.key,1,1) != '_'
    ON CONFLICT(table_name,pk,field) DO UPDATE SET value_json=excluded.value_json,stamp=excluded.stamp
    WHERE _vapor_forum_fields.value_json != excluded.value_json;
    UPDATE _vapor_outbox SET
      changed_cols_json=(SELECT json_group_array(field) FROM _vapor_forum_fields
        WHERE table_name=NEW.table_name AND pk=NEW.pk AND stamp=NEW.hlc),
      envelope_json=json_set(NEW.envelope_json,'$._col_hlcs',
        (SELECT json_group_object(field,stamp) FROM _vapor_forum_fields WHERE table_name=NEW.table_name AND pk=NEW.pk))
      WHERE local_seq=NEW.local_seq;
END;
