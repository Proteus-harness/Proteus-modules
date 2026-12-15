import { DatabaseSync } from "node:sqlite";

export function createCredentialFixture(path) {
    const db = new DatabaseSync(path);
    db.exec("CREATE TABLE credential(id TEXT PRIMARY KEY,integration_id TEXT,value TEXT,active INTEGER,time_created INTEGER)");
    const insert = (id, provider, value, active, created) =>
        db.prepare("INSERT INTO credential VALUES(?,?,?,?,?)").run(id, provider, JSON.stringify(value), active, created);
    return { db, insert };
}
