# Query execution

This page explains how RushDB executes reads: the native query document
from parsing to planning to pages and cursors, how SQL runs on Apache
DataFusion and graph languages run on Grafeo, and how every path is bounded
by budgets, deadlines, and cancellation. It is for developers who want to
write efficient queries and for contributors working on the planner.

## One snapshot, many frontends

Every read — whatever its language — runs inside one **execution context**
that the protocol executor opens per request:

- a pinned read view at the current commit index
  ([MVCC and snapshots](mvcc-and-snapshots.md));
- the resolved tenant, which prefixes every key the request can touch;
- a fixed 8 MiB reservation from the shared query-phase pool, which is what
  bounds how many requests execute at once
  ([resource governance](resource-governance.md));
- an optional deadline and a cancellation check;
- a working byte budget equal to the request body limit
  (`server.body-limit` in `config.yml`, default 16 MiB), against which
  results and working sets are charged.

```mermaid
flowchart TD
    R["Protocol request"] --> C["Execution context<br/>pinned view, tenant, phase token,<br/>deadline, byte budget"]
    C --> N["Native query document<br/>(SearchQuery)"]
    C --> M["MongoDB documents"]
    C --> S["SQL"]
    C --> G["GQL / Cypher / Gremlin / SQL-PGQ"]
    C --> V["Vector / text / hybrid search"]
    M -->|"translated to"| N
    N --> P["RushDB planner and executor"]
    S --> DF["Apache DataFusion<br/>streaming scans over the view"]
    G --> GR["Grafeo<br/>read-only adapter over the view"]
    V --> VX["Vector and text engines"]
    P --> L["LMPG readers<br/>(occurrences, presence, counters,<br/>adjacency, declared indexes)"]
    DF --> L
    GR --> L
    VX --> L
```

## The native query document

The native query document is the protocol's structured query:

```json
{
  "labels": ["PERSON"],
  "where": { "age": { "$gte": 30 }, "status": { "$in": ["active", "trial"] } },
  "orderBy": { "name": "asc" },
  "limit": 20,
  "skip": 0
}
```

Parsing is strict: unknown keys are rejected. The document lowers into an
expression tree — field predicates (`$eq`, `$ne`, `$gt`/`$gte`/`$lt`/`$lte`,
`$in`/`$nin`, `$contains`, `$startsWith`, `$endsWith`, `$exists`, `$type`,
`$id`), logical operators (`$and`, `$or`, `$nor`, `$xor`, `$not`), and
related-record blocks keyed by label with `$relation` (type, direction,
hops), `$alias`, and nested blocks. Aggregation adds `select`, `groupBy`,
and time buckets. The full grammar is in
[search queries](../query/search-queries.md) and
[filtering](../query/filtering.md).

### Planning: choosing candidates

The planner's job is to avoid touching records that cannot match. It
flattens the top-level `$and` into conjuncts and classifies each one:

- **Eligible leaves** can be answered from maintained structures: equality
  and `$in`, `$exists: true`, null checks, numeric ranges, and `$id`.
- **Residual leaves** cannot: `$ne`, string matching, `$type`, and nested
  logic. They are evaluated later on the candidates that survive.
- **Relationship predicates** (`$relation` blocks) are either expanded
  from the records they match, when those are at most half as many as the
  root's candidates, or left residual and checked per candidate (see
  Traversal below).

Each eligible leaf gets a cardinality estimate from derived rows — exact
counts from counters and the value dictionary for equality, and a value
distribution (loaded on demand) for ranges. Leaves are materialized
**most selective first** into compressed owner-ordinal bitmaps, and each
later leaf is checked only against the owners the earlier ones left. The
plan stops early once the intersection is empty.

```mermaid
flowchart TD
    Q["where: age ≥ 30 AND status IN (...) AND name CONTAINS 'an'"] --> S["split into conjuncts"]
    S --> E1["status IN (...)<br/>eligible, estimate 1 200"]
    S --> E2["age ≥ 30<br/>eligible, estimate 40 000"]
    S --> R1["name CONTAINS 'an'<br/>residual"]
    E1 --> B1["owner bitmap (1 200)"]
    B1 --> B2["check age on those 1 200 only"]
    E2 -.-> B2
    B2 --> F["evaluate residual on survivors"]
    R1 -.-> F
    F --> O["order, paginate, reconstruct page"]
```

How a leaf's owners are found:

1. **Declared ordered index.** When every requested label has a `Ready`
   ordered index on the leaf's property, the leaf is answered from index
   entries — equality, `$in`, ranges, and prefixes become ordered range
   reads. Every candidate is re-checked against the predicate, so the
   result is exact.
2. **Presence narrowing.** Otherwise, presence rows give the owners of the
   label that carry the property at all, and their occurrence values
   decide the predicate. RushDB does **not** maintain automatic value
   postings; you declare the indexes you want
   ([indexes](../indexes-and-search/indexes.md)). The owners to check are
   cut into parts of about 4,096: the candidates earlier leaves left by
   rank, or the property's presence rows by ranges of record ordinals that
   each part reads itself, bounds that depend only on the data. Parts read
   the owners' values on threads lent by the intra-query budget
   (`threads`), and their matches merge into the owner set in part order,
   so the set, and whether it passes the owner budget, do not depend on
   the threads lent. The request's cancellation is checked between rounds
   of parts.
3. **Full scan.** If the most selective eligible leaf would still
   materialize more than 2 million owners, or nothing is eligible, the
   executor scans the label (or every record) in bounded, cancellable
   batches instead.

Two shortcuts avoid work entirely:

- When every leaf was answered exactly and there are no relationship
  predicates, per-candidate evaluation and the count rescan are skipped.
- A lone unscoped `$exists: true` with a page size reads its total from the
  property's support counter and materializes only the requested page.

Every index-assisted path is required to return exactly what a forced full
scan returns; that equivalence is tested differentially. `describe.explain`
shows the chosen access path, the residual filter, and estimates without
running the query ([query planning](../indexes-and-search/query-planning.md)).

### Traversal

Relationship blocks resolve through adjacency rows: for a node and
direction, the out- or in-adjacency prefix lists the relationship type,
the other endpoint, and the relationship ordinal in one ordered scan.

A `$relation` block is a path predicate over trails (no relationship used
twice). The planner answers it one of two ways:

- **Backward expansion.** The block's own labels and predicate resolve
  through the planner like any search (an ordered index makes an anchor a
  lookup). A breadth-first walk from those targets against the block's
  direction gives every record's distance to its nearest target; a
  shortest path is always a trail, so a record `min`–`max` hops away
  matches. The result is an owner bitmap intersected with the root's other
  leaves, so the cost follows the targets' neighbourhood.
- **Forward check per candidate.** Each candidate walks breadth-first
  until it reaches a target.

Both settle the remaining cases the same way: a record whose nearest
target is closer than `min` hops, or a target checked against itself
(which needs a closed trail through it), takes the shortest closed trail
from the breadth-first search, then a depth-first trail search within a
work budget. `$cycle` uses its own component-pruned search over the
type's resident graph.

Adjacency comes from storage scans or from a **resident graph**: one
relationship type, in compressed sparse rows for both directions, kept
under `resources.graph-cache-bytes` as a [resident](resident-state.md)
layer. Building one reads every adjacency row of the tenant, so traversals
*rent* until the rows they have read since the tenant's adjacency last
changed equal one build; the graph is then built in the background and
used by later traversals. Commits that write no relationship (or another
tenant's) keep it. After one that does, readers apply the relationships
created or deleted since to it, until the graph is rebuilt. See
[relationships and traversal](../query/relationships-and-traversal.md).

### Ordering, pagination, and reconstruction

After filtering, the executor holds the matching ordinals, orders them,
applies `skip` and `limit`, and only then **reconstructs** the page: a
prefix scan of each record's occurrences
([LMPG layout](lmpg-layout.md#reconstruction)). A projection (a `select` of
field references only) is this same listing: it reads only the selected
properties of the page's records, by one point read per property when each
is a scalar, and returns them as rows. Records that a data-access policy
hides are removed after reconstruction through the authorized view; a
projection that names a hidden property is refused before planning.

### Cursors

A paginated query whose results do not fit one page can return a cursor.
The cursor keeps the query, its next offset, the total (computed once —
the snapshot cannot change), and its pinned view. Continuations read the
same snapshot, so pages never skip or repeat records because of concurrent
writes. Cursor pages are capped at 10 000 records, cursor state is capped
at 64 MiB per node, and a cursor lives until it is exhausted or its TTL
lapses. Cursor ids are server-local and do not survive a restart. See
[sorting and pagination](../query/sorting-and-pagination.md).

### Aggregation and facets

An aggregate's candidates (the index plan's owner set or the label's
members, both live records only, so no record header is read per
candidate) are split into parts of a fixed number of ordinals. Each part
evaluates the residual predicate, reads the referenced properties as typed
values (one point read per scalar property, probing the property's typed
definitions in the order most records of the labels hold them), and folds
them into partial groups keyed by typed values; a group becomes JSON once,
when it is rendered. Parts run on threads lent by the process-wide
intra-query budget (`threads`) and merge in part order, so the result does
not depend on the threads lent; floating-point sums are summed per part,
then in part order. The group count is bounded, all partial groups are
charged to the working-set budget, and the request's cancellation and
deadline stop every part. Counts that derived rows can answer — records per
label, owners per property, relationships per type — come from counters at
the snapshot instead of scans. Over one label, an aggregate whose
properties have [resident columns](resident-state.md#resident-typed-columns)
reads cells from memory instead: the filter is evaluated once per distinct
combination of its cells, rows are folded by their cells' codes, and the
candidates are the column's members. See [aggregations](../query/aggregations.md)
and [facets](../query/facets.md).

## SQL on Apache DataFusion

SQL runs on Apache DataFusion, which owns parsing, planning, optimization,
and execution. RushDB adapts its storage to Arrow:

- each **record label** is a table in the default schema;
- each **relationship type** is a table in the `rushdb_edges` schema.

The catalog is **lazy**: a table's schema is inferred, and its data read,
only when the query references it. Tables are **streaming** scan providers
that reconstruct records from the pinned view in bounded batches, so a
selective query does not load a whole label and `SELECT 1` touches nothing.
DataFusion's memory pool is limited to the request's byte budget. Integer
`SUM` is rewritten to an overflow-checked aggregate, so an overflow is an
error rather than a silently wrapped value.

SQL `INSERT`, `UPDATE`, and `DELETE` on record tables are computed against
the snapshot and committed as one batch
([write path](write-path.md#query-language-writes)). Index DDL
(`CREATE INDEX`, `CREATE VECTOR INDEX`, `DROP INDEX`) is intercepted before
DataFusion and executed as native index operations. See [SQL](../languages/sql.md).

## Graph languages on Grafeo

ISO GQL, openCypher, Gremlin, and SQL/PGQ are parsed, bound, and planned by
Grafeo. For **reads**, RushDB gives Grafeo a thin, tenant-scoped, read-only
storage adapter over the pinned view, so graph queries read LMPG rows
directly with no copy. Result rows are converted and charged against the
request's byte budget; cancellation is checked before execution and between
result rows (the Grafeo execution call itself cannot be interrupted midway).
Because Grafeo's storage callbacks cannot return errors, the adapter records
any storage failure, stops reading, and the statement is rejected — a
storage error is never reported as an empty result.

For **writes**, Grafeo runs the statement against a disposable in-memory
copy of the tenant graph and RushDB commits the resulting diff as one
batch. That copy is bounded (100 000 nodes and 64 MiB), so graph-language
writes suit small and medium tenants; see
[write path](write-path.md#query-language-writes). SQL/PGQ is read-only.

Neo4j-style index DDL (`CREATE INDEX … FOR (n:Label) ON (n.prop)`,
`CREATE FULLTEXT INDEX …`, `DROP INDEX`, `SHOW INDEXES`) is recognized
before the statement reaches Grafeo. See [languages](../languages/README.md).

## MongoDB-style queries

`find` documents translate directly onto the native query
document (filter → `where`, projection → `select`, sort → `orderBy`), and
aggregate pipelines map a supported subset of stages onto native grouping.
They therefore use the same planner and indexes. See
[MongoDB queries](../languages/mongo.md).

## Budgets, deadlines, and cancellation

| Bound | Default | Applies to |
|---|---|---|
| Request working budget | Request body limit, 16 MiB | DataFusion's memory pool, graph-language output, response size (the page a records search or aggregate returns). |
| `query-memory-max` | 256 MiB | Working set of structured queries and aggregations: match ordinals, the row being evaluated, groups. Also caps DataFusion's memory pool and the values an unindexed upsert key holds. A request may set a smaller cap (`context.queryMemoryMaxBytes`). |
| `unindexed-walk-max-owners` | 0 (none) | Records a filter without a usable index may check; above it the query is refused at planning. A request may set a limit (`context.unindexedWalkMaxOwners`). |
| Query-phase reservation | 8 MiB per request, from a pool the size of `managed-limit` | Concurrency of executing requests. |
| Planner materialization cap | 2 million owners | Above it the planner scans instead of building an owner set. |
| Cursor page | 10 000 records | Per continuation. |
| Request deadline | `request-timeout-ms` (0 = none) and the envelope's `context.deadlineMs` (the shorter wins) | Checked between phases and scan batches, including SQL label scans and each batch of `text_search` hits; expiry returns `cancelled`. One text index search, once started, runs to its end. |

Exceeding a budget returns `resource_exhausted` with a message naming the
limit; an oversized response is rejected, never truncated. Scans poll for
cancellation between batches, so an expired deadline stops a broad scan
instead of letting it run to completion.

## See also

- [Search queries](../query/search-queries.md)
- [Query planning](../indexes-and-search/query-planning.md)
- [Indexes](../indexes-and-search/indexes.md)
- [Derived state](derived-state.md)
- [Languages](../languages/README.md)
- [Resource governance](resource-governance.md)
