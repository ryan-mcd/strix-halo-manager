CREATE TABLE driver_operation_namespace (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    id TEXT NOT NULL
);
INSERT INTO driver_operation_namespace(singleton,id) VALUES (1,lower(hex(randomblob(32))));
PRAGMA user_version=3;
