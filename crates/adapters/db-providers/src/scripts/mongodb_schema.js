const SYSTEM_DATABASES = ["admin", "config", "local"];
const SAMPLE_SIZE = 200;
const hashOf = (text) => {
  let hash = 5381;
  for (let index = 0; index < text.length; index++) {
    hash = ((hash * 33) ^ text.charCodeAt(index)) >>> 0;
  }
  return hash;
};
const typeOf = (value) => {
  if (value === null || value === undefined) return "null";
  if (Array.isArray(value)) return "array";
  if (value instanceof Date) return "date";
  if (typeof value === "number") return Number.isInteger(value) ? "int" : "double";
  if (typeof value === "object") return value._bsontype ? String(value._bsontype).toLowerCase() : "object";
  return typeof value;
};
const collectPaths = (value, path, insideArray, found) => {
  const type = typeOf(value);
  if (type === "object") {
    const keys = Object.keys(value);
    if (keys.length === 0 && path) record(found, path, insideArray ? "array<object>" : "object");
    for (const key of keys) collectPaths(value[key], path ? path + "." + key : key, insideArray, found);
  } else if (type === "array") {
    if (value.length === 0) record(found, path, "array");
    for (const element of value) collectPaths(element, path, true, found);
  } else {
    record(found, path, insideArray ? "array<" + type + ">" : type);
  }
};
const record = (found, path, type) => {
  if (!found.has(path)) found.set(path, new Set());
  found.get(path).add(type);
};
const schemas = [];
const tables = [];
const columns = [];
const databaseNames = db.getMongo().getDBNames().filter((name) => !SYSTEM_DATABASES.includes(name)).sort();
for (const databaseName of databaseNames) {
  const database = db.getSiblingDB(databaseName);
  schemas.push({ id: hashOf(databaseName), name: databaseName, owner: "root" });
  const collectionInfos = database.getCollectionInfos({ type: "collection" }).filter((info) => !info.name.startsWith("system."));
  for (const info of collectionInfos) {
    const tableId = hashOf(databaseName + "." + info.name);
    const stats = database.runCommand({ collStats: info.name });
    const bytes = stats.size || 0;
    tables.push({
      id: tableId, schema: databaseName, name: info.name, rls_enabled: false, rls_forced: false,
      bytes: bytes, size: bytes + " bytes", live_rows_estimate: stats.count || 0, dead_rows_estimate: 0,
      comment: null, primary_keys: [{ table_id: tableId, name: "_id", schema: databaseName, table_name: info.name }],
      relationships: [],
    });
    const found = new Map();
    for (const document of database.getCollection(info.name).find({}).limit(SAMPLE_SIZE).toArray()) {
      collectPaths(document, "", false, found);
    }
    let position = 0;
    for (const [path, types] of found) {
      position += 1;
      const dataType = Array.from(types).sort().join("|");
      columns.push({
        id: databaseName + "." + info.name + "." + path, table_id: tableId, schema: databaseName, table: info.name,
        name: path, ordinal_position: position, data_type: dataType, format: dataType, is_identity: false,
        identity_generation: null, is_generated: false, is_nullable: path !== "_id", is_updatable: true,
        is_unique: path === "_id", check: null, default_value: null, enums: [], comment: null,
      });
    }
  }
}
print("GFS_SCHEMA_VERSION");
print(db.version());
print("GFS_SCHEMA_SCHEMAS");
print(JSON.stringify(schemas));
print("GFS_SCHEMA_TABLES");
print(JSON.stringify(tables));
print("GFS_SCHEMA_COLUMNS");
print(JSON.stringify(columns));
