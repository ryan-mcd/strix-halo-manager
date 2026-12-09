CREATE TABLE switch_intent (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    job INTEGER NOT NULL REFERENCES jobs(id),
    backend TEXT NOT NULL,
    target TEXT NOT NULL,
    previous TEXT,
    failure TEXT
);
ALTER TABLE deployment ADD COLUMN switch_fenced INTEGER NOT NULL DEFAULT 0 CHECK (switch_fenced IN (0,1));
PRAGMA user_version=2;
