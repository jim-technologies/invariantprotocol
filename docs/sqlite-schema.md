# SQLite schema projection

Render database desired-state DDL from a compiled SchemaBundle. With no
selector, the command emits every table. Use `--message` for one dataset.
Plan keys, indexes, and migrations in the application that owns the database.

```sh
invariant-schema sqlite --bundle schema.binpb
```

Bind the intended storage class because SQLite applies column affinity
before checks. Bind unsigned 64-bit integers and decimals as canonical
text to preserve precision. [SQLite column affinity](https://www.sqlite.org/datatype3.html)

| Logical domain | Representation and checks |
| --- | --- |
| Signed integers | INTEGER, with exact 32-bit checks where applicable |
| Unsigned 32-bit | INTEGER, 0 through 4294967295 |
| Unsigned 64-bit | Canonical decimal TEXT, 0 through 18446744073709551615; lexical ordering is not numeric ordering |
| Boolean | INTEGER, 0 or 1 |
| Enum | INTEGER with signed 32-bit bounds; closed enums also restrict declared numbers |
| Float / double | REAL; NaN becomes NULL in SQLite, losing present-NaN identity; float32 domain validation remains the writer's responsibility |
| String / bytes | TEXT / BLOB, preserving embedded zero bytes |
| Timestamp | INTEGER Unix microseconds within protobuf's complete year range; sub-microsecond precision is reduced explicitly by the writer |
| Duration | INTEGER nanoseconds; the int64 range is narrower than protobuf Duration |
| Decimal | Exact canonical fixed-scale TEXT, precision/scale/sign/zero checks; arithmetic is application-owned |
| UUID | Lowercase canonical hexadecimal TEXT with exact hyphen positions |
| Fixed bytes | BLOB with exact byte length |
| Message, list, map, dynamic JSON | ProtoJSON TEXT with syntax and top-level shape checks; top-level fixed lists additionally enforce length |

NULL preserves explicit presence. Implicit fields use protobuf defaults;
collections default to empty JSON except fixed lists, which have no invented
valid default. Proto2 declared defaults remain metadata and do not erase
absence. Oneof checks allow at most one non-NULL member. Empty messages cannot
be represented as zero-column SQLite tables and are refused. Identifiers retain
their stored spelling and are quoted; case-insensitive collisions and the
reserved `sqlite_` table prefix fail. Comments become safely prefixed SQL line
comments, not catalog records.

JSON uses `json_valid()` and guarded shape checks from SQLite's standard
[JSON functions](https://www.sqlite.org/json1.html). JSON text rejects literal
NUL; encoded strings may contain `\u0000`. Nested protobuf types, numeric
bounds, presence, oneofs, refinements and Any descriptor resolution remain
writer obligations. Diagnostics name every logical node and call out this
widening, as well as temporal precision/range and floating-point limitations.
SQL NULL and the JSON value `null` remain distinct.

The Go validation suite checks field constraints against the Flox SQLite
CLI. `make sqlite-integration` compiles a bundle, applies its DDL, writes
representative values, and reopens the database to verify the stored rows
and integrity.
