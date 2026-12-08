-- Additional state for exactly framed synthetic writer-witness replay.
PRAGMA application_id=19127;
CREATE TABLE "odd "" table" (name TEXT, value, blob BLOB);
INSERT INTO "odd "" table" (rowid,name,value,blob) VALUES
    (-2, 'Монгол' || char(0) || 'archive', -9223372036854775808, x'00ff'),
    (8, 'another', 9223372036854775807, x''),
    (3, 'zero', 1.25, NULL),
    (5, 'nullable', NULL, x'74657874'),
    (6, '', CAST('' AS TEXT), x'00');
CREATE INDEX witness_name ON "odd "" table" (name);
CREATE TRIGGER witness_guard
BEFORE DELETE ON "odd "" table" BEGIN SELECT RAISE(ABORT,'synthetic read only'); END;
