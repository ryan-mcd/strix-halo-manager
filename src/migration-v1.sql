CREATE TABLE catalog(kind TEXT NOT NULL,key TEXT NOT NULL,data TEXT NOT NULL,PRIMARY KEY(kind,key));
CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,request_key TEXT NOT NULL UNIQUE, action TEXT NOT NULL,
                  phase TEXT NOT NULL,error TEXT,created INTEGER NOT NULL,updated INTEGER NOT NULL,cancel INTEGER NOT NULL DEFAULT 0);
CREATE TABLE deployment(singleton INTEGER PRIMARY KEY CHECK(singleton=1),desired TEXT,active TEXT,last_good TEXT,previous_good TEXT,last_failure TEXT);
INSERT INTO deployment(singleton) VALUES (1);
CREATE TABLE imports(model TEXT PRIMARY KEY,verified_at INTEGER NOT NULL);
CREATE TABLE audit(id INTEGER PRIMARY KEY,timestamp INTEGER NOT NULL,role TEXT NOT NULL,event TEXT NOT NULL,job INTEGER);
CREATE TABLE telemetry(timestamp INTEGER PRIMARY KEY,data TEXT NOT NULL);
CREATE TABLE benchmarks(job INTEGER PRIMARY KEY,data TEXT NOT NULL);
PRAGMA user_version=1;
