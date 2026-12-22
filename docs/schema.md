# LQL Schema Contract Specification

- **Crate version:** `0.5.1`
- **Language version:** `0.1`
- **Schema document version:** `v1`
- **Source of truth:** `src/schema.rs`, `src/escape.rs`, `schemas/loza-v1.json`

## 1. Schema Document Format (`schema_version: "v1"`)

Callers may supply a JSON schema document to `Schema::from_document` or via the JSON-RPC `compile` method's `params.schema` field.

```json
{
  "schema_version": "v1",
  "sources": {
    "events": {
      "physical": "events",
      "fields": [
        {
          "name": "service",
          "field_type": "string",
          "nullable": false,
          "sensitivity": "public",
          "structured": false,
          "description": "Service name",
          "physical": {
            "source": "events",
            "column": "service",
            "storage": "projection"
          }
        }
      ]
    }
  }
}
```

### Document Fields

| Path | Required | Rules |
| --- | --- | --- |
| `schema_version` | Yes | Must be `"v1"` |
| `sources.<name>` | Yes | Must declare the logical source referenced by `from <name>` |
| `sources.<name>.physical` | Yes | Physical table name; must pass `is_safe_schema_name` |
| `sources.<name>.fields` | Yes | Array of field definitions; maximum `512` fields (`MAX_SCHEMA_FIELDS`) |
| `fields[].name` | Yes | Dot-separated ASCII identifiers (`[A-Za-z_][A-Za-z0-9_]*`), max `128` bytes (`MAX_SCHEMA_NAME_LEN`), unique within source |
| `fields[].field_type` | Yes | One of: `string`, `int`, `float`, `decimal`/`numeric`, `bool`, `timestamp`, `duration`, `object`, `array`/`array<dynamic>`, `dynamic`/`any` |
| `fields[].physical.column` | Yes | Strict ASCII identifier (`[A-Za-z_][A-Za-z0-9_]*`), max `128` bytes |
| `fields[].physical.storage` | Yes | `"projection"` (direct column) or `"raw"` (JSON payload extraction) |
| `fields[].nullable` | No | Boolean; defaults to `true` |
| `fields[].sensitivity` | No | String; defaults to `"public"`. Any value other than `"public"` marks the field as sensitive |
| `fields[].structured` | No | Boolean; defaults to `false` |
| `fields[].description` | No | Human-readable field description; defaults to `""` |

## 2. Physical Column Lowering

How each logical field maps to SQL depends on `physical.storage` and the target dialect:

| Storage Mode | DuckDB | ClickHouse | PostgreSQL |
| --- | --- | --- | --- |
| `projection` | `"<column>"` | `` `<column>` `` | `"<column>"` |
| `raw` (single segment) | `json_extract_string("<raw>", '$.<field>')` | ``JSONExtractString(`<raw>`, '<field>')`` | `("<raw>"::jsonb ->> '<field>')` |
| `raw` (dotted path) | `json_extract_string("<raw>", '$.<a.b>')` | ``JSONExtractString(`<raw>`, '<a>', '<b>')`` | `("<raw>"::jsonb #>> ARRAY['<a>', '<b>'])` |

Identifier quoting and string literal escaping are centralized in `src/escape.rs`:
- DuckDB and PostgreSQL quote identifiers with double quotes (`"..."`) and escape single quotes by doubling (`''`).
- ClickHouse quotes identifiers with backticks (`` `...` ``) and escapes both backslashes (`\\`) and single quotes (`\'`).

## 3. Bundled Default Schema (`loza-v1`)

Every public entry point (`render_query`, CLI, WASM, and JSON-RPC when `params.schema` is omitted/null) defaults to `Schema::default_for(target)` -> `Schema::loza_v1(target)`, loaded from `schemas/loza-v1.json`.

- **Logical source:** `events`
- **Physical table & storage:**
  - DuckDB: `events` (projection columns from `schemas/loza-v1.json`)
  - PostgreSQL: `loza_events` (`timestamp` -> `ts` projection column; all other logical fields -> `raw` JSON extraction)
  - ClickHouse: `loza_events` (`timestamp` -> `ts` projection column; all other logical fields -> `raw` JSON extraction)
- **Implicit system columns:** `ts` (`timestamp`, nullable) and `raw` (`json`, nullable) are added to the scan relation if not already declared in `fields`.
- **Collector compatibility:** The bundled schema reads `error.stack` and `error.type` from raw JSON. Older collector tables may lack their dedicated columns. Use an explicit schema to read those columns if your deployment provides them.
- **Schema regeneration:** `schemas/loza-v1.json` is generated from LOZA's canonical `event.schema.json` using `scripts/generate_loza_schema.py`.

## 4. Safety Limits

To prevent SQL/JSONPath injection and memory exhaustion from untrusted schema documents (`src/escape.rs`, `src/schema.rs`):

- `MAX_SCHEMA_FIELDS = 512`
- `MAX_SCHEMA_NAME_LEN = 128`
- All table, column, and field names are restricted to `[A-Za-z0-9_.]` (and strict ASCII identifiers for physical columns).
- Duplicate field names within a source are rejected.
